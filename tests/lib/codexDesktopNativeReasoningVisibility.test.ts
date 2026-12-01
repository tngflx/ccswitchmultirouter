import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { act, fireEvent, render } from "@testing-library/react";
import { createElement, useSyncExternalStore } from "react";
import { describe, expect, it, vi } from "vitest";

const resources = path.resolve(
  process.cwd(),
  "src-tauri/src/resources/codex_desktop",
);
const discovery = readFileSync(
  path.join(resources, "client_discovery.js"),
  "utf8",
);
const pickerCore = readFileSync(
  path.join(resources, "model_picker_core.js"),
  "utf8",
);
const pickerDiagnostics = readFileSync(
  path.join(resources, "model_picker_diagnostics.js"),
  "utf8",
);
const nativeBoolean = readFileSync(
  path.join(resources, "native_boolean_reasoning.js"),
  "utf8",
);
const nativePath = path.join(resources, "native_reasoning_visibility.js");
const native = existsSync(nativePath) ? readFileSync(nativePath, "utf8") : "";
const allEfforts = ["low", "medium", "high", "xhigh", "max", "ultra"];
type Result = {
  status: "not_required" | "known" | "unverified";
  missingEfforts: string[];
};
type State = {
  nativeReasoningVisibilityRequired?: boolean;
  nativeReasoningVisibilityAtoms?: unknown;
  nativeReasoningVisibilityProviders?: Map<object, () => null>;
  appServerStatusAtoms?: object[];
  scopedAppServerScopeCandidates?: unknown;
  scopedAppServerScopeScanComplete?: boolean;
  scopedAppServerScopeHintScan?: { status?: string; reason?: string };
  scopedAppServerRootIdentities?: object[];
  reasoningQueryCaches?: Map<object, object>;
  modelPickerQueryClients?: Map<object, object>;
  nativeReasoningVisibilityPatches?: Map<object, object>;
  nativeReasoningVisibilityPowerPatches?: Map<object, object>;
  nativeReasoningVisibilityEnabled?: boolean;
  nativeReasoningVisibilityReconciliation?: { status: string };
  payload?: {
    catalogAvailable?: boolean;
    modelProvider?: string;
    modelNames?: string[];
    models?: Record<string, unknown>[];
  };
  pendingReactNodes?: Set<object>;
  nativeReasoningVisibilityFiberPath?: (button: object) => object[] | null;
};
const fixtureRoot = {};
const fixtureWindow = {
  __codexRoot: { _internalRoot: { current: fixtureRoot } },
};
type FixtureDocument = {
  getElementById: () => object | null;
  querySelectorAll?: () => object[];
};
const fixtureDocument: FixtureDocument = { getElementById: () => null };
const createReader = (state: State) =>
  new Function(
    "state",
    "window",
    "document",
    `${discovery}\n${native}\nreturn typeof readCodexNativeReasoningVisibility === "function"
      ? (cache, efforts) => readCodexNativeReasoningVisibility(
          cache,
          efforts,
          state.nativeReasoningVisibilityRequired === true
            ? codexCurrentNativeReasoningOwnerProof()
            : null,
        )
      : () => ({ status: "not_required", missingEfforts: [] });`,
  )(state, fixtureWindow, fixtureDocument) as (
    cache: object,
    efforts: unknown,
  ) => Result;
const createAtom = () => ({
  scope: {},
  resolve: vi.fn(() => {
    throw new Error("The diagnostic must not resolve an atom directly");
  }),
});
const createScope = <T>(cache: object, enabled: T) => {
  const client = {
    getQueryCache: vi.fn(() => cache),
    getQueryData: vi.fn(),
    setQueryData: vi.fn(),
  };
  const scopeGetter = vi.fn(() => {
    throw new Error("The modern scope getter must not run");
  });
  const scope = {
    chain: {},
    node: { queryClient: client },
    get: vi.fn((_atom: object) => enabled),
    set: vi.fn(),
    watch: vi.fn(),
    get queryClient() {
      return scopeGetter();
    },
  };
  return { scope, client, scopeGetter };
};
const createSubscribedScope = (cache: object, baseline: Set<string>) => {
  const brand = { id: Symbol() };
  const resolvedAtom = { read: () => baseline };
  const listeners = new Set<() => void>();
  const store = {
    get: vi.fn((_atom: object) => baseline),
    sub: vi.fn((_atom: object, listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    }),
    set: vi.fn(),
  };
  const { scope, client } = createScope(cache, baseline);
  const node = {
    token: brand,
    queryClient: client,
    store,
    cachedBindings: new WeakMap<object, typeof resolvedAtom>(),
  };
  const chain = new Map([[brand.id, node]]);
  const signal = {
    scope: brand,
    cache: "cached",
    resolve: vi.fn((_node: typeof node) => resolvedAtom),
  };
  const resolveSignal = (owner: typeof node, definition: typeof signal) => {
    const cached = owner.cachedBindings.get(definition);
    if (cached) return cached;
    const binding = definition.resolve(owner);
    owner.cachedBindings.set(definition, binding);
    return binding;
  };
  Object.assign(scope, {
    chain,
    node,
    get: (atom: typeof signal) => {
      const owner =
        node.token === atom.scope ? node : chain.get(atom.scope.id)!;
      return owner.store.get(resolveSignal(owner, atom));
    },
  });
  return {
    scope,
    signal,
    node,
    chain,
    store,
    listeners,
    resolvedAtom,
    resolveSignal,
  };
};
const createState = (atom: object, ...scopes: object[]): State => ({
  nativeReasoningVisibilityRequired: true,
  nativeReasoningVisibilityAtoms: [atom],
  scopedAppServerScopeCandidates: new Set(scopes),
  scopedAppServerScopeScanComplete: true,
  scopedAppServerRootIdentities: [fixtureRoot],
  payload: {
    catalogAvailable: true,
    modelProvider: "codex_model_router_v2",
    modelNames: ["fixture"],
    models: [{ model: "fixture", supported_reasoning_levels: [...allEfforts] }],
  },
});

describe("Codex Desktop read-only native reasoning visibility", () => {
  it("does not read scopes or atoms when the native consumer does not require proof", () => {
    const cache = {};
    const atom = createAtom();
    const { scope } = createScope(cache, new Set(allEfforts));
    const state = createState(atom, scope);
    state.nativeReasoningVisibilityRequired = false;
    expect(createReader(state)(cache, allEfforts)).toEqual({
      status: "not_required",
      missingEfforts: [],
    });
    expect(scope.get).not.toHaveBeenCalled();
    expect(atom.resolve).not.toHaveBeenCalled();
  });

  it.each([undefined, [], [{}, {}], [{}], Object.create([createAtom()])])(
    "fails closed without exactly one validated current native atom (%j)",
    (atoms) => {
      const cache = {};
      const { scope } = createScope(cache, new Set(allEfforts));
      const state = createState(createAtom(), scope);
      state.nativeReasoningVisibilityAtoms = atoms;
      expect(createReader(state)(cache, allEfforts)).toEqual({
        status: "unverified",
        missingEfforts: [],
      });
      expect(scope.get).not.toHaveBeenCalled();
    },
  );

  it("does not invoke atom accessors or inherited atom metadata", () => {
    const cache = {};
    const { scope } = createScope(cache, new Set(allEfforts));
    const getter = vi.fn(() => ({}));
    for (const atom of [
      Object.defineProperty({ resolve() {} }, "scope", { get: getter }),
      Object.create(createAtom()),
    ]) {
      expect(
        createReader(createState(atom, scope))(cache, allEfforts).status,
      ).toBe("unverified");
    }
    const atoms = Object.defineProperty([], "0", { get: getter });
    const state = createState(createAtom(), scope);
    state.nativeReasoningVisibilityAtoms = atoms;
    expect(createReader(state)(cache, allEfforts).status).toBe("unverified");
    expect(getter).not.toHaveBeenCalled();
    expect(scope.get).not.toHaveBeenCalled();
  });

  it("fails closed when the scope scan was capped or otherwise incomplete", () => {
    const cache = {};
    const atom = createAtom();
    const { scope } = createScope(cache, new Set(allEfforts));
    const state = createState(atom, scope);
    state.scopedAppServerScopeScanComplete = false;
    expect(createReader(state)(cache, allEfforts)).toEqual({
      status: "unverified",
      missingEfforts: [],
    });
    expect(scope.get).not.toHaveBeenCalled();
  });

  it("rejects a retained complete scan immediately when its React root was replaced", () => {
    const cache = {};
    const atom = createAtom();
    const { scope } = createScope(cache, new Set(allEfforts));
    const state = createState(atom, scope);
    state.scopedAppServerRootIdentities = [{}];
    expect(createReader(state)(cache, allEfforts)).toEqual({
      status: "unverified",
      missingEfforts: [],
    });
    expect(createCurrentCacheReader(state)()).toBeNull();
    expect(scope.get).not.toHaveBeenCalled();
  });

  it("reads the exact native atom through a current modern same-cache scope without writing", () => {
    const cache = {};
    const atom = createAtom();
    const { scope, client, scopeGetter } = createScope(
      cache,
      new Set(allEfforts.slice(0, 4)),
    );
    expect(createReader(createState(atom, scope))(cache, allEfforts)).toEqual({
      status: "known",
      missingEfforts: ["max", "ultra"],
    });
    expect(scope.get).toHaveBeenCalledOnce();
    expect(scope.get).toHaveBeenCalledWith(atom);
    expect(client.getQueryCache).toHaveBeenCalledOnce();
    expect(scopeGetter).not.toHaveBeenCalled();
    expect(atom.resolve).not.toHaveBeenCalled();
    expect(scope.set).not.toHaveBeenCalled();
    expect(scope.watch).not.toHaveBeenCalled();
    expect(client.getQueryData).not.toHaveBeenCalled();
    expect(client.setQueryData).not.toHaveBeenCalled();
  });

  it("reads fresh native visibility rather than caching preference values", () => {
    const cache = {};
    const atom = createAtom();
    const enabled = new Set(allEfforts.slice(0, 4));
    const { scope } = createScope(cache, enabled);
    const read = createReader(createState(atom, scope));
    expect(read(cache, allEfforts).missingEfforts).toEqual(["max", "ultra"]);
    enabled.add("max");
    enabled.add("ultra");
    expect(read(cache, allEfforts)).toEqual({
      status: "known",
      missingEfforts: [],
    });
    expect(scope.get).toHaveBeenCalledTimes(2);
  });

  it("uses intrinsic Set brand and membership checks, never result accessors or iterators", () => {
    const cache = {};
    const atom = createAtom();
    const getter = vi.fn(() => {
      throw new Error("Set accessors must not run");
    });
    const enabled = new Set(allEfforts);
    Object.defineProperty(enabled, "has", { get: getter });
    Object.defineProperty(enabled, Symbol.iterator, { get: getter });
    const { scope } = createScope(cache, enabled);
    expect(createReader(createState(atom, scope))(cache, allEfforts)).toEqual({
      status: "known",
      missingEfforts: [],
    });
    expect(getter).not.toHaveBeenCalled();
  });

  it.each([null, [], {}, new Proxy(new Set(allEfforts), {})])(
    "rejects a malformed native visibility result (%j)",
    (enabled) => {
      const cache = {};
      const { scope } = createScope(cache, enabled);
      expect(
        createReader(createState(createAtom(), scope))(cache, allEfforts),
      ).toEqual({ status: "unverified", missingEfforts: [] });
    },
  );

  it("does not invoke fake Set has methods or has accessors", () => {
    const cache = {};
    const has = vi.fn(() => true);
    const getter = vi.fn(() => has);
    for (const enabled of [
      { has },
      Object.defineProperty({}, "has", { get: getter }),
    ]) {
      const { scope } = createScope(cache, enabled);
      expect(
        createReader(createState(createAtom(), scope))(cache, allEfforts)
          .status,
      ).toBe("unverified");
    }
    expect(has).not.toHaveBeenCalled();
    expect(getter).not.toHaveBeenCalled();
  });

  it("never uses historical owners after a scope is removed or its cache is replaced", () => {
    const cache = {};
    const replacement = {};
    const atom = createAtom();
    const { scope, client } = createScope(cache, new Set(allEfforts));
    const state = createState(atom, scope);
    state.reasoningQueryCaches = new Map([[cache, {}]]);
    state.modelPickerQueryClients = new Map([[cache, client]]);
    const read = createReader(state);
    expect(read(cache, allEfforts).status).toBe("known");
    state.scopedAppServerScopeCandidates = new Set();
    expect(read(cache, allEfforts).status).toBe("unverified");
    state.scopedAppServerScopeCandidates = new Set([scope]);
    client.getQueryCache.mockReturnValue(replacement);
    expect(read(cache, allEfforts).status).toBe("unverified");
    expect(scope.get).toHaveBeenCalledOnce();
  });

  it("does not read arbitrary scope atoms before validating the declared owner and cache", () => {
    const cache = {};
    const otherCache = {};
    const atom = createAtom();
    const getter = vi.fn(() => {
      throw new Error("Unrelated scope getter must not run");
    });
    const wrong = createScope(otherCache, new Set(allEfforts));
    const malformed = Object.defineProperty({}, "get", { get: getter });
    const nodeAccessor = createScope(cache, new Set(allEfforts));
    Object.defineProperty(nodeAccessor.scope.node, "queryClient", {
      get: getter,
    });
    const state = createState(atom, wrong.scope, malformed, nodeAccessor.scope);
    expect(createReader(state)(cache, allEfforts)).toEqual({
      status: "unverified",
      missingEfforts: [],
    });
    expect(wrong.scope.get).not.toHaveBeenCalled();
    expect(nodeAccessor.scope.get).not.toHaveBeenCalled();
    expect(getter).not.toHaveBeenCalled();
    expect(atom.resolve).not.toHaveBeenCalled();
  });

  it("fails closed on the first matching owner read error instead of borrowing another scope", () => {
    const cache = {};
    const atom = createAtom();
    const first = createScope(cache, new Set(allEfforts));
    const second = createScope(cache, new Set(allEfforts));
    first.scope.get.mockImplementation(() => {
      throw new Error("Native visibility unavailable");
    });
    expect(
      createReader(createState(atom, first.scope, second.scope))(
        cache,
        allEfforts,
      ),
    ).toEqual({
      status: "unverified",
      missingEfforts: [],
    });
    expect(second.scope.get).not.toHaveBeenCalled();
  });

  it.each([true, false])(
    "requires agreement among scopes sharing a picker cache (Max visible in first scope: %s)",
    (maxFirst) => {
      const cache = {};
      const atom = createAtom();
      const withMax = createScope(cache, new Set(["high", "max"]));
      const withoutMax = createScope(cache, new Set(["high"]));
      const scopes = maxFirst ? [withMax, withoutMax] : [withoutMax, withMax];
      expect(
        createReader(createState(atom, ...scopes.map(({ scope }) => scope)))(
          cache,
          ["high", "max"],
        ),
      ).toEqual({ status: "unverified", missingEfforts: [] });
      expect(withMax.scope.get.mock.calls).toEqual([[atom]]);
      expect(withoutMax.scope.get.mock.calls).toEqual([[atom]]);
    },
  );

  it("reports agreed visibility for requested efforts even when unrelated set members differ", () => {
    const cache = {};
    const atom = createAtom();
    const first = createScope(cache, new Set(["high", "medium"]));
    const second = createScope(cache, new Set(["low", "high"]));
    expect(
      createReader(createState(atom, first.scope, second.scope))(cache, [
        "high",
        "max",
      ]),
    ).toEqual({ status: "known", missingEfforts: ["max"] });
    expect(first.scope.get.mock.calls).toEqual([[atom]]);
    expect(second.scope.get.mock.calls).toEqual([[atom]]);
  });

  it("does not keep a verified result when another scope for the same cache is unreadable", () => {
    const cache = {};
    const atom = createAtom();
    const first = createScope(cache, new Set(allEfforts));
    const unreadable = createScope(cache, null);
    expect(
      createReader(createState(atom, first.scope, unreadable.scope))(
        cache,
        allEfforts,
      ),
    ).toEqual({ status: "unverified", missingEfforts: [] });
    expect(unreadable.scope.get.mock.calls).toEqual([[atom]]);
  });

  it("accepts a current owner after 691 aliases but bounds total scope reads at 2048", () => {
    const cache = {};
    const atom = createAtom();
    const wrong = createScope({}, new Set(allEfforts));
    const good = createScope(cache, new Set(allEfforts));
    const aliases = Array.from({ length: 691 }, () =>
      Object.defineProperties(
        {},
        Object.getOwnPropertyDescriptors(wrong.scope),
      ),
    );
    expect(
      createReader(createState(atom, ...aliases, good.scope))(cache, allEfforts)
        .status,
    ).toBe("known");
    good.scope.get.mockClear();
    const capped = Array.from({ length: 2048 }, () =>
      Object.defineProperties(
        {},
        Object.getOwnPropertyDescriptors(wrong.scope),
      ),
    );
    expect(
      createReader(createState(atom, ...capped, good.scope))(cache, allEfforts)
        .status,
    ).toBe("unverified");
    expect(good.scope.get).not.toHaveBeenCalled();
    expect(wrong.scope.get).not.toHaveBeenCalled();
  });

  it("rejects malformed or accessor canonical effort input without a native read", () => {
    const cache = {};
    const atom = createAtom();
    const { scope } = createScope(cache, new Set(allEfforts));
    const getter = vi.fn(() => "max");
    const read = createReader(createState(atom, scope));
    for (const efforts of [
      null,
      {},
      ["max", 1],
      Object.defineProperty([], "0", { get: getter }),
    ]) {
      expect(read(cache, efforts)).toEqual({
        status: "unverified",
        missingEfforts: [],
      });
    }
    expect(scope.get).not.toHaveBeenCalled();
    expect(getter).not.toHaveBeenCalled();
  });
});

