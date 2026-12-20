// Keep the script and namespace bounds together. Current Desktop builds expose
// the Rspack ESM runtime from an already-loaded numeric entry, and newer builds
// can place that entry well after the first few bootstrap scripts.
const CODEX_WEBPACK_DISCOVERY_LIMIT = 64;
// Only its initialized cache is an inspection boundary: requiring an arbitrary
// module would execute application code during discovery.
const codexWebpackOwnData = (value, key) => {
  if (!value || !["object", "function"].includes(typeof value))
    return undefined;
  try {
    const field = Object.getOwnPropertyDescriptor(value, key);
    return field && "value" in field ? field.value : undefined;
  } catch {
    return undefined;
  }
};
const codexWebpackObject = (value) =>
  Boolean(value && (typeof value === "object" || typeof value === "function"));
const codexWebpackObserverPrototype = (value) => {
  const direct = codexQueryObserverPrototype(value);
  if (direct) return direct;
  if (!value || typeof value !== "object") return null;
  let current = value;
  for (let depth = 0; current && depth < 5; depth += 1) {
    const constructor = codexWebpackOwnData(current, "constructor");
    const prototype = codexQueryObserverPrototype(constructor);
    if (prototype === current) return prototype;
    try {
      current = Object.getPrototypeOf(current);
    } catch {
      return null;
    }
  }
  return null;
};
const codexWebpackExportRecord = (value) => {
  if (!value || typeof value !== "object" || value === globalThis) return false;
  try {
    const prototype = Object.getPrototypeOf(value);
    if (prototype !== null && prototype !== Object.prototype) return false;
    if (value === Object.prototype) return false;
    const constructor = codexWebpackOwnData(value, "constructor");
    return codexWebpackOwnData(constructor, "prototype") !== value;
  } catch {
    return false;
  }
};
const codexWebpackInitializedExports = (module, id) => {
  if (codexWebpackOwnData(module, "id") !== id) return undefined;
  const error = Object.getOwnPropertyDescriptor(module, "error");
  if (error && (!("value" in error) || error.value !== undefined))
    return undefined;
  return codexWebpackOwnData(module, "exports");
};
// Rspack can rename locals between builds. Keep the factory export and chain
// context bound to the same known variant, not independent alternatives.
const CODEX_WEBPACK_NATIVE_VISIBILITY_SIGNATURES = [
  ["K", "B"],
  ["z", "V"],
];
const codexWebpackNativeVisibilityProvider = (runtime, cache, scope) => {
  const factories = codexWebpackOwnData(runtime, "m");
  const visibilityFactory = codexWebpackOwnData(factories, "Q3tq");
  const providerFactory = codexWebpackOwnData(factories, "Q840");
  const providerModule = codexWebpackOwnData(cache, "Q840");
  try {
    const visibilitySource =
      typeof visibilityFactory === "function"
        ? Function.prototype.toString.call(visibilityFactory)
        : "";
    const scopeModule = codexWebpackOwnData(cache, "OWtl");
    if (
      !visibilitySource.includes('"Q840"') &&
      !providerModule &&
      !providerFactory &&
      !scopeModule
    )
      return undefined;
    if (
      !visibilitySource.startsWith('function(e,t,n){var r=n("Q840"),') ||
      !visibilitySource.includes('c=n("OWtl")') ||
      !visibilitySource.includes("_=(0,r.un)(c.u,") ||
      !visibilitySource.includes("pN:_") ||
      typeof providerFactory !== "function"
    )
      return null;

    const scopeExports = codexWebpackInitializedExports(scopeModule, "OWtl");
    if (!codexWebpackExportRecord(scopeExports)) return null;
    const token = Object.getOwnPropertyDescriptor(scopeExports, "u");
    const parent = Object.getOwnPropertyDescriptor(scope, "parent");
    if (
      token?.value !== scope ||
      token.configurable !== false ||
      token.enumerable !== true ||
      token.writable !== false ||
      codexWebpackOwnData(scope, "__scopeBrand") !== "AppScope" ||
      typeof codexWebpackOwnData(scope, "id") !== "symbol" ||
      !parent ||
      !("value" in parent) ||
      parent.value !== undefined
    )
      return null;

    const exports = codexWebpackInitializedExports(providerModule, "Q840");
    if (!codexWebpackExportRecord(exports)) return null;
    const providerSource = Function.prototype.toString.call(providerFactory);
    const signature = CODEX_WEBPACK_NATIVE_VISIBILITY_SIGNATURES.find(
      ([firstExport]) =>
        providerSource.startsWith(
          `function(e,t,n){n.d(t,{FU:()=>${firstExport},Ui:()=>en,`,
        ),
    );
    if (!signature) return null;
    const [, chain] = signature;
    const declaration = `function en({children:e,pendingRetainedScopes:t,scope:n,value:i}){let r=(0,G.useContext)(${chain}),o=(0,G.useContext)(H),a=null==n.parent?void 0:r.get(n.parent.id)`;
    if (!providerSource.includes(declaration)) return null;
    // Rspack d installs the emitted lexical getter as an immutable descriptor.
    // Only this initialized export, verified against its own module factory,
    // may be read. Discovery never requires a module or calls the provider.
    const field = Object.getOwnPropertyDescriptor(exports, "Ui");
    if (
      field?.enumerable !== true ||
      field.configurable !== false ||
      field.set !== undefined ||
      typeof field.get !== "function" ||
      Function.prototype.toString.call(field.get) !== "()=>en"
    )
      return null;
    const provider = Reflect.apply(field.get, undefined, []);
    if (typeof provider !== "function") return null;
    const initializedSource = Function.prototype.toString.call(provider);
    return initializedSource.startsWith(declaration) &&
      initializedSource.includes(
        "let A=$(n),T=(0,X.jsx)(A,{value:c.current.chain,children:e})",
      ) &&
      initializedSource.endsWith(
        `return(0,X.jsx)(${chain}.Provider,{value:c.current.chain,children:T})}`,
      ) &&
      providerSource.includes(initializedSource)
      ? provider
      : null;
  } catch {
    return null;
  }
};
const codexInitializedWebpackPickerCandidates = (namespaces) => {
  const result = {
    nativeReasoningVisibilityRequired: false,
    nativeReasoningVisibilityAtoms: [],
    nativeReasoningVisibilityProviders: new Map(),
    queryClients: [],
    queryObserverPrototypes: [],
    scopes: [],
    registries: [],
    appServerStatusAtoms: [],
    runtimeCount: 0,
    moduleCount: 0,
    candidateCount: 0,
    truncated: false,
  };
  // Bounds are shared across every entry/cache in one scan, including invalid
  // entries. The generic walk accepts only data fields on bounded records.
  const limits = {
    namespaces: CODEX_WEBPACK_DISCOVERY_LIMIT,
    // The generic candidate queue remains capped at 32,768 values. Keep the
    // initialized-module pass at that same bound so a capability exported by
    // a later numeric module cannot be hidden solely by the former 16,384
    // module cutoff. Registry inspection is data-only and shares the existing
    // field and depth bounds below.
    modules: 32768,
    candidates: 32768,
    properties: 128,
    fields: 65536,
    depth: 2,
  };
  const inputs = Array.isArray(namespaces) ? namespaces : [namespaces];
  const inputCount = codexWebpackOwnData(inputs, "length") || 0;
  if (inputCount > limits.namespaces) result.truncated = true;
  const seenCaches = new Set();
  const queued = new Set();
  const candidates = [];
  const clients = new Set();
  const prototypes = new Set();
  const scopes = new Set();
  const registries = new Set();
  const appServerStatusAtoms = new Set();
  const appServerStatusBindings = [];
  const inspectedRegistryObjects = new Set();
  const visibilityBindings = new Map();
  let inspectedModules = 0;
  let inspectedFields = 0;
  let inspectedRegistryFields = 0;
  const enqueue = (value, depth) => {
    if (!codexWebpackObject(value) || value === globalThis || queued.has(value))
      return;
    if (queued.size >= limits.candidates) {
      result.truncated = true;
      return;
    }
    queued.add(value);
    candidates.push({ value, depth });
  };
  const inspectRegistryExport = (value) => {
    if (typeof codexScopedRegistryClass !== "function") return;
    try {
      if (codexScopedRegistryClass(value)) {
        registries.add(value);
        return;
      }
      if (!codexWebpackExportRecord(value)) return;
      const keys = Object.getOwnPropertyNames(value);
      for (
        let index = 0;
        index < Math.min(keys.length, limits.properties);
        index += 1
      ) {
        const field = Object.getOwnPropertyDescriptor(value, keys[index]);
        if (field && "value" in field && codexScopedRegistryClass(field.value))
          registries.add(field.value);
      }
    } catch {}
  };
  const inspectRegistryGraph = (value, depth) => {
    if (
      !codexWebpackObject(value) ||
      value === globalThis ||
      inspectedRegistryObjects.has(value)
    )
      return;
    inspectedRegistryObjects.add(value);
    inspectRegistryExport(value);
    if (depth >= limits.depth || !codexWebpackExportRecord(value)) return;
    let keys;
    try {
      keys = Object.getOwnPropertyNames(value);
    } catch {
      return;
    }
    if (keys.length > limits.properties) result.truncated = true;
    for (
      let field = 0;
      field < Math.min(keys.length, limits.properties);
      field += 1
    ) {
      if (inspectedRegistryFields >= limits.fields) {
        result.truncated = true;
        return;
      }
      inspectedRegistryFields += 1;
      inspectRegistryGraph(codexWebpackOwnData(value, keys[field]), depth + 1);
    }
  };
  const inspectAppServerStatusAtom = (runtime, moduleKey, exports) => {
    if (!codexWebpackExportRecord(exports)) return;
    const factory = codexWebpackOwnData(
      codexWebpackOwnData(runtime, "m"),
      moduleKey,
    );
    if (typeof factory !== "function") return;
    let factorySource;
    try {
      factorySource = Function.prototype.toString.call(factory);
    } catch {
      return;
    }
    const values = Object.getOwnPropertyNames(exports)
      .slice(0, limits.properties)
      .map((key) => codexWebpackOwnData(exports, key));
    const manager = values.find(
      (value) =>
        typeof value === "function" &&
        Function.prototype.toString
          .call(value)
          .includes("AppServerManager RPC is unavailable for hostId:"),
    );
    if (!manager) return;
    const managerSource = Function.prototype.toString.call(manager);
    const statusReference = managerSource.match(
      /\.get\(([$\w]+)\.([$\w]+),[$\w]+\)/,
    );
    if (!statusReference || !managerSource.includes(".rpc")) return;
    const alias = statusReference[1].replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const dependency = factorySource.match(
      new RegExp(`(?:^|[^$\\w])${alias}=[$\\w]+\\(["']([^"']+)["']\\)`),
    );
    if (!dependency) return;
    const dependencyModule = codexWebpackOwnData(
      codexWebpackOwnData(runtime, "c"),
      dependency[1],
    );
    if (codexWebpackOwnData(dependencyModule, "error") !== undefined) return;
    const atom = codexWebpackOwnData(
      codexWebpackOwnData(dependencyModule, "exports"),
      statusReference[2],
    );
    if (
      codexWebpackOwnData(atom, "kind") !== "signal-family" ||
      typeof codexWebpackOwnData(atom, "read") !== "function" ||
      typeof codexWebpackOwnData(atom, "resolve") !== "function"
    )
      return;
    const atomScope = codexWebpackOwnData(atom, "scope");
    const managerToken = values.find(
      (value) =>
        codexWebpackOwnData(value, "scope") === atomScope &&
        codexWebpackOwnData(value, "cache") === "signal" &&
        typeof codexWebpackOwnData(value, "resolve") === "function",
    );
    if (!atomScope || !managerToken) return;
    appServerStatusAtoms.add(atom);
    appServerStatusBindings.push({ atom, managerToken });
  };
  for (
    let index = 0;
    index < Math.min(inputCount, limits.namespaces);
    index += 1
  ) {
    const namespace = codexWebpackOwnData(inputs, String(index));
    const runtime = codexWebpackOwnData(namespace, "__webpack_require__");
    if (typeof runtime !== "function") continue;
    const cache = codexWebpackOwnData(runtime, "c");
    if (!codexWebpackExportRecord(cache) || seenCaches.has(cache)) continue;
    seenCaches.add(cache);
    let keys;
    try {
      keys = Object.getOwnPropertyNames(cache);
    } catch {
      continue;
    }
    result.runtimeCount += 1;
    for (const key of keys) {
      if (inspectedModules >= limits.modules) {
        result.truncated = true;
        break;
      }
      inspectedModules += 1;
      const module = codexWebpackOwnData(cache, key);
      if (!codexWebpackObject(module)) continue;
      let fields;
      try {
        const failure = Object.getOwnPropertyDescriptor(module, "error");
        if (failure && (!("value" in failure) || failure.value !== undefined))
          continue;
        fields = Object.getOwnPropertyDescriptor(module, "exports");
      } catch {
        continue;
      }
      if (!fields || !("value" in fields)) continue;
      result.moduleCount += 1;
      // Registry classes are continuation capabilities, not picker objects.
      // Inspect every initialized module export before the bounded object graph
      // walk so a large Rspack cache cannot hide the local registry behind the
      // candidate cap.
      // Registry classes can be nested in an initialized module export after
      // the generic picker queue has reached its candidate cap. Keep this
      // separate, bounded data-only walk so queue admission cannot hide them.
      inspectRegistryGraph(fields.value, 0);
      inspectAppServerStatusAtom(runtime, key, fields.value);
      // This is a read-only token for the separately guarded scope.get boundary,
      // not permission to execute an arbitrary export or resolve the atom here.
      // The current Q3tq factory uses Rspack's data-export argument for pN.
      if (key === "Q3tq") {
        const atom = codexWebpackOwnData(fields.value, "pN");
        const scope = codexWebpackOwnData(atom, "scope");
        if (
          codexWebpackObject(atom) &&
          atom !== globalThis &&
          codexWebpackObject(scope) &&
          scope !== globalThis &&
          typeof codexWebpackOwnData(atom, "resolve") === "function"
        ) {
          const provider = codexWebpackNativeVisibilityProvider(
            runtime,
            cache,
            scope,
          );
          const ambiguous =
            visibilityBindings.has(atom) &&
            visibilityBindings.get(atom) !== provider;
          visibilityBindings.set(atom, ambiguous ? null : provider);
        }
      }
      enqueue(fields.value, 0);
    }
  }
  for (let index = 0; index < candidates.length; index += 1) {
    const { value, depth } = candidates[index];
    result.candidateCount += 1;
    if (visibilityBindings.has(value)) continue;
    const isClient = ["getQueryCache", "getQueryData", "setQueryData"].every(
      (name) => codexDeclaredMethod(value, name),
    );
    if (isClient) clients.add(value);
    const prototype = codexWebpackObserverPrototype(value);
    if (prototype) prototypes.add(prototype);
    const isScope = codexDeclaredDependencyScope(value);
    if (isScope) scopes.add(value);
    // Current Rspack builds can retain the read-only app-server registry in
    // an initialized numeric module cache without exposing it through the
    // React scope. It is safe to retain the class only when the shared
    // validator proves the exact local lookup contract; request-client
    // ownership is still checked later by client_discovery.js.
    inspectRegistryExport(value);
    // Initialized polyfills can export globalThis/window; app instances can
    // retain arbitrary state too. Only plain export records authorize another
    // data-field edge. A recognized picker object is a leaf, not a new root.
    if (
      isClient ||
      prototype ||
      isScope ||
      depth >= limits.depth ||
      !codexWebpackExportRecord(value)
    )
      continue;
    let keys;
    try {
      keys = Object.getOwnPropertyNames(value);
    } catch {
      continue;
    }
    if (keys.length > limits.properties) result.truncated = true;
    for (
      let field = 0;
      field < Math.min(keys.length, limits.properties);
      field += 1
    ) {
      if (inspectedFields >= limits.fields) {
        result.truncated = true;
        break;
      }
      inspectedFields += 1;
      enqueue(codexWebpackOwnData(value, keys[field]), depth + 1);
    }
  }
  result.nativeReasoningVisibilityAtoms = Array.from(visibilityBindings.keys());
  for (const [atom, provider] of visibilityBindings) {
    if (provider !== undefined)
      result.nativeReasoningVisibilityProviders.set(atom, provider);
  }
  // Numeric runtime entries are only architecture evidence. Require the
  // downstream visibility proof when the initialized native atom itself has
  // been validated. The caller keeps an unresolved import fail-closed while a
  // later complete scan can clear this requirement when no atom exists.
  result.nativeReasoningVisibilityRequired =
    result.nativeReasoningVisibilityAtoms.length > 0;
  result.queryClients = Array.from(clients);
  result.queryObserverPrototypes = Array.from(prototypes);
  result.scopes = Array.from(scopes);
  result.registries = Array.from(registries);
  result.appServerStatusAtoms = Array.from(appServerStatusAtoms);
  result.appServerStatusBindings = appServerStatusBindings;
  return result;
};
// The caller snapshots the document's module-script src/type fields. Links,
// performance entries and discovered dependency paths do not establish that an
// entry was already evaluated, so none are accepted as import authorization.
const codexLoadedWebpackEntryUrls = (scripts, baseUrl) => {
  if (!Array.isArray(scripts) || typeof baseUrl !== "string") return [];
  let base;
  try {
    base = new URL(baseUrl);
    if (
      (!base.host && base.protocol !== "file:") ||
      base.username ||
      base.password
    )
      return [];
  } catch {
    return [];
  }
  const urls = new Set();
  const count = Math.min(
    codexWebpackOwnData(scripts, "length") || 0,
    CODEX_WEBPACK_DISCOVERY_LIMIT,
  );
  for (
    let index = 0;
    index < count && urls.size < CODEX_WEBPACK_DISCOVERY_LIMIT;
    index += 1
  ) {
    const script = codexWebpackOwnData(scripts, String(index));
    const src = codexWebpackOwnData(script, "src");
    if (
      typeof src !== "string" ||
      codexWebpackOwnData(script, "type") !== "module"
    )
      continue;
    try {
      const url = new URL(src, base);
      if (
        url.protocol !== base.protocol ||
        url.host !== base.host ||
        url.origin !== base.origin ||
        url.username ||
        url.password ||
        url.search ||
        url.hash ||
        !/^\/assets\/\d+\.[a-zA-Z0-9_-]{6,64}\.js$/.test(url.pathname)
      )
        continue;
      urls.add(url.href);
    } catch {}
  }
  return Array.from(urls);
};