describe("Codex Desktop managed native graded-effort reconciliation", () => {
  it("refreshes a mounted composer reading the resolved store atom and selects Max between Extra High and Ultra", () => {
    const model = "gpt-6.2-sol";
    const rows = allEfforts.map((reasoningEffort) => ({
      model,
      reasoningEffort,
    }));
    const nativeEfforts = allEfforts.filter((effort) => effort !== "max");
    const baseline = new Set(nativeEfforts);
    const cache = createManagedCache();
    const {
      scope,
      signal,
      chain,
      store,
      listeners,
      resolvedAtom,
      resolveSignal,
    } = createSubscribedScope(cache, baseline);
    const unrelatedAtom = { read: () => baseline };
    const foreignStore = { ...store, get: vi.fn((_atom: object) => baseline) };
    const readSnapshot = () => {
      const owner = chain.get(signal.scope.id)!;
      return owner.store.get(resolveSignal(owner, signal));
    };
    const subscribe = (listener: () => void) => {
      const owner = chain.get(signal.scope.id)!;
      return owner.store.sub(resolveSignal(owner, signal), listener);
    };
    const onSelectPower = vi.fn();
    function ComposerPicker({ refreshVersion }: { refreshVersion: number }) {
      const enabled = useSyncExternalStore(subscribe, readSnapshot);
      const powerSelections = rows.filter(({ reasoningEffort }) =>
        enabled.has(reasoningEffort),
      );
      return createElement(
        "div",
        { "data-refresh-version": refreshVersion },
        createElement(
          "ol",
          null,
          powerSelections.map(({ reasoningEffort }) =>
            createElement("li", { key: reasoningEffort }, reasoningEffort),
          ),
        ),
        createElement("input", {
          "aria-label": "Power",
          type: "range",
          defaultValue: 3,
          min: 0,
          max: powerSelections.length - 1,
          onChange: (event) =>
            onSelectPower(powerSelections[Number(event.currentTarget.value)]),
        }),
      );
    }
    const state = createState(signal, scope);
    state.payload!.modelNames = [model];
    state.payload!.models = [
      { model, supported_reasoning_levels: [...allEfforts] },
    ];
    const view = render(createElement(ComposerPicker, { refreshVersion: 0 }));
    const refreshNative = vi.fn((refreshVersion: number) => {
      view.rerender(createElement(ComposerPicker, { refreshVersion }));
    });
    state.reasoningQueryCaches = new Map([[cache, { refreshNative }]]);
    const reconcile = createReconciler(state);
    const visibleEfforts = () =>
      view.getAllByRole("listitem").map((row) => row.textContent);
    const originalGet = store.get;

    expect(visibleEfforts()).toEqual(nativeEfforts);
    expect(store.sub).toHaveBeenCalledWith(resolvedAtom, expect.any(Function));
    act(() => {
      expect(reconcile(allEfforts)).toMatchObject({
        status: "known",
        managed: true,
        patchedScopes: 1,
      });
    });
    expect(visibleEfforts()).toEqual(allEfforts);
    const slider = view.getByRole("slider", { name: "Power" });
    expect(slider).toHaveAttribute("max", "5");
    fireEvent.change(slider, { target: { value: "4" } });
    expect(onSelectPower).toHaveBeenLastCalledWith({
      model,
      reasoningEffort: "max",
    });
    expect(readSnapshot()).toBe(readSnapshot());
    expect(store.get(unrelatedAtom)).toBe(baseline);
    expect(foreignStore.get(resolvedAtom)).toBe(baseline);
    expect(baseline.has("max")).toBe(false);
    expect(store.set).not.toHaveBeenCalled();

    act(() => {
      expect(reconcile([])).toMatchObject({
        managed: false,
        restoredScopes: 1,
      });
    });
    expect(visibleEfforts()).toEqual(nativeEfforts);
    expect(store.get).toBe(originalGet);
    expect(readSnapshot()).toBe(baseline);
    view.unmount();
    expect(listeners.size).toBe(0);
  });

  it("refuses native visibility when the composer and scope getter resolve different stores", () => {
    const cache = createManagedCache();
    const baseline = new Set(allEfforts.filter((effort) => effort !== "max"));
    const { scope, signal, node, chain, store, resolvedAtom } =
      createSubscribedScope(cache, baseline);
    const otherStore = { ...store, get: vi.fn((_atom: object) => baseline) };
    chain.set(signal.scope.id, {
      ...node,
      store: otherStore,
      cachedBindings: new WeakMap([[signal, resolvedAtom]]),
    });
    const originalScopeGet = scope.get;
    const originalStoreGet = store.get;
    const originalOtherStoreGet = otherStore.get;
    const state = createState(signal, scope);

    expect(createReconciler(state)(allEfforts)).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(scope.get).toBe(originalScopeGet);
    expect(store.get).toBe(originalStoreGet);
    expect(otherStore.get).toBe(originalOtherStoreGet);
    expect(scope.get(signal)).toBe(baseline);
    expect(store.get(resolvedAtom)).toBe(baseline);
    expect(otherStore.get(resolvedAtom)).toBe(baseline);
  });

  it("restores one store getter shared by two managed owners of the same resolved atom", () => {
    const cache = createManagedCache();
    const baseline = new Set(allEfforts.filter((effort) => effort !== "max"));
    const { scope, signal, node, chain, store, resolvedAtom } =
      createSubscribedScope(cache, baseline);
    const sibling = createScope(cache, baseline).scope;
    Object.assign(sibling, { node, chain, get: scope.get });
    const originalStoreGet = store.get;
    const originalScopeGet = scope.get;
    const state = createState(signal, scope, sibling);
    const reconcile = createReconciler(state);

    expect(reconcile(allEfforts)).toMatchObject({
      status: "known",
      patchedScopes: 2,
    });
    const projected = store.get(resolvedAtom);
    expect(projected.has("max")).toBe(true);
    expect(scope.get(signal)).toBe(projected);
    expect(sibling.get(signal)).toBe(projected);

    expect(reconcile([])).toMatchObject({ managed: false, restoredScopes: 2 });
    expect(store.get).toBe(originalStoreGet);
    expect(scope.get).toBe(originalScopeGet);
    expect(sibling.get).toBe(originalScopeGet);
    expect(store.get(resolvedAtom)).toBe(baseline);
  });

  it("retains one store getter when reinjection discovers another managed owner", () => {
    const cache = createManagedCache();
    const baseline = new Set(allEfforts.filter((effort) => effort !== "max"));
    const { scope, signal, node, chain, store, resolvedAtom } =
      createSubscribedScope(cache, baseline);
    const originalGet = store.get;
    const state = createState(signal, scope);
    expect(createReconciler(state)(allEfforts)).toMatchObject({
      status: "known",
      patchedScopes: 1,
    });
    const projectedGet = store.get;

    const sibling = createScope(cache, baseline).scope;
    Object.assign(sibling, { node, chain, get: scope.get });
    state.scopedAppServerScopeCandidates = new Set([scope, sibling]);
    const reconcileAfterReinjection = createReconciler(state);
    expect(reconcileAfterReinjection(allEfforts)).toMatchObject({
      status: "known",
      patchedScopes: 2,
    });
    expect(store.get).toBe(projectedGet);
    expect(store.get(resolvedAtom).has("max")).toBe(true);

    expect(reconcileAfterReinjection([])).toMatchObject({ restoredScopes: 2 });
    expect(store.get).toBe(originalGet);
    expect(store.get(resolvedAtom)).toBe(baseline);
  });

  it("reuses the current catalog effort projection across composer snapshots", () => {
    const cache = createManagedCache();
    const baseline = new Set(allEfforts.filter((effort) => effort !== "max"));
    const { scope, signal, store, resolvedAtom } = createSubscribedScope(
      cache,
      baseline,
    );
    const state = createState(signal, scope);
    const catalog = state.payload!;
    const readModels = vi.fn(() => catalog.models);
    state.payload = {
      ...catalog,
      get models() {
        return readModels();
      },
    };
    const reconcile = createReconciler(state);
    expect(reconcile(allEfforts)).toMatchObject({ status: "known" });
    expect(readModels).toHaveBeenCalled();
    readModels.mockClear();

    const projected = store.get(resolvedAtom);
    expect(projected.has("max")).toBe(true);
    expect(store.get(resolvedAtom)).toBe(projected);
    expect(readModels).not.toHaveBeenCalled();

    state.payload = { ...catalog, models: [] };
    expect(store.get(resolvedAtom)).toBe(baseline);
    expect(reconcile([])).toMatchObject({ restoredScopes: 1 });
  });

  it("notifies the explicit picker refresh boundary without mutating native scope state", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(allEfforts.slice(0, 4));
    const { scope } = createScope(cache, enabled);
    const refreshNative = vi.fn();
    const refreshFallback = vi.fn();
    const legacyRefresh = vi.fn();
    const state = createState(atom, scope);
    state.reasoningQueryCaches = new Map<object, object>([
      [cache, { refreshNative, refresh: refreshFallback }],
      [{}, { refresh: legacyRefresh }],
    ]);
    const reconcile = createReconciler(state);

    expect(reconcile(["max"])).toMatchObject({
      status: "known",
      managed: true,
      patchedScopes: 1,
    });
    expect(refreshNative).toHaveBeenCalledOnce();
    expect(refreshFallback).not.toHaveBeenCalled();
    expect(legacyRefresh).toHaveBeenCalledOnce();
    expect(scope.set).not.toHaveBeenCalled();
    expect(scope.watch).not.toHaveBeenCalled();
  });

  it("projects missing graded efforts into mounted native picker props and restores them", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(allEfforts.slice(0, 4));
    const { scope } = createScope(cache, enabled);
    const originalSelections = allEfforts
      .filter((effort) => effort !== "max")
      .map((reasoningEffort, powerSettingIndex) => ({
        id: `fixture:${reasoningEffort}`,
        model: "fixture",
        modelLabel: "Fixture",
        reasoningEffort,
        powerSettingIndex,
        isLocked: false,
      }));
    const props = {
      selectedLabelCandidate: {
        id: "fixture:ultra",
        model: "fixture",
        modelLabel: "Fixture",
        reasoningEffort: "ultra",
      },
      onSelectPower: vi.fn(),
      powerSelections: originalSelections,
      triggerConfig: {},
    };
    const fiber = { memoizedProps: props };
    const button = {
      isConnected: true,
      closest: vi.fn(() => button),
    };
    const marker = { closest: vi.fn(() => button) };
    const state = createState(atom, scope);
    state.nativeReasoningVisibilityFiberPath = () => [fiber];
    const reconcile = createReconciler(state, {
      getElementById: () => null,
      querySelectorAll: () => [marker],
    });

    expect(reconcile(allEfforts)).toMatchObject({
      status: "known",
      managed: true,
      patchedScopes: 1,
    });
    expect(props.powerSelections.map((row) => row.reasoningEffort)).toEqual(
      allEfforts,
    );
    expect(props.powerSelections.map((row) => row.powerSettingIndex)).toEqual([
      0, 1, 2, 3, 4, 5,
    ]);
    expect(props.powerSelections).not.toBe(originalSelections);
    expect(state.nativeReasoningVisibilityPowerPatches?.size).toBe(1);

    expect(reconcile([])).toMatchObject({ managed: false, restoredScopes: 1 });
    expect(props.powerSelections).toBe(originalSelections);
    expect(state.nativeReasoningVisibilityPowerPatches?.size).toBe(0);
  });

  it("exposes a declared graded None only for the model that supports it", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(["medium", "high"]);
    const { scope } = createScope(cache, enabled);
    const state = createState(atom, scope);
    state.payload!.modelNames = ["fixture", "required-thinking"];
    state.payload!.models = [
      {
        model: "fixture",
        supported_reasoning_levels: ["none", "medium", "high"],
        reasoning: { controlKind: "graded", disableAllowed: true },
      },
      {
        model: "required-thinking",
        supported_reasoning_levels: ["medium", "high"],
        reasoning: { controlKind: "graded", disableAllowed: false },
      },
    ];
    const triggers = state.payload!.modelNames.map((model) => {
      const powerSelections = ["medium", "high"].map((reasoningEffort) => ({
        id: `${model}:${reasoningEffort}`,
        model,
        reasoningEffort,
      }));
      const props = {
        selectedLabelCandidate: powerSelections[0],
        onSelectPower: vi.fn(),
        powerSelections,
        triggerConfig: {},
      };
      return { props, button: { isConnected: true } };
    });
    state.nativeReasoningVisibilityFiberPath = (button) =>
      triggers
        .filter((trigger) => trigger.button === button)
        .map(({ props }) => ({ memoizedProps: props }));
    const reconcile = createReconciler(state, {
      getElementById: () => null,
      querySelectorAll: () =>
        triggers.map(({ button }) => ({ closest: () => button })),
    });

    expect(reconcile(["none", "medium", "high"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
    });
    expect(scope.get(atom).has("none")).toBe(true);
    expect(enabled.has("none")).toBe(false);
    expect(
      triggers[0].props.powerSelections.map((row) => row.reasoningEffort),
    ).toEqual(["none", "medium", "high"]);
    expect(
      triggers[1].props.powerSelections.map((row) => row.reasoningEffort),
    ).toEqual(["medium", "high"]);
  });

  it("wraps only the exact current managed scope and restores it on release", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(allEfforts.slice(0, 4));
    const { scope } = createScope(cache, enabled);
    const originalGet = scope.get;
    const state = createState(atom, scope);
    const reconcile = createReconciler(state);

    expect(reconcile(["low", "high", "max"])).toMatchObject({
      status: "known",
      managed: true,
      patchedScopes: 1,
    });
    expect(scope.get(atom)).toEqual(new Set([...enabled, "max"]));
    expect(originalGet).toHaveBeenCalledWith(atom);
    expect(reconcile(["low", "high", "max"]).patchedScopes).toBe(1);
    expect(state.nativeReasoningVisibilityPatches?.size).toBe(1);

    const restore = new Function(
      "state",
      "window",
      "document",
      `${discovery}\n${native}\nreturn restoreCodexNativeReasoningVisibility;`,
    )(state, fixtureWindow, fixtureDocument) as () => number;
    expect(restore()).toBe(1);
    expect(scope.get).toBe(originalGet);
    expect(scope.get(atom)).toBe(enabled);
    expect(state.nativeReasoningVisibilityPatches?.size).toBe(0);
  });

  it("rolls back the native bridge when a second scope on the same cache cannot be patched", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const original = new Set(["high"]);
    const first = createScope(cache, original);
    const firstGet = first.scope.get;
    const unreadable = createScope(cache, { high: true });
    const state = createState(atom, first.scope);
    const reconcile = createReconciler(state);
    expect(reconcile(["high", "max"]).status).toBe("known");
    expect(first.scope.get(atom).has("max")).toBe(true);

    state.scopedAppServerScopeCandidates = new Set([
      first.scope,
      unreadable.scope,
    ]);
    expect(reconcile(["high", "max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      restoredScopes: 1,
      refusalReason: "native_set_unverified",
    });
    expect(first.scope.get).toBe(firstGet);
    expect(first.scope.get(atom)).toBe(original);
    expect(state.nativeReasoningVisibilityPatches?.size).toBe(0);
  });

  it("rebinds the native bridge when a mounted scope changes to another managed cache", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const first = createScope(cache, new Set(["high"]));
    const second = createScope(createManagedCache(), new Set(["high"]));
    const state = createState(atom, first.scope);
    const reconcile = createReconciler(state);
    expect(reconcile(["high", "max"]).status).toBe("known");
    const oldWrapper = first.scope.get;

    first.scope.node.queryClient = second.client;
    expect(first.scope.get(atom).has("max")).toBe(false);
    expect(reconcile(["high", "max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      restoredScopes: 1,
    });
    expect(first.scope.get).not.toBe(oldWrapper);
    expect(first.scope.get(atom).has("max")).toBe(true);
  });

  it.each([
    {
      name: "Boolean transport aliases",
      row: {
        supported_reasoning_levels: [],
        ccSwitchReasoningControl: {
          kind: "boolean",
          disableAllowed: true,
          fingerprint: "fixture-boolean",
        },
      },
      requested: ["none", "medium"],
    },
    {
      name: "budget-only control with residual levels",
      row: {
        supported_reasoning_levels: ["high"],
        reasoning: { controlKind: "budget" },
      },
      requested: ["high"],
    },
    {
      name: "synthetic Ultra overlay",
      row: { supported_reasoning_levels: ["ultra"] },
      requested: ["ultra"],
    },
    {
      name: "reasoning-disabled token",
      row: { supported_reasoning_levels: ["none"] },
      requested: ["none"],
    },
    {
      name: "unknown native enum",
      row: { supported_reasoning_levels: ["fixture-unknown-effort"] },
      requested: ["fixture-unknown-effort"],
    },
  ])(
    "does not create a graded visibility bridge for $name",
    ({ row, requested }) => {
      const cache = createManagedCache();
      const atom = createAtom();
      const enabled = new Set<string>();
      const { scope } = createScope(cache, enabled);
      const originalGet = scope.get;
      const state = createState(atom, scope);
      state.payload!.models = [{ model: "fixture", ...row }];
      const reconcile = createReconciler(state);
      expect(reconcile(requested)).toMatchObject({
        status: "known",
        managed: false,
        patchedScopes: 0,
      });
      expect(scope.get).toBe(originalGet);
      expect(scope.get).not.toHaveBeenCalled();
      expect([...enabled]).toEqual([]);
    },
  );

  it("does not augment a borrowed getter or a scope whose renderer owner became uncertain", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(allEfforts.slice(0, 4));
    const { scope } = createScope(cache, enabled);
    const originalGet = scope.get;
    const state = createState(atom, scope);
    const reconcile = createReconciler(state);
    expect(reconcile(["max"]).patchedScopes).toBe(1);
    const patchedGet = scope.get;
    const foreignThis = createScope(cache, enabled).scope;

    expect(patchedGet.call(foreignThis, atom)).toBe(enabled);
    state.pendingReactNodes = new Set([{}]);
    expect(scope.get(atom)).toBe(enabled);
    expect(state.nativeReasoningVisibilityEnabled).toBe(true);
    expect(originalGet).toHaveBeenCalledTimes(3);
  });

  it("fails closed for foreign caches and incomplete ownership without reading native atoms", () => {
    const localCache = createManagedCache();
    const foreignCache = { getAll: () => [] };
    const atom = createAtom();
    const local = createScope(foreignCache, new Set(allEfforts));
    const state = createState(atom, local.scope);
    const reconcile = createReconciler(state);
    expect(reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(local.scope.get).not.toHaveBeenCalled();

    const incomplete = createScope(localCache, new Set(allEfforts));
    Object.defineProperty(incomplete.scope.node, "queryClient", {
      value: null,
    });
    state.scopedAppServerScopeCandidates = new Set([incomplete.scope]);
    expect(reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(incomplete.scope.get).not.toHaveBeenCalled();
  });

  it("stops exposing removed efforts and restores the wrapper when no native effort remains", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(allEfforts.slice(0, 4));
    const { scope } = createScope(cache, enabled);
    const originalGet = scope.get;
    const state = createState(atom, scope);
    const reconcile = createReconciler(state);
    expect(reconcile(["max"]).patchedScopes).toBe(1);
    state.payload!.models![0].supported_reasoning_levels = ["low", "high"];
    expect(reconcile(["low", "high"])).toMatchObject({
      managed: true,
      patchedScopes: 1,
    });
    expect(scope.get(atom)).toBe(enabled);
    expect(scope.get(atom).has("max")).toBe(false);
    state.payload!.models![0].supported_reasoning_levels = [];
    expect(reconcile([])).toMatchObject({ managed: false, restoredScopes: 1 });
    expect(scope.get).toBe(originalGet);
    expect(scope.get(atom)).toBe(enabled);
  });
});

const createReconciler = (state: State, document = fixtureDocument) =>
  new Function(
    "state",
    "window",
    "document",
    `const nativeBooleanCurrentFiberPath = state.nativeReasoningVisibilityFiberPath;
    ${pickerCore}
    ${pickerDiagnostics}
    ${discovery}\n${native}\nreturn reconcileCodexNativeReasoningVisibility;`,
  )(state, fixtureWindow, document) as (efforts: unknown) => {
    status: string;
    managed: boolean;
    patchedScopes: number;
    restoredScopes: number;
    refusalReason: string | null;
    ownerScopeCount: number;
    ownerFailureCounts: Record<string, number>;
    canonicalOwnerRefusalReason: string | null;
    canonicalOwnerCounts: {
      appServerStatusAtomCount: number;
      uniqueBrandCount: number;
      hintCount: number;
      pendingNodeCount: number;
      hintScanStatus: string;
      hintScanReason: string | null;
      committedFiberCount: number;
      committedProviderCount: number;
    };
  };
const createManagedCache = (
  queryKey: readonly unknown[] = [
    "models",
    "list",
    "local",
    "apikey",
    "provider",
    "codex_model_router_v2",
  ],
) => ({ getAll: () => [{ queryKey }] });

const createCurrentCacheReader = (state: State) =>
  new Function(
    "state",
    "window",
    "document",
    `${discovery}\n${native}\nreturn () => codexCurrentNativeReasoningOwnerProof()?.caches ?? null;`,
  )(state, fixtureWindow, fixtureDocument) as () => Set<object> | null;

const createScannedReconciler = (
  state: State,
  root: object | null,
  document = fixtureDocument,
  timers: { setInterval?: (callback: () => void) => number } = {},
) =>
  new Function(
    "state",
    "window",
    "document",
    "monotonicNow",
    "yieldReactDiscovery",
    `const nativeBooleanCurrentFiberPath = state.nativeReasoningVisibilityFiberPath;
    const recordFailure = () => {};
    ${pickerCore}
${pickerDiagnostics}
${discovery}
${native}
return {
      scan: codexRendererScopeCandidates,
      snapshotCurrent: codexRendererScopeSnapshotIsCurrent,
      caches: () => codexCurrentNativeReasoningOwnerProof()?.caches ?? null,
      reconcile: reconcileCodexNativeReasoningVisibility,
    };`,
  )(
    state,
    { __codexRoot: { _internalRoot: { current: root } }, ...timers },
    document,
    () => 0,
    async () => {},
  ) as {
    scan: () => Promise<object[]>;
    snapshotCurrent: () => boolean;
    caches: () => Set<object> | null;
    reconcile: ReturnType<typeof createReconciler>;
  };

describe("Codex Desktop committed native reasoning providers", () => {
  const createContext = (displayName: string) => {
    const context = { $$typeof: Symbol.for("react.context"), displayName };
    return Object.assign(context, {
      Provider: context,
      Consumer: { $$typeof: Symbol.for("react.consumer"), _context: context },
    });
  };

  type Fiber = {
    tag: number;
    child?: Fiber;
    sibling?: Fiber;
    type?: object;
    memoizedProps?: object;
    memoizedState?: object;
    dependencies?: object;
    stateNode?: { current: Fiber | null };
  };

  const fixture = () => {
    const brand = { id: Symbol(), __scopeBrand: "native-reasoning" };
    const atom = { ...createAtom(), scope: brand, cache: "cached" };
    const provider = () => null;
    const state = createState(atom);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    state.nativeReasoningVisibilityProviders = new Map([[atom, provider]]);
    const chainContext = createContext("chain");
    const clientContext = createContext("query-client");
    const brandContext = createContext(brand.__scopeBrand);
    const rootState: { current: Fiber | null } = { current: null };
    const commit = (child: Fiber) => {
      rootState.current = { tag: 3, stateNode: rootState, child };
      return rootState.current;
    };
    const rootContainer = {
      __reactContainerFixture: { stateNode: rootState },
    };
    const api = createScannedReconciler(state, null, {
      getElementById: () => rootContainer,
    });
    const owner = (
      cache = { ...createManagedCache(), subscribe: vi.fn(() => () => {}) },
    ) => {
      const baseline = new Set(["high"]);
      const { node, store, resolvedAtom } = createSubscribedScope(
        cache,
        baseline,
      );
      Object.assign(node, { token: brand, parent: undefined });
      node.cachedBindings.set(atom, resolvedAtom);
      const chain = new Map([[brand.id, node]]);
      const fiber: Fiber = {
        tag: 0,
        type: provider,
        memoizedProps: { scope: brand },
        dependencies: {
          firstContext: {
            context: chainContext,
            next: { context: clientContext, memoizedValue: node.queryClient },
          },
        },
        child: {
          tag: 10,
          type: chainContext,
          memoizedProps: { value: chain },
          child: {
            tag: 10,
            type: brandContext,
            memoizedProps: { value: chain },
          },
        },
      };
      return { baseline, cache, fiber, node, resolvedAtom, store };
    };
    return { api, atom, commit, owner, provider, state };
  };

  it("registers the exact committed cache and refuses a transient replacement at the handoff", () => {
    const { api, commit, owner, state } = fixture();
    const { baseline, cache, fiber, node, resolvedAtom, store } = owner();
    const replacement = owner().cache;
    commit(fiber);

    node.queryClient.getQueryCache
      .mockReturnValueOnce(cache)
      .mockReturnValueOnce(cache)
      .mockReturnValueOnce(replacement);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      refusalReason: "owner_cache_inventory_unverified",
    });
    expect(state.modelPickerQueryClients).toBeUndefined();
    expect(cache.subscribe).not.toHaveBeenCalled();
    expect(replacement.subscribe).not.toHaveBeenCalled();
    expect(store.get(resolvedAtom)).toBe(baseline);

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
    });
    expect(state.modelPickerQueryClients).toEqual(
      new Map([[cache, node.queryClient]]),
    );
    expect(cache.subscribe).toHaveBeenCalledTimes(1);
    expect(store.get(resolvedAtom)).toEqual(new Set(["high", "max"]));
  });

  it("reconciles the structured local model-list key in the committed AppScope cache", () => {
    const { api, commit, owner, state } = fixture();
    const queryKey = [
      "models",
      "list",
      "local",
      "chatgpt",
      100,
      "fixture-account",
      { modelProvider: "codex_model_router_v2" },
      "fixture-catalog",
    ];
    const { cache, fiber, node, resolvedAtom, store } = owner({
      ...createManagedCache(queryKey),
      subscribe: vi.fn(() => () => {}),
    });
    commit(fiber);

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      managed: true,
      patchedScopes: 1,
    });
    expect(state.modelPickerQueryClients).toEqual(
      new Map([[cache, node.queryClient]]),
    );
    expect(state.reasoningQueryCaches?.has(cache)).toBe(true);
    expect(store.get(resolvedAtom)).toEqual(new Set(["high", "max"]));
  });

  it("retries a failed observer subscription without keeping a partial cache entry", () => {
    const { api, commit, owner, state } = fixture();
    const { baseline, cache, fiber, resolvedAtom, store } = owner();
    commit(fiber);
    cache.subscribe.mockImplementationOnce(() => {
      throw new Error("Fixture subscription failed");
    });

    const failed = api.reconcile(["max"]);
    expect(state.reasoningQueryCaches?.has(cache) ?? false).toBe(false);
    expect(failed).toMatchObject({ status: "unverified", patchedScopes: 0 });
    expect(store.get(resolvedAtom)).toBe(baseline);

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
    });
    expect(cache.subscribe).toHaveBeenCalledTimes(2);
    expect(state.reasoningQueryCaches?.has(cache)).toBe(true);
    expect(store.get(resolvedAtom)).toEqual(new Set(["high", "max"]));
  });

  it("proves one managed cache when a large unrelated graph exhausts the hint scan", () => {
    const { api, atom, commit, owner, provider, state } = fixture();
    const { baseline, fiber, resolvedAtom, store } = owner();
    const unrelated = Array.from({ length: 320 }, () =>
      Array.from({ length: 320 }, () => ({})),
    );
    const root = commit(fiber);
    root.memoizedState = { unrelated, aliases: Array(1000).fill(unrelated) };

    state.nativeReasoningVisibilityProviders = undefined;
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "hints_incomplete",
      canonicalOwnerCounts: { hintCount: 0, hintScanReason: "object_limit" },
    });
    expect(store.get(resolvedAtom)).toBe(baseline);

    state.nativeReasoningVisibilityProviders = new Map([[atom, provider]]);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerCounts: {
        hintCount: 0,
        committedFiberCount: 4,
        committedProviderCount: 1,
      },
    });
    expect(store.get(resolvedAtom)).toEqual(new Set(["high", "max"]));
    expect(store.get({})).toBe(baseline);
    expect(atom.resolve).not.toHaveBeenCalled();
  });

  it("refuses a competing cache beyond the generic 30,000-Fiber limit", () => {
    const { api, commit, owner } = fixture();
    const first = owner();
    const last = owner();
    let next = last.fiber;
    for (let index = 0; index < 30_000; index += 1)
      next = { tag: 5, sibling: next };
    first.fiber.sibling = next;
    commit(first.fiber);

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "provider_cache_ambiguous",
      canonicalOwnerCounts: {
        committedFiberCount: 30_005,
        committedProviderCount: 2,
      },
    });
    expect(first.store.get(first.resolvedAtom)).toBe(first.baseline);
    expect(last.store.get(last.resolvedAtom)).toBe(last.baseline);
  });

  it("stops projecting Max after a commit introduces a competing cache", () => {
    const { api, commit, owner } = fixture();
    const first = owner();
    const competing = owner();
    const originalGet = first.store.get;
    commit(first.fiber);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
    });
    const projected = first.store.get(first.resolvedAtom);
    expect(projected).toEqual(new Set(["high", "max"]));
    expect(first.store.get(first.resolvedAtom)).toBe(projected);

    commit({ ...first.fiber, sibling: competing.fiber });
    expect(first.store.get(first.resolvedAtom)).toBe(first.baseline);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      restoredScopes: 1,
      canonicalOwnerRefusalReason: "provider_cache_ambiguous",
    });
    expect(first.store.get).toBe(originalGet);
    expect(competing.store.get(competing.resolvedAtom)).toBe(
      competing.baseline,
    );
  });

  it("refuses a provider with accessor-backed chain evidence without invoking it", () => {
    const { api, commit, owner } = fixture();
    const { baseline, fiber, resolvedAtom, store } = owner();
    const get = vi.fn(() => {
      throw new Error("A provider accessor must not be invoked");
    });
    Object.defineProperty(fiber.child!.memoizedProps, "value", { get });
    commit(fiber);

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(get).not.toHaveBeenCalled();
    expect(store.get(resolvedAtom)).toBe(baseline);
  });
});

describe("Codex Desktop retained native ownership provenance", () => {
  it.each(["replaced", "detached"])(
    "keeps Max through a React alternate commit and clears it when the scope is %s",
    async (change) => {
      const cache = createManagedCache();
      const baseline = new Set(allEfforts.filter((effort) => effort !== "max"));
      const { scope, signal, node, chain, store, resolvedAtom } =
        createSubscribedScope(cache, baseline);
      const owner = {
        scope: signal.scope,
        chain,
        node,
        queryClient: node.queryClient,
        get: scope.get,
        set: scope.set,
        watch: scope.watch,
      };
      const readSnapshot = () => store.get(resolvedAtom);
      const subscribe = (listener: () => void) =>
        store.sub(resolvedAtom, listener);
      function Composer({
        revision,
      }: {
        owner: object | null;
        revision: number;
      }) {
        const efforts = useSyncExternalStore(subscribe, readSnapshot);
        return createElement(
          "output",
          { "data-revision": revision },
          efforts.has("max") ? "Max" : "Extra High",
        );
      }
      const view = render(createElement(Composer, { owner, revision: 0 }));
      const containerKey = Object.keys(view.container).find((key) =>
        key.startsWith("__reactContainer"),
      )!;
      const root = Object.getOwnPropertyDescriptor(view.container, containerKey)
        ?.value.stateNode as { current: { alternate: object | null } };
      const state = createState(signal);
      state.appServerStatusAtoms = [signal];
      const api = createScannedReconciler(state, null, {
        getElementById: () => view.container,
      });
      const originalGet = store.get;
      expect(await api.scan()).toContain(owner);
      expect(api.snapshotCurrent()).toBe(true);
      expect(api.reconcile(["max"])).toMatchObject({
        status: "known",
        patchedScopes: 1,
      });
      const projected = readSnapshot();
      expect(projected.has("max")).toBe(true);

      const firstCommit = root.current;
      view.rerender(createElement(Composer, { owner, revision: 1 }));
      expect(root.current).not.toBe(firstCommit);
      expect(root.current.alternate).toBe(firstCommit);
      expect(firstCommit.alternate).toBe(root.current);
      expect(readSnapshot()).toBe(projected);
      expect(view.getByRole("status")).toHaveTextContent("Max");

      const nextOwner = change === "replaced" ? { ...owner } : null;
      view.rerender(createElement(Composer, { owner: nextOwner, revision: 2 }));
      expect(readSnapshot()).toBe(baseline);
      expect(api.reconcile(["max"])).toMatchObject({
        status: "unverified",
        patchedScopes: 0,
        restoredScopes: 1,
      });
      expect(store.get).toBe(originalGet);
      expect(readSnapshot()).toBe(baseline);
    },
  );

  it("validates complete scope snapshots once per reconciliation phase", async () => {
    const atom = createAtom();
    const cache = createManagedCache();
    const getAll = vi.spyOn(cache, "getAll");
    const { scope } = createScope(cache, new Set(["high"]));
    const { scope: secondScope } = createScope(cache, new Set(["high"]));
    const state = createState(atom, scope, secondScope);
    const ownKeys = vi.fn(Reflect.ownKeys);
    const api = createScannedReconciler(state, {
      memoizedState: new Proxy({ owner: scope, secondScope }, { ownKeys }),
    });

    await api.scan();
    expect(api.snapshotCurrent()).toBe(true);
    ownKeys.mockClear();

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 2,
    });
    expect(ownKeys).toHaveBeenCalledTimes(2);
    expect(getAll).toHaveBeenCalledTimes(2);
  });

  it("uses an exact current atom owner when broad discovery is capped", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const canonical = createScope(cache, new Set(["high"]));
    (canonical.scope as Record<string, unknown>).scope = brand;
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { current: canonical.scope },
    });

    expect(api.snapshotCurrent()).toBe(false);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      refusalReason: null,
    });
    expect(canonical.scope.get(atom).has("max")).toBe(true);
  });

  it("completes the branded owner proof beyond the per-Fiber discovery cap", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const canonical = createScope(cache, new Set(["high"]));
    (canonical.scope as Record<string, unknown>).scope = atom.scope;
    const values: Record<string, unknown> = { owner: canonical.scope };
    for (let index = 0; index < 2048; index += 1)
      values[`unrelated${index}`] = {};
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, { memoizedState: values });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerRefusalReason: null,
      canonicalOwnerCounts: {
        hintCount: 1,
        hintScanStatus: "complete",
        hintScanReason: null,
      },
    });
    expect(canonical.scope.get(atom).has("max")).toBe(true);
  });

  it("accepts a current branded owner when the retained candidate object is stale", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const retained = createScope(cache, new Set(["high"])).scope;
    const current = createScope(cache, new Set(["high"])).scope;
    (retained as Record<string, unknown>).scope = brand;
    (current as Record<string, unknown>).scope = brand;
    const state = createState(atom, retained);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: {
        current,
        unrelated: Object.fromEntries(
          Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
        ),
      },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerRefusalReason: null,
    });
    expect(current.get(atom).has("max")).toBe(true);
    expect(retained.get).not.toHaveBeenCalled();
  });

  it("ignores stale same-brand candidates retained from earlier scans", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const stale = createScope(cache, new Set(["high"])).scope;
    const retained = createScope(cache, new Set(["high"])).scope;
    const current = createScope(cache, new Set(["high"])).scope;
    for (const scope of [stale, retained, current])
      (scope as Record<string, unknown>).scope = brand;
    const state = createState(atom, stale, retained);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: {
        current,
        unrelated: Object.fromEntries(
          Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
        ),
      },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerRefusalReason: null,
    });
    expect(current.get(atom).has("max")).toBe(true);
    expect(stale.get).not.toHaveBeenCalled();
    expect(retained.get).not.toHaveBeenCalled();
  });

  it("ignores retained candidates from unrelated dependency brands", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const canonical = createScope(cache, new Set(["high"])).scope;
    const unrelated = createScope(
      createManagedCache(),
      new Set(["high"]),
    ).scope;
    (canonical as Record<string, unknown>).scope = atom.scope;
    (unrelated as Record<string, unknown>).scope = {};
    const state = createState(atom, unrelated);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: {
        current: canonical,
        unrelated: Object.fromEntries(
          Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
        ),
      },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerRefusalReason: null,
    });
    expect(canonical.get(atom).has("max")).toBe(true);
    expect(unrelated.get).not.toHaveBeenCalled();
  });

  it("rejects conflicting caches found before the per-Fiber discovery cap", () => {
    const atom = createAtom();
    const first = createScope(createManagedCache(), new Set(["high"]));
    const second = createScope(createManagedCache(), new Set(["high"]));
    (first.scope as Record<string, unknown>).scope = atom.scope;
    (second.scope as Record<string, unknown>).scope = atom.scope;
    const values: Record<string, unknown> = {
      first: first.scope,
      second: second.scope,
    };
    for (let index = 0; index < 2048; index += 1)
      values[`unrelated${index}`] = {};
    const state = createState(atom, first.scope, second.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, { memoizedState: values });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "hints_ambiguous",
      canonicalOwnerCounts: {
        hintCount: 2,
        hintScanStatus: "complete",
        hintScanReason: null,
      },
      ownerFailureCounts: { canonical_owner_unverified: 1 },
    });
    expect(first.scope.get).not.toHaveBeenCalled();
    expect(second.scope.get).not.toHaveBeenCalled();
  });

  it("refuses a previously unseen conflicting scope beyond the old per-Fiber cap", () => {
    const atom = createAtom();
    const first = createScope(createManagedCache(), new Set(["high"]));
    const unseen = createScope(createManagedCache(), new Set(["high"]));
    for (const { scope } of [first, unseen])
      (scope as Record<string, unknown>).scope = atom.scope;
    const values: Record<string, unknown> = { first: first.scope };
    for (let index = 0; index < 2048; index += 1)
      values[`unrelated${index}`] = {};
    values.unseen = unseen.scope;
    const state = createState(atom, first.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, { memoizedState: values });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "hints_ambiguous",
      canonicalOwnerCounts: { hintCount: 2, hintScanStatus: "complete" },
    });
    expect(first.scope.get).not.toHaveBeenCalled();
    expect(unseen.scope.get).not.toHaveBeenCalled();
  });

  it.each([64, 96])(
    "verifies all %i mounted scopes sharing one managed cache",
    (scopeCount) => {
      const cache = createManagedCache();
      const getAll = vi.spyOn(cache, "getAll");
      const atom = createAtom();
      const brand = atom.scope;
      const scopes = Array.from({ length: scopeCount }, () => {
        const candidate = createScope(cache, new Set(["high"])).scope;
        (candidate as Record<string, unknown>).scope = brand;
        return candidate;
      });
      const state = createState(atom, scopes[0]);
      state.appServerStatusAtoms = [atom];
      state.scopedAppServerScopeScanComplete = false;
      const values = Object.fromEntries(
        scopes.map((scope, index) => [`scope${index}`, scope]),
      );
      const ownKeys = vi.fn(Reflect.ownKeys);
      const api = createScannedReconciler(state, {
        memoizedState: new Proxy(values, { ownKeys }),
      });

      expect(api.reconcile(["max"])).toMatchObject({
        status: "known",
        patchedScopes: scopeCount,
        canonicalOwnerRefusalReason: null,
        canonicalOwnerCounts: { hintCount: scopeCount },
      });
      expect(getAll.mock.calls.length).toBeLessThanOrEqual(2);
      const reconciliationScans = ownKeys.mock.calls.length;
      expect(scopes.every((scope) => scope.get(atom).has("max"))).toBe(true);
      expect(ownKeys).toHaveBeenCalledTimes(reconciliationScans);
    },
  );

  it.each([false, true])(
    "checks all branded owners and exact mounting behind scalar fields (conflicting cache: %s)",
    (conflictingCache) => {
      const cache = createManagedCache();
      const atom = createAtom();
      const canonical = createScope(cache, new Set(["high"]));
      const second = createScope(createManagedCache(), new Set(["high"]));
      (canonical.scope as Record<string, unknown>).scope = atom.scope;
      (second.scope as Record<string, unknown>).scope = atom.scope;
      const values: Record<string, unknown> = Object.fromEntries(
        Array.from({ length: 200 }, (_, index) => [`scalar${index}`, index]),
      );
      const opaqueGetter = vi.fn(() => second.scope);
      Object.defineProperty(values, "accessor", { get: opaqueGetter });
      values.owner = canonical.scope;
      if (conflictingCache) values.otherOwner = second.scope;
      const state = createState(atom, canonical.scope, second.scope);
      state.appServerStatusAtoms = [atom];
      state.scopedAppServerScopeScanComplete = false;
      const api = createScannedReconciler(state, { memoizedState: values });

      expect(api.snapshotCurrent()).toBe(false);
      const result = api.reconcile(["max"]);
      if (conflictingCache) {
        expect(result).toMatchObject({
          status: "unverified",
          patchedScopes: 0,
          canonicalOwnerRefusalReason: "hints_ambiguous",
          canonicalOwnerCounts: { hintCount: 2 },
        });
        expect(canonical.scope.get).not.toHaveBeenCalled();
        expect(second.scope.get).not.toHaveBeenCalled();
      } else {
        expect(result).toMatchObject({
          status: "known",
          patchedScopes: 1,
          canonicalOwnerRefusalReason: null,
        });
        expect(canonical.scope.get(atom).has("max")).toBe(true);
      }
      expect(opaqueGetter).not.toHaveBeenCalled();
    },
  );

  it("rejects a retained canonical scope after its stable ref points to a same-node replacement", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const enabled = new Set(["high"]);
    const canonical = createScope(cache, enabled);
    (canonical.scope as Record<string, unknown>).scope = brand;
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const ref = { current: canonical.scope };
    const api = createScannedReconciler(state, { memoizedState: ref });
    expect(api.reconcile(["max"]).status).toBe("known");
    expect(canonical.scope.get(atom).has("max")).toBe(true);

    const replacement = createScope(cache, enabled).scope;
    replacement.node = canonical.scope.node;
    (replacement as Record<string, unknown>).scope = brand;
    ref.current = replacement;

    expect(api.snapshotCurrent()).toBe(false);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(state.nativeReasoningVisibilityPatches?.has(replacement)).toBe(
      false,
    );
    expect(replacement.get).not.toHaveBeenCalled();
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(replacement.get).not.toHaveBeenCalled();
    expect(canonical.scope.get(atom)).toBe(enabled);
  });

  it("recovers from a scope replacement after a fresh capped discovery proves its binding", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const baseline = new Set(["high"]);
    const first = createScope(cache, baseline).scope;
    const replacement = createScope(cache, baseline).scope;
    replacement.node = first.node;
    for (const scope of [first, replacement])
      (scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, first);
    state.appServerStatusAtoms = [atom];
    const ref = {
      current: first,
      unrelated: Object.fromEntries(
        Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
      ),
    };
    const api = createScannedReconciler(state, { memoizedState: ref });
    expect((await api.scan()).includes(first)).toBe(true);
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.reconcile(["max"]).status).toBe("known");
    expect(first.get(atom).has("max")).toBe(true);

    ref.current = replacement;
    expect(api.reconcile(["max"]).status).toBe("unverified");
    expect(first.get(atom)).toBe(baseline);
    expect(api.caches()).toBeNull();
    expect(replacement.get).not.toHaveBeenCalled();

    expect((await api.scan()).includes(replacement)).toBe(true);
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.caches()).toBeNull();
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerCounts: {
        hintScanStatus: "complete",
        hintScanReason: null,
      },
    });
    expect(api.caches()).toEqual(new Set([cache]));
    expect(replacement.get(atom).has("max")).toBe(true);
    expect(first.get(atom)).toBe(baseline);

    const unscanned = createScope(cache, baseline).scope;
    unscanned.node = first.node;
    (unscanned as Record<string, unknown>).scope = atom.scope;
    ref.current = unscanned;
    expect(api.reconcile(["max"]).status).toBe("unverified");
    expect(replacement.get(atom)).toBe(baseline);
    expect(unscanned.get).not.toHaveBeenCalled();
  });

  it("rebinds a published owner found only by the complete canonical scan", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const baseline = new Set(["high"]);
    const first = createScope(cache, baseline).scope;
    const replacement = createScope(cache, baseline).scope;
    replacement.node = first.node;
    for (const scope of [first, replacement])
      (scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, first);
    state.appServerStatusAtoms = [atom];
    const mounted: Record<string, unknown> = {
      current: first,
      ...Object.fromEntries(
        Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
      ),
      replacement: null,
    };
    const api = createScannedReconciler(state, { memoizedState: mounted });
    expect((await api.scan()).includes(first)).toBe(true);
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.reconcile(["max"]).status).toBe("known");
    expect(first.get(atom).has("max")).toBe(true);

    mounted.current = null;
    mounted.replacement = replacement;
    expect(api.reconcile(["max"]).status).toBe("unverified");
    expect(first.get(atom)).toBe(baseline);
    expect(replacement.get).not.toHaveBeenCalled();

    expect((await api.scan()).includes(replacement)).toBe(false);
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.caches()).toBeNull();
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerCounts: {
        hintScanStatus: "complete",
        hintScanReason: null,
      },
    });
    expect(api.caches()).toEqual(new Set([cache]));
    expect(replacement.get(atom).has("max")).toBe(true);
    expect(first.get(atom)).toBe(baseline);
  });

  it("recovers a replacement in a later Fiber after an earlier Fiber exhausts its value budget", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const baseline = new Set(["high"]);
    const first = createScope(cache, baseline).scope;
    const replacement = createScope(cache, baseline).scope;
    replacement.node = first.node;
    for (const scope of [first, replacement])
      (scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, first);
    state.appServerStatusAtoms = [atom];
    const ref = { current: first };
    const earlierFiber = {
      memoizedState: {},
      sibling: { memoizedState: ref },
    };
    const api = createScannedReconciler(state, { child: earlierFiber });
    expect((await api.scan()).includes(first)).toBe(true);
    expect(api.snapshotCurrent()).toBe(true);
    expect(api.reconcile(["max"]).status).toBe("known");

    earlierFiber.memoizedState = Object.fromEntries(
      Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
    );
    ref.current = replacement;
    expect(api.reconcile(["max"]).status).toBe("unverified");
    expect(first.get(atom)).toBe(baseline);
    expect(replacement.get).not.toHaveBeenCalled();

    expect((await api.scan()).includes(replacement)).toBe(true);
    expect(state.scopedAppServerScopeScanComplete).toBe(false);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerCounts: {
        hintScanStatus: "complete",
        hintScanReason: null,
      },
    });
    expect(api.caches()).toEqual(new Set([cache]));
    expect(replacement.get(atom).has("max")).toBe(true);
    expect(first.get(atom)).toBe(baseline);
  });

  it.each([
    "same-node replacement",
    "scope changed during DOM lookup",
    "ambiguous owner",
    "unreadable current hints",
    "unverified reconciliation",
  ])(
    "restores picker power selections after %s invalidates authorization",
    (failure) => {
      const cache = createManagedCache();
      const atom = createAtom();
      const brand = {};
      atom.scope = brand;
      const canonical = createScope(cache, new Set(["high"]));
      (canonical.scope as Record<string, unknown>).scope = brand;
      const state = createState(atom, canonical.scope);
      state.appServerStatusAtoms = [atom];
      state.scopedAppServerScopeScanComplete = false;
      const rows = [{ model: "fixture", reasoningEffort: "high" }];
      const props = {
        selectedLabelCandidate: rows[0],
        powerSelections: rows,
        onSelectPower: vi.fn(),
        triggerConfig: {},
      };
      state.nativeReasoningVisibilityFiberPath = () => [
        { memoizedProps: props },
      ];
      const ref: {
        current: typeof canonical.scope;
        other?: object;
        opaque?: object;
      } = { current: canonical.scope };
      let invalidateDuringLookup = false;
      const replacement = createScope(cache, new Set(["high"])).scope;
      replacement.node = canonical.scope.node;
      (replacement as Record<string, unknown>).scope = brand;
      let tick: (() => void) | undefined;
      const api = createScannedReconciler(
        state,
        { memoizedState: ref },
        {
          getElementById: () => null,
          querySelectorAll: () => {
            if (invalidateDuringLookup) ref.current = replacement;
            return [{ closest: () => ({ isConnected: true }) }];
          },
        },
        {
          setInterval: (callback) => {
            tick = callback;
            return 1;
          },
        },
      );
      const result = api.reconcile(["max"]);
      expect(result.status).toBe("known");
      state.nativeReasoningVisibilityReconciliation = result;
      expect(props.powerSelections).not.toBe(rows);
      expect(
        props.powerSelections.some((row) => row.reasoningEffort === "max"),
      ).toBe(true);

      if (failure === "same-node replacement") ref.current = replacement;
      else if (failure === "scope changed during DOM lookup")
        invalidateDuringLookup = true;
      else if (failure === "ambiguous owner") ref.other = replacement;
      else if (failure === "unreadable current hints")
        ref.opaque = new Proxy(
          {},
          {
            ownKeys() {
              throw new Error("Unreadable current owner edge");
            },
          },
        );
      else
        state.nativeReasoningVisibilityReconciliation = {
          status: "unverified",
        };
      expect(tick).toBeTypeOf("function");
      tick!();

      expect(props.powerSelections).toBe(rows);
      expect(state.nativeReasoningVisibilityPowerPatches?.size).toBe(0);
      // No new props become patchable while the last reconciliation is still known.
      tick!();
      expect(props.powerSelections).toBe(rows);
    },
  );

  it("uses one exact brand owner for two valid distinct status atoms sharing that brand", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const otherStatusAtom = createAtom();
    otherStatusAtom.scope = atom.scope;
    const canonical = createScope(cache, new Set(["high"]));
    (canonical.scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = [atom, otherStatusAtom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { current: canonical.scope },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
      canonicalOwnerRefusalReason: null,
      canonicalOwnerCounts: {
        appServerStatusAtomCount: 2,
        uniqueBrandCount: 1,
        hintCount: 1,
        pendingNodeCount: 0,
      },
      ownerFailureCounts: {
        canonical_owner_unavailable: 0,
        canonical_owner_unverified: 0,
      },
    });
    expect(canonical.scope.get(atom).has("max")).toBe(true);
  });

  it("verifies a mounted cache before its first managed picker query appears", () => {
    const managedQueries = createManagedCache().getAll();
    let queries: typeof managedQueries = [];
    const cache = { getAll: () => queries };
    const atom = createAtom();
    const baseline = new Set(["high"]);
    const { scope } = createScope(cache, baseline);
    Object.assign(scope, { scope: atom.scope });
    const state = createState(atom, scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    state.payload!.models![0].supported_reasoning_levels = ["high", "max"];
    const api = createScannedReconciler(state, { memoizedState: { scope } });

    expect(api.caches()).toEqual(new Set([cache]));
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      refusalReason: "no_managed_picker_query",
      canonicalOwnerRefusalReason: null,
    });
    expect(scope.get).not.toHaveBeenCalled();

    queries = managedQueries;
    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 1,
    });
    expect(scope.get(atom)).toEqual(new Set(["high", "max"]));

    queries = [];
    expect(scope.get(atom)).toBe(baseline);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      restoredScopes: 1,
    });
  });

  it.each([
    { proof: "canonical hints", complete: false },
    { proof: "complete inventory", complete: true },
  ])(
    "keeps an idle verified scope separate and rejects one with an unreadable query in $proof",
    async ({ complete }) => {
      const atom = createAtom();
      const idleAtom = createAtom();
      const active = createScope(createManagedCache(), new Set(["high"]));
      const queryKeyGetter = vi.fn(() => ["models", "list"]);
      const unreadableQuery = Object.defineProperty({}, "queryKey", {
        get: queryKeyGetter,
      });
      let idleQueries: object[] = [
        { queryKey: ["models", "list", "remote", "apikey"] },
      ];
      const idle = createScope(
        { getAll: () => idleQueries },
        new Set(["high"]),
      );
      Object.assign(active.scope, { scope: atom.scope });
      Object.assign(idle.scope, { scope: idleAtom.scope });
      const state = createState(atom, active.scope, idle.scope);
      state.appServerStatusAtoms = [atom, idleAtom];
      state.scopedAppServerScopeScanComplete = false;
      state.payload!.models![0].supported_reasoning_levels = ["high", "max"];
      const api = createScannedReconciler(state, {
        memoizedState: { active: active.scope, idle: idle.scope },
      });

      if (complete) await api.scan();
      expect(api.snapshotCurrent()).toBe(complete);
      expect(api.reconcile(["max"])).toMatchObject({
        status: "known",
        patchedScopes: 1,
        canonicalOwnerRefusalReason: null,
      });
      expect(active.scope.get(atom)).toEqual(new Set(["high", "max"]));
      expect(idle.scope.get).not.toHaveBeenCalled();

      idleQueries = [unreadableQuery];
      expect(api.reconcile(["max"])).toMatchObject({
        status: "unverified",
        patchedScopes: 0,
        restoredScopes: 1,
        refusalReason: complete
          ? "owner_cache_inventory_unverified"
          : "renderer_scope_snapshot_unverified",
        canonicalOwnerRefusalReason: complete ? null : "scope_cache_unverified",
      });
      expect(queryKeyGetter).not.toHaveBeenCalled();
    },
  );

  it.each([
    { proof: "canonical hints", complete: false, change: "disappears" },
    { proof: "complete inventory", complete: true, change: "disappears" },
    { proof: "complete inventory", complete: true, change: "moves" },
  ])(
    "discards a $proof projection if its managed query $change during reconciliation",
    async ({ complete, change }) => {
      const managedQueries = createManagedCache().getAll();
      let activeQueries = managedQueries;
      let idleQueries: typeof managedQueries = [];
      const atom = createAtom();
      const idleAtom = createAtom();
      const baseline = new Set(["high"]);
      const active = createScope({ getAll: () => activeQueries }, baseline);
      const idle = createScope({ getAll: () => idleQueries }, baseline);
      const original = active.scope.get;
      original.mockImplementationOnce(() => {
        activeQueries = [];
        if (change === "moves") idleQueries = managedQueries;
        return baseline;
      });
      Object.assign(active.scope, { scope: atom.scope });
      Object.assign(idle.scope, { scope: idleAtom.scope });
      const state = createState(atom, active.scope, idle.scope);
      state.appServerStatusAtoms = [atom, idleAtom];
      state.scopedAppServerScopeScanComplete = false;
      state.payload!.models![0].supported_reasoning_levels = ["high", "max"];
      const api = createScannedReconciler(state, {
        memoizedState: { active: active.scope, idle: idle.scope },
      });

      if (complete) await api.scan();
      expect(api.snapshotCurrent()).toBe(complete);
      expect(api.reconcile(["max"])).toMatchObject({
        status: "unverified",
        patchedScopes: 0,
        restoredScopes: 1,
        refusalReason: "owner_cache_inventory_unverified",
      });
      expect(active.scope.get).toBe(original);
      expect(active.scope.get(atom)).toBe(baseline);
      expect(idle.scope.get).not.toHaveBeenCalled();
      if (change === "moves") {
        expect(api.reconcile(["max"])).toMatchObject({
          status: "known",
          patchedScopes: 1,
        });
        expect(idle.scope.get(atom)).toEqual(new Set(["high", "max"]));
        expect(active.scope.get(atom)).toBe(baseline);
      }
    },
  );

  it.each(["missing", "accessor", "array_accessor", "unreadable"])(
    "rejects a %s status atom brand without invoking accessors",
    (malformed) => {
      const cache = createManagedCache();
      const atom = createAtom();
      const canonical = createScope(cache, new Set(["high"]));
      (canonical.scope as Record<string, unknown>).scope = atom.scope;
      const getter = vi.fn(() => atom.scope);
      let invalid: object = { resolve() {} };
      if (malformed === "accessor")
        invalid = Object.defineProperty(invalid, "scope", { get: getter });
      if (malformed === "unreadable")
        invalid = new Proxy(invalid, {
          getOwnPropertyDescriptor() {
            throw new Error("Unavailable atom descriptor");
          },
        });
      const atoms = [atom, invalid];
      if (malformed === "array_accessor")
        Object.defineProperty(atoms, "1", { get: getter });
      const state = createState(atom, canonical.scope);
      state.appServerStatusAtoms = atoms;
      state.scopedAppServerScopeScanComplete = false;
      const api = createScannedReconciler(state, {
        memoizedState: { current: canonical.scope },
      });

      expect(api.reconcile(["max"])).toMatchObject({
        status: "unverified",
        patchedScopes: 0,
        canonicalOwnerRefusalReason: "atoms_unverified",
        canonicalOwnerCounts: {
          appServerStatusAtomCount: 2,
          uniqueBrandCount: 1,
          hintCount: 0,
          pendingNodeCount: 0,
        },
        ownerFailureCounts: { canonical_owner_unverified: 1 },
      });
      expect(getter).not.toHaveBeenCalled();
      expect(canonical.scope.get).not.toHaveBeenCalled();
    },
  );

  it("retains the sixteen-status-atom cap with a bounded overflow diagnostic", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const canonical = createScope(cache, new Set(["high"]));
    (canonical.scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = Array.from({ length: 100 }, () => atom);
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { current: canonical.scope },
    });
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      canonicalOwnerRefusalReason: "atoms_unverified",
      canonicalOwnerCounts: {
        appServerStatusAtomCount: 17,
        uniqueBrandCount: 0,
        hintCount: 0,
        pendingNodeCount: 0,
      },
      ownerFailureCounts: { canonical_owner_unverified: 1 },
    });
  });

  it("records bounded pending-node counts without authorizing a partial canonical proof", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const canonical = createScope(cache, new Set(["high"]));
    (canonical.scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    state.pendingReactNodes = new Set(
      Array.from({ length: 30001 }, () => ({})),
    );
    const api = createScannedReconciler(state, {
      memoizedState: { current: canonical.scope },
    });
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      canonicalOwnerRefusalReason: "pending_nodes",
      canonicalOwnerCounts: {
        appServerStatusAtomCount: 1,
        uniqueBrandCount: 1,
        hintCount: 0,
        pendingNodeCount: 30000,
      },
      ownerFailureCounts: { canonical_owner_unverified: 1 },
    });
  });

  it("keeps a capped inventory unverified when the atom owner hint is missing", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const canonical = createScope(cache, new Set(["high"]));
    const state = createState(atom, canonical.scope);
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { current: canonical.scope },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      refusalReason: "renderer_scope_snapshot_unverified",
    });
    expect(canonical.scope.get).not.toHaveBeenCalled();
  });

  it("keeps a capped inventory unverified when the atom hint is not mounted", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const canonical = createScope(cache, new Set(["high"]));
    (canonical.scope as Record<string, unknown>).scope = brand;
    const state = createState(atom, canonical.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, { memoizedState: {} });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      refusalReason: "renderer_scope_snapshot_unverified",
    });
    expect(canonical.scope.get).not.toHaveBeenCalled();
  });

  it("patches all same-cache owners found beyond the per-Fiber discovery cap", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const first = createScope(cache, new Set(["high"]));
    const second = createScope(cache, new Set(["high"]));
    (first.scope as Record<string, unknown>).scope = brand;
    (second.scope as Record<string, unknown>).scope = brand;
    const values: Record<string, unknown> = { first: first.scope };
    for (let index = 0; index < 2048; index += 1)
      values[`unrelated${index}`] = {};
    values.second = second.scope;
    const state = createState(atom, first.scope, second.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, { memoizedState: values });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "known",
      patchedScopes: 2,
      canonicalOwnerRefusalReason: null,
      canonicalOwnerCounts: {
        appServerStatusAtomCount: 1,
        uniqueBrandCount: 1,
        hintCount: 2,
        pendingNodeCount: 0,
      },
      ownerFailureCounts: { canonical_owner_unverified: 0 },
    });
    expect(first.scope.get(atom).has("max")).toBe(true);
    expect(second.scope.get(atom).has("max")).toBe(true);
  });

  it("refuses conflicting owners even when the retained inventory contains only one of them", () => {
    const atom = createAtom();
    const visible = createScope(createManagedCache(), new Set(["high"]));
    const omitted = createScope(createManagedCache(), new Set(["high"]));
    (visible.scope as Record<string, unknown>).scope = atom.scope;
    (omitted.scope as Record<string, unknown>).scope = atom.scope;
    const values: Record<string, unknown> = { visible: visible.scope };
    for (let index = 0; index < 2048; index += 1)
      values[`unrelated${index}`] = {};
    values.omitted = omitted.scope;
    const state = createState(atom, omitted.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, { memoizedState: values });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "hints_ambiguous",
      canonicalOwnerCounts: { hintCount: 2, hintScanStatus: "complete" },
    });
    expect(visible.scope.get).not.toHaveBeenCalled();
    expect(omitted.scope.get).not.toHaveBeenCalled();
  });

  it("does not certify a native owner when an unreadable object hides another scope", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const first = createScope(cache, new Set(["high"]));
    const hidden = createScope(cache, new Set(["high"]));
    (first.scope as Record<string, unknown>).scope = brand;
    (hidden.scope as Record<string, unknown>).scope = brand;
    const readDescriptors = vi.fn(() => {
      throw new Error("unreadable_fixture");
    });
    const unreadable = new Proxy(
      { duplicate: hidden.scope },
      { ownKeys: readDescriptors },
    );
    const state = createState(atom, first.scope, hidden.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { first: first.scope, unreadable },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
    });
    expect(readDescriptors).toHaveBeenCalled();
    expect(first.scope.get).not.toHaveBeenCalled();
    expect(hidden.scope.get).not.toHaveBeenCalled();
  });

  it("does not let a value cap hide unreadable ownership evidence", () => {
    const atom = createAtom();
    const cache = createManagedCache();
    const visible = createScope(cache, new Set(["high"])).scope;
    const hidden = createScope(createManagedCache(), new Set(["high"])).scope;
    for (const scope of [visible, hidden])
      (scope as Record<string, unknown>).scope = atom.scope;
    const unreadable = new Proxy(
      { hidden },
      {
        ownKeys() {
          throw new Error("unreadable_fixture");
        },
      },
    );
    const state = createState(atom, visible);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: {
        visible,
        unreadable,
        unrelated: Object.fromEntries(
          Array.from({ length: 2048 }, (_, index) => [`value${index}`, {}]),
        ),
      },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "hints_incomplete",
      canonicalOwnerCounts: { hintScanReason: "read_failed" },
    });
    expect(visible.get).not.toHaveBeenCalled();
    expect(hidden.get).not.toHaveBeenCalled();
  });

  it("exposes declared Max to the mounted picker when several branded scopes own the managed cache", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const baseline = new Set(["high"]);
    const first = createScope(cache, baseline);
    const second = createScope(cache, new Set(["high", "medium"]));
    (first.scope as Record<string, unknown>).scope = atom.scope;
    (second.scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, first.scope, second.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    state.payload!.models = [
      { model: "fixture", supported_reasoning_levels: ["high", "max"] },
    ];
    const candidate = { model: "fixture", reasoningEffort: "high" };
    const originalSelections = [candidate];
    const props = {
      selectedLabelCandidate: candidate,
      powerSelections: originalSelections,
      triggerConfig: {},
      onSelectPower: vi.fn(),
    };
    const fiber = { memoizedProps: props };
    const ref = { current: { first: first.scope, second: second.scope } };
    state.nativeReasoningVisibilityFiberPath = () => [fiber];
    const api = createScannedReconciler(
      state,
      { memoizedState: ref, child: fiber },
      {
        getElementById: () => null,
        querySelectorAll: () => [{ closest: () => ({ isConnected: true }) }],
      },
    );

    expect(api.reconcile(["high", "max"])).toMatchObject({
      status: "known",
      patchedScopes: 2,
      canonicalOwnerCounts: { uniqueBrandCount: 1, hintCount: 2 },
    });
    expect(first.scope.get(atom)).toEqual(new Set(["high", "max"]));
    expect(second.scope.get(atom)).toEqual(new Set(["high", "medium", "max"]));
    expect(props.powerSelections.map((item) => item.reasoningEffort)).toEqual([
      "high",
      "max",
    ]);
    expect(baseline.has("max")).toBe(false);

    ref.current = { ...ref.current, first: createScope(cache, baseline).scope };
    expect(first.scope.get(atom)).toBe(baseline);
    expect(api.reconcile(["high", "max"])).toMatchObject({ restoredScopes: 1 });
  });

  it("keeps a capped inventory unverified when a branded scope has an unverified cache", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const brand = {};
    atom.scope = brand;
    const first = createScope(cache, new Set(["high"]));
    const second = createScope(cache, new Set(["high"]));
    Object.defineProperty(second.scope.node, "queryClient", { value: null });
    (first.scope as Record<string, unknown>).scope = brand;
    (second.scope as Record<string, unknown>).scope = brand;
    const state = createState(atom, first.scope, second.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { first: first.scope, second: second.scope },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "scope_cache_unverified",
      canonicalOwnerCounts: {
        appServerStatusAtomCount: 1,
        uniqueBrandCount: 1,
        hintCount: 2,
        pendingNodeCount: 0,
      },
      ownerFailureCounts: { canonical_owner_unverified: 1 },
    });
    expect(first.scope.get).not.toHaveBeenCalled();
    expect(second.scope.get).not.toHaveBeenCalled();
  });

  it("does not pick an owner when branded scopes disagree about the cache", () => {
    const atom = createAtom();
    const first = createScope(createManagedCache(), new Set(["high"]));
    const second = createScope(createManagedCache(), new Set(["high"]));
    (first.scope as Record<string, unknown>).scope = atom.scope;
    (second.scope as Record<string, unknown>).scope = atom.scope;
    const state = createState(atom, first.scope, second.scope);
    state.appServerStatusAtoms = [atom];
    state.scopedAppServerScopeScanComplete = false;
    const api = createScannedReconciler(state, {
      memoizedState: { first: first.scope, second: second.scope },
    });

    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      canonicalOwnerRefusalReason: "hints_ambiguous",
    });
    expect(first.scope.get).not.toHaveBeenCalled();
    expect(second.scope.get).not.toHaveBeenCalled();
  });

  it("returns the native baseline from a wrapped scope whose retained nested path changed", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(["high"]);
    const first = createScope(cache, enabled);
    const second = createScope(cache, enabled);
    const ref = { current: first.scope };
    const api = createScannedReconciler(createState(atom, first.scope), {
      memoizedState: { memoizedState: ref },
    });
    await api.scan();
    expect(api.reconcile(["max"]).status).toBe("known");
    expect(first.scope.get(atom).has("max")).toBe(true);
    ref.current = second.scope;
    expect(first.scope.get(atom)).toBe(enabled);
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.caches()).toBeNull();
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      restoredScopes: 1,
    });
  });

  it("refreshes mounted picker observers after refusing a stale owner snapshot", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const enabled = new Set(["high"]);
    const first = createScope(cache, enabled);
    const second = createScope(cache, enabled);
    const ref = { current: first.scope };
    const refreshNative = vi.fn();
    const state = createState(atom, first.scope);
    state.reasoningQueryCaches = new Map([[cache, { refreshNative }]]);
    const api = createScannedReconciler(state, {
      memoizedState: { memoizedState: ref },
    });
    await api.scan();
    expect(api.reconcile(["max"]).status).toBe("known");
    const afterKnown = refreshNative.mock.calls.length;
    ref.current = second.scope;
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      restoredScopes: 1,
    });
    expect(refreshNative.mock.calls.length).toBeGreaterThan(afterKnown);
  });

  it("does not certify readiness when an unknown owner is added after publication", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const first = createScope(cache, new Set(["high"]));
    const unknown = createScope(cache, new Set(["high"]));
    const accessor = vi.fn(() => {
      throw new Error("Unknown owner getter must not run");
    });
    Object.defineProperty(unknown.scope.node, "queryClient", { get: accessor });
    const holder: Record<string, unknown> = { current: first.scope };
    const api = createScannedReconciler(createState(atom, first.scope), {
      memoizedState: { holder },
    });
    await api.scan();
    expect(api.reconcile(["max"]).status).toBe("known");
    holder.added = unknown.scope;
    expect(api.snapshotCurrent()).toBe(false);
    expect(api.caches()).toBeNull();
    expect(api.reconcile(["max"]).status).toBe("unverified");
    await api.scan();
    expect(api.caches()).toBeNull();
    expect(api.reconcile(["max"])).toMatchObject({
      status: "unverified",
      patchedScopes: 0,
      ownerFailureCounts: { node_client_accessor: 1 },
    });
    expect(accessor).not.toHaveBeenCalled();
  });

  it("checks only the wrapped scope path rather than rescanning unrelated provenance per native read", async () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const first = createScope(cache, new Set(["high"]));
    const ownKeys = vi.fn((target: object) => Reflect.ownKeys(target));
    const noise = new Proxy({ retained: {} }, { ownKeys });
    const api = createScannedReconciler(createState(atom, first.scope), {
      memoizedState: { scope: first.scope, noise },
    });
    await api.scan();
    expect(api.reconcile(["max"]).status).toBe("known");
    ownKeys.mockClear();
    for (let index = 0; index < 50; index += 1)
      expect(first.scope.get(atom).has("max")).toBe(true);
    expect(ownKeys).not.toHaveBeenCalled();
  });
});

describe("Codex Desktop complete current native cache ownership", () => {
  it("follows replacement and removal without reading preferences or retaining historical maps", () => {
    const first = {};
    const replacement = {};
    const { scope, client, scopeGetter } = createScope(
      first,
      new Set(allEfforts),
    );
    const state = createState(createAtom(), scope);
    state.reasoningQueryCaches = new Map([[first, {}]]);
    state.modelPickerQueryClients = new Map([[first, client]]);
    const read = createCurrentCacheReader(state);
    expect(read()).toEqual(new Set([first]));
    client.getQueryCache.mockReturnValue(replacement);
    expect(read()).toEqual(new Set([replacement]));
    state.scopedAppServerScopeCandidates = new Set();
    expect(read()).toBeNull();
    expect(scopeGetter).not.toHaveBeenCalled();
    expect(scope.get).not.toHaveBeenCalled();
    expect(scope.set).not.toHaveBeenCalled();
    expect(scope.watch).not.toHaveBeenCalled();
  });

  it("deduplicates initialized current caches across 691 scope aliases", () => {
    const cache = {};
    const { scope } = createScope(cache, new Set(allEfforts));
    const aliases = Array.from({ length: 691 }, () =>
      Object.defineProperties({}, Object.getOwnPropertyDescriptors(scope)),
    );
    expect(
      createCurrentCacheReader(createState(createAtom(), ...aliases))(),
    ).toEqual(new Set([cache]));
    expect(scope.get).not.toHaveBeenCalled();
  });

  it("requires a complete scope scan, including the exact 2048-entry boundary", () => {
    const cache = {};
    const { scope } = createScope(cache, new Set(allEfforts));
    const aliases = Array.from({ length: 2049 }, () =>
      Object.defineProperties({}, Object.getOwnPropertyDescriptors(scope)),
    );
    const state = createState(createAtom(), ...aliases.slice(0, 2048));
    const read = createCurrentCacheReader(state);
    expect(read()).toEqual(new Set([cache]));
    state.scopedAppServerScopeCandidates = new Set(aliases);
    expect(read()).toBeNull();
    expect(scope.get).not.toHaveBeenCalled();
  });

  it("does not certify a partial owner set when another expected owner is uninitialized", () => {
    const cache = {};
    const initialized = createScope(cache, new Set(allEfforts));
    const pending = createScope({}, new Set(allEfforts));
    Object.defineProperty(pending.scope.node, "queryClient", { value: null });
    expect(
      createCurrentCacheReader(
        createState(createAtom(), initialized.scope, pending.scope),
      )(),
    ).toBeNull();
    expect(initialized.scope.get).not.toHaveBeenCalled();
    expect(pending.scope.get).not.toHaveBeenCalled();
    expect(pending.scopeGetter).not.toHaveBeenCalled();
  });

  it("fails closed without traversing arbitrary scope or client accessors", () => {
    const cache = {};
    const getter = vi.fn(() => {
      throw new Error("Ownership accessor must not run");
    });
    const first = createScope(cache, new Set(allEfforts));
    const accessorClient = createScope(cache, new Set(allEfforts));
    Object.defineProperty(accessorClient.scope.node, "queryClient", {
      get: getter,
    });
    const accessorMethod = createScope(cache, new Set(allEfforts));
    Object.defineProperty(accessorMethod.client, "getQueryCache", {
      get: getter,
    });
    for (const uncertain of [
      {},
      accessorClient.scope,
      accessorMethod.scope,
      new Proxy(
        {},
        {
          getOwnPropertyDescriptor() {
            throw new Error("redacted");
          },
        },
      ),
    ]) {
      expect(
        createCurrentCacheReader(
          createState(createAtom(), first.scope, uncertain),
        )(),
      ).toBeNull();
    }
    expect(getter).not.toHaveBeenCalled();
    expect(first.scope.get).not.toHaveBeenCalled();
    expect(accessorClient.scope.get).not.toHaveBeenCalled();
    expect(accessorMethod.scope.get).not.toHaveBeenCalled();
  });

  it("returns unknown for malformed caches or a failing declared cache reader", () => {
    const { scope, client } = createScope({}, new Set(allEfforts));
    const read = createCurrentCacheReader(createState(createAtom(), scope));
    client.getQueryCache.mockImplementation(() => {
      throw new Error("Cache initialization unavailable");
    });
    expect(read()).toBeNull();
    client.getQueryCache.mockReturnValue(null as unknown as object);
    expect(read()).toBeNull();
    client.getQueryCache.mockReturnValue("invalid" as unknown as object);
    expect(read()).toBeNull();
    expect(scope.get).not.toHaveBeenCalled();
  });

  it.each([undefined, [], {}, new Set()])(
    "returns unknown without a usable current scope set (%j)",
    (scopes) => {
      const state: State = { scopedAppServerScopeCandidates: scopes };
      expect(createCurrentCacheReader(state)()).toBeNull();
    },
  );
});

it("does not prove native visibility from a malformed target cache and matching invalid cache result", () => {
  const atom = createAtom();
  const { scope, client } = createScope({}, new Set(allEfforts));
  client.getQueryCache.mockReturnValue(null as unknown as object);
  expect(
    createReader(createState(atom, scope))(
      null as unknown as object,
      allEfforts,
    ),
  ).toEqual({
    status: "unverified",
    missingEfforts: [],
  });
  expect(scope.get).not.toHaveBeenCalled();
});

describe("Codex Desktop native visibility refusal evidence", () => {
  it("reports a known owner without reading extra preferences or changing readiness", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const { scope, scopeGetter } = createScope(cache, new Set(["high"]));
    const result = createReconciler(createState(atom, scope))(["max"]);
    expect(result).toMatchObject({
      status: "known",
      refusalReason: null,
      ownerScopeCount: 1,
      patchedScopes: 1,
    });
    expect(Object.values(result.ownerFailureCounts)).toEqual(Array(15).fill(0));
    expect(scopeGetter).not.toHaveBeenCalled();
    expect(atom.resolve).not.toHaveBeenCalled();
  });

  it("accepts only the installed retained-node forwarding accessor triple", () => {
    const cache = createManagedCache();
    const atom = createAtom();
    const { scope, client } = createScope(cache, new Set(["high"]));
    const n = { parent: {}, queryClient: client, value: {} };
    const retainedNode = {};
    Object.defineProperties(retainedNode, {
      parent: {
        get: () => n.parent,
        configurable: true,
        enumerable: true,
      },
      queryClient: {
        get: () => n.queryClient,
        configurable: true,
        enumerable: true,
      },
      value: {
        get: () => n.value,
        configurable: true,
        enumerable: true,
      },
    });
    Object.defineProperty(scope, "node", {
      value: retainedNode,
      configurable: true,
    });
    const result = createReconciler(createState(atom, scope))(["max"]);
    expect(result).toMatchObject({
      status: "known",
      refusalReason: null,
      ownerScopeCount: 1,
      patchedScopes: 1,
    });
    expect(result.ownerFailureCounts.node_client_accessor).toBe(0);
  });

  it.each([
    "missing parent",
    "setter",
    "wrong forwarding source",
    "non-configurable",
  ] as const)(
    "rejects a malformed retained-node accessor triple: %s",
    (fault) => {
      const cache = createManagedCache();
      const atom = createAtom();
      const { scope, client } = createScope(cache, new Set(["high"]));
      const n = { parent: {}, queryClient: client, value: {} };
      const retainedNode = {};
      const descriptors: PropertyDescriptorMap = {
        parent: {
          get: () => n.parent,
          configurable: true,
          enumerable: true,
        },
        queryClient: {
          get: () => n.queryClient,
          configurable: true,
          enumerable: true,
        },
        value: {
          get: () => n.value,
          configurable: true,
          enumerable: true,
        },
      };
      if (fault === "missing parent") delete descriptors.parent;
      if (fault === "setter") descriptors.queryClient!.set = () => {};
      if (fault === "wrong forwarding source")
        descriptors.queryClient!.get = () => n.value;
      if (fault === "non-configurable") descriptors.value!.configurable = false;
      Object.defineProperties(retainedNode, descriptors);
      Object.defineProperty(scope, "node", {
        value: retainedNode,
        configurable: true,
      });
      const result = createReconciler(createState(atom, scope))(["max"]);
      expect(result).toMatchObject({
        status: "unverified",
        refusalReason: "owner_cache_inventory_unverified",
        ownerScopeCount: 1,
        ownerFailureCounts: { node_client_accessor: 1 },
        patchedScopes: 0,
      });
    },
  );

  it("distinguishes an absent modern slot from an explicitly uninitialized owner and keeps both fail closed", () => {
    for (const [slot, reason] of [
      [{}, "node_client_absent"],
      [{ queryClient: null }, "node_client_uninitialized"],
    ] as const) {
      const cache = createManagedCache();
      const first = createScope(cache, new Set(["high"]));
      const pending = createScope(cache, new Set(["high"]));
      Object.defineProperty(pending.scope, "node", { value: slot });
      const result = createReconciler(
        createState(createAtom(), first.scope, pending.scope),
      )(["max"]);
      expect(result).toMatchObject({
        status: "unverified",
        refusalReason: "owner_cache_inventory_unverified",
        ownerScopeCount: 2,
        ownerFailureCounts: { [reason]: 1 },
        patchedScopes: 0,
      });
      expect(
        Object.values(result.ownerFailureCounts).reduce((a, b) => a + b, 0),
      ).toBe(1);
      expect(first.scope.get).not.toHaveBeenCalled();
      expect(pending.scope.get).not.toHaveBeenCalled();
      expect(pending.scopeGetter).not.toHaveBeenCalled();
    }
  });

  it("reports accessor refusal without invoking it or inspecting later owners", () => {
    const getter = vi.fn(() => {
      throw new Error("secret-token-must-not-escape");
    });
    const first = createScope(createManagedCache(), new Set(["high"]));
    Object.defineProperty(first.scope.node, "queryClient", { get: getter });
    const later = createScope(createManagedCache(), new Set(["high"]));
    const result = createReconciler(
      createState(createAtom(), first.scope, later.scope),
    )(["max"]);
    expect(result).toMatchObject({
      status: "unverified",
      refusalReason: "owner_cache_inventory_unverified",
      ownerScopeCount: 1,
      ownerFailureCounts: { node_client_accessor: 1 },
      patchedScopes: 0,
    });
    expect(getter).not.toHaveBeenCalled();
    expect(later.client.getQueryCache).not.toHaveBeenCalled();
    expect(JSON.stringify(result)).not.toContain("secret-token");
  });

  it("reduces failing cache reads to a fixed reason without leaking exception data", () => {
    const { scope, client } = createScope(
      createManagedCache(),
      new Set(["high"]),
    );
    client.getQueryCache.mockImplementation(() => {
      throw new Error("secret-token-must-not-escape");
    });
    const result = createReconciler(createState(createAtom(), scope))(["max"]);
    expect(result).toMatchObject({
      status: "unverified",
      refusalReason: "owner_cache_inventory_unverified",
      ownerScopeCount: 1,
      ownerFailureCounts: { scope_read_failed: 1 },
      patchedScopes: 0,
    });
    expect(scope.get).not.toHaveBeenCalled();
    expect(JSON.stringify(result)).not.toContain("secret-token");
  });

  it("keeps a capped inventory unverified and exposes only bounded refusal counts", () => {
    const { scope } = createScope(createManagedCache(), new Set(["high"]));
    const aliases = Array.from({ length: 2049 }, () =>
      Object.defineProperties({}, Object.getOwnPropertyDescriptors(scope)),
    );
    const result = createReconciler(createState(createAtom(), ...aliases))([
      "max",
    ]);
    expect(result).toMatchObject({
      status: "unverified",
      refusalReason: "owner_cache_inventory_unverified",
      ownerScopeCount: 2048,
      ownerFailureCounts: { inventory_capped: 1 },
      patchedScopes: 0,
    });
    expect(scope.get).not.toHaveBeenCalled();
  });

  it("distinguishes a stale snapshot and an absent managed picker query", () => {
    const { scope } = createScope({ getAll: () => [] }, new Set(["high"]));
    const stale = createState(createAtom(), scope);
    stale.scopedAppServerScopeScanComplete = false;
    expect(createReconciler(stale)(["max"])).toMatchObject({
      status: "unverified",
      refusalReason: "renderer_scope_snapshot_unverified",
      ownerScopeCount: 0,
      patchedScopes: 0,
    });
    expect(
      createReconciler(createState(createAtom(), scope))(["max"]),
    ).toMatchObject({
      status: "unverified",
      refusalReason: "no_managed_picker_query",
      ownerScopeCount: 1,
      patchedScopes: 0,
    });
    expect(scope.get).not.toHaveBeenCalled();
  });
});

describe("Codex Desktop composer effort options", () => {
  const mounted = (efforts: string[]) => {
    const state = createState(createAtom());
    state.nativeReasoningVisibilityEnabled = false;
    state.nativeReasoningVisibilityRequired = false;
    const rows = efforts.map((reasoningEffort) => ({
      model: "fixture",
      reasoningEffort,
      modelProvider: "codex_model_router_v2",
      isLocked: false,
    }));
    const props = {
      selectedLabelCandidate: {
        model: "fixture",
        modelProvider: "codex_model_router_v2",
      },
      onSelectPower: vi.fn(),
      powerSelections: rows,
      triggerConfig: {},
    };
    const mountedDocument: FixtureDocument = {
      getElementById: () => null,
      querySelectorAll: () => [marker],
    };
    const button = { isConnected: true, ownerDocument: mountedDocument };
    const marker = { closest: () => button };
    const rootState = {
      current: null as object | null,
      containerInfo: {
        isConnected: true,
        contains: (element: object) => element === button,
      },
    };
    const root = {
      tag: 3,
      stateNode: rootState,
      child: null as object | null,
    };
    const owner = {
      return: root,
      memoizedProps: props,
      child: null as object | null,
    };
    const host: { stateNode: typeof button; return: object } = {
      stateNode: button,
      return: owner,
    };
    owner.child = host;
    root.child = owner;
    rootState.current = root;
    Object.defineProperty(button, "__reactFiber$fixture", { value: host });
    const read = new Function(
      "state",
      "document",
      `${pickerCore}
       ${nativeBoolean}
       ${native}
       ${pickerDiagnostics}
       return readCodexComposerEffortOptions;`,
    )(state, mountedDocument) as () => unknown;
    return {
      read,
      props,
      state,
      rootState,
      host,
      owner,
      marker,
      mountedDocument,
    };
  };

  it.each([{ efforts: ["low", "high"] }, { efforts: ["low", "high", "max"] }])(
    "reads the committed options $efforts with the native mutation patch disabled",
    ({ efforts }) => {
      const { read, props } = mounted(efforts);
      const originalSelections = Object.freeze(props.powerSelections);
      Object.freeze(props);
      expect(read()).toEqual({
        model: "fixture",
        efforts,
        catalogDeclaresMax: true,
      });
      expect(props.powerSelections).toBe(originalSelections);
      expect(props.onSelectPower).not.toHaveBeenCalled();
    },
  );

  it("derives the declaration from the current catalog and rejects excluded models", () => {
    const { read, state } = mounted(["low", "high"]);
    state.payload!.models![0]!.supported_reasoning_levels = ["low", "high"];
    expect(read()).toEqual({
      model: "fixture",
      efforts: ["low", "high"],
      catalogDeclaresMax: false,
    });
    state.payload!.models![0]!.enabled = false;
    expect(read()).toBeNull();
  });

  it("reports only unlocked efforts and distinguishes an entirely locked list", () => {
    const { read, props } = mounted(["high", "max"]);
    props.powerSelections[1]!.isLocked = true;
    expect(read()).toEqual({
      model: "fixture",
      efforts: ["high"],
      catalogDeclaresMax: true,
    });
    props.powerSelections[0]!.isLocked = true;
    expect(read()).toEqual({
      model: "fixture",
      efforts: [],
      catalogDeclaresMax: true,
    });
  });

  it("withholds the list when the selected model has unreadable lock data", () => {
    const { read, props } = mounted(["high", "max"]);
    Reflect.deleteProperty(props.powerSelections[1]!, "isLocked");
    expect(read()).toBeNull();
  });

  it("does not include another model's Max or attribute foreign provider rows to the composer", () => {
    const { read, props } = mounted(["low", "high"]);
    props.powerSelections.push({
      model: "other",
      reasoningEffort: "max",
      modelProvider: "codex_model_router_v2",
      isLocked: false,
    });
    expect(read()).toEqual({
      model: "fixture",
      efforts: ["low", "high"],
      catalogDeclaresMax: true,
    });
    props.powerSelections.push({
      model: "fixture",
      reasoningEffort: "max",
      modelProvider: "other_provider",
      isLocked: false,
    });
    expect(read()).toBeNull();
    props.powerSelections.pop();
    props.selectedLabelCandidate.modelProvider = "other_provider";
    expect(read()).toBeNull();
  });

  it("drops the observation as soon as the host Fiber leaves the committed root", () => {
    const { read, rootState } = mounted(["low", "high", "max"]);
    expect(read()).not.toBeNull();
    rootState.current = {};
    expect(read()).toBeNull();
  });

  it("rejects ambiguous composer owners and a capped marker inventory", () => {
    const { read, props, host, owner, marker, mountedDocument } = mounted([
      "low",
      "high",
    ]);
    const nested = { memoizedProps: { ...props }, return: owner, child: host };
    host.return = nested;
    owner.child = nested;
    expect(read()).toBeNull();
    host.return = owner;
    owner.child = host;
    mountedDocument.querySelectorAll = () =>
      Array.from({ length: 33 }, () => marker);
    expect(read()).toBeNull();
  });
});

describe("native graded picker canonical selection authority", () => {
  const mounted = (
    rows: Record<string, unknown>[],
    candidate: Record<string, unknown> = {
      model: "fixture",
      reasoningEffort: "high",
    },
  ) => {
    const cache = createManagedCache();
    const atom = createAtom();
    const { scope } = createScope(cache, new Set(allEfforts));
    const state = createState(atom, scope);
    state.payload!.models = [
      { model: "fixture", supported_reasoning_levels: ["low", "high"] },
      { model: "other", supported_reasoning_levels: ["max"] },
    ];
    state.payload!.modelNames = ["fixture", "other"];
    const props = {
      selectedLabelCandidate: candidate,
      onSelectPower: vi.fn(),
      powerSelections: rows,
      triggerConfig: {},
    };
    state.nativeReasoningVisibilityFiberPath = () => [{ memoizedProps: props }];
    const button = { isConnected: true };
    const reconcile = createReconciler(state, {
      getElementById: () => null,
      querySelectorAll: () => [{ closest: () => button }],
    });
    return { state, props, reconcile };
  };
  it("removes stale same-model levels even when another model supports them and no levels are missing", () => {
    const unrelated = { model: "other", reasoningEffort: "max" };
    const remote = {
      model: "fixture",
      modelProvider: "unrelated_provider",
      reasoningEffort: "max",
    };
    const unscoped = { reasoningEffort: "max" };
    const rows = [
      { model: "fixture", reasoningEffort: "low" },
      { model: "fixture", reasoningEffort: "high" },
      { model: "fixture", reasoningEffort: "max" },
      unrelated,
      remote,
      unscoped,
    ];
    const { props, reconcile } = mounted(rows);
    reconcile(["low", "high", "max"]);
    expect(props.powerSelections).toEqual([
      rows[0],
      rows[1],
      unrelated,
      remote,
      unscoped,
    ]);
    reconcile([]);
    expect(props.powerSelections).toBe(rows);
  });
  it("does not borrow another model's effort as an existing owned selection", () => {
    const other = { model: "other", reasoningEffort: "high" };
    const { props, reconcile } = mounted([
      { model: "fixture", reasoningEffort: "low" },
      other,
    ]);
    reconcile(["low", "high", "max"]);
    expect(
      props.powerSelections
        .filter((row) => row.model === "fixture")
        .map((row) => row.reasoningEffort),
    ).toEqual(["low", "high"]);
    expect(props.powerSelections).toContain(other);
  });
  it("does not mutate a selected candidate explicitly owned by another provider", () => {
    const rows = [
      { model: "fixture", reasoningEffort: "low" },
      { model: "fixture", reasoningEffort: "max" },
    ];
    const { props, reconcile } = mounted(rows, {
      model: "fixture",
      modelProvider: "unrelated_provider",
      reasoningEffort: "max",
    });
    reconcile(["low", "high", "max"]);
    expect(props.powerSelections).toBe(rows);
  });
  it("restores the original native array after more than one canonical narrowing", () => {
    const rows = [
      { model: "fixture", reasoningEffort: "low" },
      { model: "fixture", reasoningEffort: "high" },
      { model: "fixture", reasoningEffort: "max" },
    ];
    const { state, props, reconcile } = mounted(rows);
    reconcile(["low", "high", "max"]);
    expect(props.powerSelections.map((row) => row.reasoningEffort)).toEqual([
      "low",
      "high",
    ]);
    state.payload!.models![0]!.supported_reasoning_levels = ["high"];
    reconcile(["high", "max"]);
    expect(props.powerSelections.map((row) => row.reasoningEffort)).toEqual([
      "high",
    ]);
    reconcile([]);
    expect(props.powerSelections).toBe(rows);
  });
  it("leaves ambiguous canonical model identities untouched", () => {
    const rows = [{ model: "fixture", reasoningEffort: "max" }];
    const { state, props, reconcile } = mounted(rows);
    state.payload!.models!.push({
      model: "fixture",
      supported_reasoning_levels: ["max"],
    });
    reconcile(["low", "high", "max"]);
    expect(props.powerSelections).toBe(rows);
  });
  it("does not invoke accessor provider identities to authorize a mutation", () => {
    const getter = vi.fn(() => "codex_model_router_v2");
    const candidate = Object.defineProperty(
      { model: "fixture", reasoningEffort: "max" },
      "modelProvider",
      { get: getter },
    );
    const rows = [{ model: "fixture", reasoningEffort: "max" }];
    const { props, reconcile } = mounted(rows, candidate);
    reconcile(["low", "high", "max"]);
    expect(props.powerSelections).toBe(rows);
    expect(getter).not.toHaveBeenCalled();
  });
  it.each(["budget", "none", "unknown"])(
    "prunes stale same-model graded options after transition to %s without inventing replacements",
    (controlKind) => {
      const foreign = { model: "other", reasoningEffort: "max" };
      const rows = [
        { model: "fixture", reasoningEffort: "low" },
        { model: "fixture", reasoningEffort: "high" },
        foreign,
      ];
      const { state, props, reconcile } = mounted(rows);
      state.payload!.models![0] = {
        model: "fixture",
        supported_reasoning_levels: [],
        reasoning: { controlKind },
      };
      reconcile(["max"]);
      expect(props.powerSelections).toEqual([foreign]);
      reconcile([]);
      expect(props.powerSelections).toBe(rows);
    },
  );
  it("preserves canonical Boolean aliases while removing a stale graded option", () => {
    const rows = [
      { model: "fixture", reasoningEffort: "none" },
      { model: "fixture", reasoningEffort: "medium" },
      { model: "fixture", reasoningEffort: "high" },
    ];
    const { state, props, reconcile } = mounted(rows, {
      model: "fixture",
      reasoningEffort: "medium",
    });
    state.payload!.models![0] = {
      model: "fixture",
      supported_reasoning_levels: [],
      ccSwitchReasoningControl: {
        kind: "boolean",
        disableAllowed: true,
        fingerprint: "boolean-fixture",
      },
    };
    reconcile(["max"]);
    expect(props.powerSelections).toEqual([rows[0], rows[1]]);
    expect(
      props.powerSelections
        .filter((row) => row.model === "fixture")
        .map((row) => row.reasoningEffort),
    ).toEqual(["none", "medium"]);
  });
  it("does not fabricate Boolean aliases from another model's graded medium visibility", () => {
    const rows: Record<string, unknown>[] = [];
    const { state, props, reconcile } = mounted(rows, {
      model: "fixture",
      reasoningEffort: "medium",
    });
    state.payload!.models![0] = {
      model: "fixture",
      supported_reasoning_levels: [],
      ccSwitchReasoningControl: {
        kind: "boolean",
        disableAllowed: true,
        fingerprint: "boolean-fixture",
      },
    };
    state.payload!.models![1]!.supported_reasoning_levels = ["medium", "max"];
    reconcile(["medium", "max"]);
    expect(props.powerSelections).toBe(rows);
    expect(props.powerSelections).toEqual([]);
  });
});
