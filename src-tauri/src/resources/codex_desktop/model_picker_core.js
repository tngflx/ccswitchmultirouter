// Native Codex transport vocabulary shared by picker compatibility and fresh
// session handoff. Ultra is a product overlay, never a provider-native token.
const CODEX_NATIVE_REASONING_EFFORTS = new Set([
  "none",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
]);
const currentPayload = () => state.payload || {};
const normalizedIdentity = (value) =>
  typeof value === "string" && value.trim() ? value.trim().toLowerCase() : null;
const reasoningEffortDescriptorFields = [
  "defaultReasoningEffort",
  "defaultReasoningLevel",
  "default_reasoning_level",
  "default_reasoning_effort",
  "supportedReasoningEfforts",
  "supportedReasoningLevels",
  "supported_reasoning_levels",
  "supported_reasoning_efforts",
  "reasoning",
  "ccSwitchReasoningControl",
];
const reasoningDescriptorFields = [
  ...reasoningEffortDescriptorFields,
  "reasoningSummaryFormat",
  "reasoning_summary_format",
  "defaultReasoningSummary",
  "default_reasoning_summary",
];
const nestedReasoningDescriptorFields = [
  "defaultEffort",
  "default_effort",
  "defaultReasoningEffort",
  "supportedEfforts",
  "supported_efforts",
];
const catalogRowForName = (name) => {
  const normalizedName = normalizedIdentity(name);
  if (!normalizedName) return null;
  const rows = currentPayload().models || [];
  const direct = rows.filter(
    (model) => normalizedIdentity(model?.model) === normalizedName,
  );
  // Conflicting canonical public identities are ambiguous, not first-row-wins.
  // In particular, an excluded duplicate must never be revived by row order.
  if (direct.length) return direct.length === 1 ? direct[0] : null;
  const matches = rows.filter((model) =>
    modelVisibleIdentityValues(model).includes(normalizedName),
  );
  return matches.length === 1 ? matches[0] : null;
};
const catalogNameIsEnabled = (name) => {
  const row = catalogRowForName(name);
  return row !== null && row?.enabled !== false;
};
const modelNames = () => {
  const payload = currentPayload();
  const seen = new Set();
  const ordered = (payload.modelNames || [])
    .filter((name) => typeof name === "string" && name.trim())
    .map((name) => name.trim())
    .filter((name) => {
      const identity = normalizedIdentity(name);
      if (seen.has(identity)) return false;
      seen.add(identity);
      return catalogNameIsEnabled(name);
    });
  if (ordered.length) return ordered;
  if (Array.isArray(payload.modelNames)) return [];
  return typeof payload.defaultModel === "string" &&
    payload.defaultModel.trim() &&
    catalogNameIsEnabled(payload.defaultModel)
    ? [payload.defaultModel.trim()]
    : [];
};
const retiredManagedNames = () => {
  const payload = currentPayload();
  const provider =
    typeof payload.modelProvider === "string"
      ? payload.modelProvider.trim()
      : "";
  if (!provider || provider === "openai" || payload.catalogAvailable !== true)
    return new Set();
  state.modelPickerManagedNames = state.modelPickerManagedNames || new Map();
  let known = state.modelPickerManagedNames.get(provider);
  if (!known) {
    known = new Set();
    state.modelPickerManagedNames.set(provider, known);
  }
  const active = new Set(modelNames().map(normalizedIdentity));
  for (const name of active) known.add(name);
  // This is provenance of names patched in this renderer, not a saved
  // catalog or capability fallback. It only removes our own retired rows.
  return new Set([...known].filter((name) => !active.has(name)));
};
const isRetiredManagedModel = (model, retired = retiredManagedNames()) =>
  modelVisibleIdentityValues(model).some((identity) => retired.has(identity));
// These are native renderer transport tokens, not provider effort levels. The
// capability resolver remains the sole owner of Boolean/graded semantics.
const booleanReasoningControlForDescriptor = (descriptor) => {
  const payload = currentPayload();
  if (
    payload.catalogAvailable !== true ||
    payload.catalogReleased === true ||
    state.catalogReleased === true ||
    typeof payload.modelProvider !== "string" ||
    !payload.modelProvider.trim() ||
    payload.modelProvider.trim() === "openai"
  )
    return null;
  const control = descriptor?.ccSwitchReasoningControl;
  if (
    !control ||
    control.kind !== "boolean" ||
    typeof control.disableAllowed !== "boolean" ||
    typeof control.fingerprint !== "string" ||
    !control.fingerprint.trim()
  )
    return null;
  return {
    kind: "boolean",
    disableAllowed: control.disableAllowed,
    fingerprint: control.fingerprint,
  };
};
const normalizeReasoningDescriptor = (descriptor) => {
  if (!descriptor || typeof descriptor !== "object") return descriptor;
  const defaultCandidates = [
    descriptor.default_reasoning_level,
    descriptor.default_reasoning_effort,
    descriptor.defaultReasoningEffort,
    descriptor.defaultReasoningLevel,
  ];
  const nested = descriptor.reasoning;
  if (nested && typeof nested === "object") {
    defaultCandidates.push(
      nested.defaultEffort,
      nested.default_effort,
      nested.defaultReasoningEffort,
    );
  }
  const isNonemptyString = (value) => typeof value === "string" && value.trim();
  const defaultEffort = defaultCandidates.find(isNonemptyString);
  // The catalog's ModelInfo fields also supply the native picker aliases.
  // A canonical empty array supersedes any older compatibility fields.
  const sources = [
    descriptor.supported_reasoning_levels,
    descriptor.supported_reasoning_efforts,
    descriptor.supportedReasoningEfforts,
    descriptor.supportedReasoningLevels,
    nested?.supportedEfforts,
    nested?.supported_efforts,
  ];
  const source = sources.find(Array.isArray);
  const seen = new Set();
  const normalized = (source || [])
    .map((level) => {
      const effort =
        typeof level === "string"
          ? level
          : [
              level?.effort,
              level?.reasoningEffort,
              level?.reasoning_effort,
            ].find(isNonemptyString);
      if (!isNonemptyString(effort)) return null;
      const value = effort.trim();
      // Provider/native vocabulary is closed; Ultra is the explicit product
      // overlay. Unknown strings must not survive projection only to disappear
      // later from the native visibility gate and diagnostics.
      if (!CODEX_NATIVE_REASONING_EFFORTS.has(value) && value !== "ultra")
        return null;
      if (seen.has(value)) return null;
      seen.add(value);
      const description =
        typeof level?.description === "string" && level.description.trim()
          ? level.description.trim()
          : value;
      return { effort: value, description };
    })
    .filter(Boolean);
  const booleanControl =
    normalized.length === 0
      ? booleanReasoningControlForDescriptor(descriptor)
      : null;
  // Never retain a Boolean bridge marker on graded or unconfirmed metadata.
  delete descriptor.ccSwitchReasoningControl;
  if (!normalized.length) {
    for (const key of reasoningEffortDescriptorFields) {
      if (key !== "reasoning") delete descriptor[key];
    }
    if (descriptor.reasoning && typeof descriptor.reasoning === "object") {
      for (const key of nestedReasoningDescriptorFields)
        delete descriptor.reasoning[key];
      if (Object.keys(descriptor.reasoning).length === 0)
        delete descriptor.reasoning;
    }
    // Codex's native model select reads `supportedReasoningEfforts` without a
    // guard on every visible row. A managed model that declares no efforts must
    // still carry the canonical empty array, otherwise the select throws and the
    // whole picker renders as an error instead of listing the model.
    descriptor.supportedReasoningEfforts = [];
    if (booleanControl) {
      // Codex normalizes even an explicit `none` to `medium` for an empty
      // effort array. Supply only its binary transport vocabulary here, then
      // render it as Thinking off/on with the owned native UI bridge. These
      // aliases never change the persisted capability, ModelInfo effort list,
      // provider default, or wire adapter. In particular no intensity ladder
      // or fabricated provider default is introduced.
      const choices = [
        ...(booleanControl.disableAllowed
          ? [{ reasoningEffort: "none", description: "Thinking off" }]
          : []),
        { reasoningEffort: "medium", description: "Thinking on" },
      ];
      descriptor.ccSwitchReasoningControl = booleanControl;
      descriptor.supportedReasoningEfforts = choices;
      descriptor.supportedReasoningLevels = choices.map(
        ({ reasoningEffort, description }) => ({
          effort: reasoningEffort,
          description,
        }),
      );
    }
    return descriptor;
  }
  const requestedDefault =
    typeof defaultEffort === "string" ? defaultEffort.trim() : "";
  descriptor.defaultReasoningEffort = normalized.some(
    ({ effort }) => effort === requestedDefault,
  )
    ? requestedDefault
    : normalized[0].effort;
  delete descriptor.defaultReasoningLevel;
  delete descriptor.default_reasoning_level;
  delete descriptor.default_reasoning_effort;
  descriptor.supportedReasoningEfforts = normalized.map(
    ({ effort, description }) => ({
      reasoningEffort: effort,
      description,
    }),
  );
  descriptor.supportedReasoningLevels = normalized.map(
    ({ effort, description }) => ({ effort, description }),
  );
  delete descriptor.supported_reasoning_levels;
  delete descriptor.supported_reasoning_efforts;
  if (descriptor.reasoning && typeof descriptor.reasoning === "object") {
    for (const key of nestedReasoningDescriptorFields)
      delete descriptor.reasoning[key];
    if (Object.keys(descriptor.reasoning).length === 0)
      delete descriptor.reasoning;
  }
  return descriptor;
};
const modelIdentityValues = (item, includeUpstream = true) => {
  if (!item || typeof item !== "object") return [];
  const values = [];
  const add = (candidate) => {
    const normalized = normalizedIdentity(candidate);
    if (normalized && !values.includes(normalized)) values.push(normalized);
  };
  for (const key of [
    "model",
    "id",
    "upstreamModel",
    "upstream_model",
    "canonicalSlug",
    "canonical_slug",
    "slug",
  ]) {
    if (
      !includeUpstream &&
      (key === "upstreamModel" || key === "upstream_model")
    )
      continue;
    add(item[key]);
  }
  if (Array.isArray(item.aliases)) {
    for (const alias of item.aliases) add(alias);
  } else if (item.aliases && typeof item.aliases === "object") {
    for (const [alias, target] of Object.entries(item.aliases)) {
      add(alias);
      add(target);
    }
  }
  if (values.length === 0) add(item.name);
  return values;
};
const modelVisibleIdentityValues = (item) => modelIdentityValues(item, false);
const visibleIdentitiesIntersect = (left, right) => {
  const rightSet = new Set(modelVisibleIdentityValues(right));
  return modelVisibleIdentityValues(left).some((identity) =>
    rightSet.has(identity),
  );
};
const catalogRowForModel = (model) => {
  if (!model || typeof model !== "object") return null;
  const publicName = normalizedIdentity(model.model);
  if (publicName) {
    const direct = (currentPayload().models || []).filter(
      (row) => normalizedIdentity(row?.model) === publicName,
    );
    if (direct.length) return direct.length === 1 ? direct[0] : null;
    // A shared upstream slug is not a routed public identity. Only explicit
    // aliases may match a selected row that already supplies its model name.
    const aliases = (currentPayload().models || []).filter((row) => {
      const declared = row?.aliases;
      const values = Array.isArray(declared)
        ? declared
        : declared && typeof declared === "object"
          ? Object.keys(declared)
          : [];
      return values.some((alias) => normalizedIdentity(alias) === publicName);
    });
    return aliases.length === 1 ? aliases[0] : null;
  }
  const matches = (currentPayload().models || []).filter((row) =>
    visibleIdentitiesIntersect(model, row),
  );
  return matches.length === 1 ? matches[0] : null;
};
const clearStaleReasoningFields = (model, descriptor) => {
  let changed = false;
  for (const key of reasoningDescriptorFields) {
    if (key === "reasoning") continue;
    if (!(key in descriptor) && key in model) {
      delete model[key];
      changed = true;
    }
  }
  if (model.reasoning && typeof model.reasoning === "object") {
    const descriptorReasoning = descriptor.reasoning;
    for (const key of nestedReasoningDescriptorFields) {
      if (
        !(descriptorReasoning && key in descriptorReasoning) &&
        key in model.reasoning
      ) {
        delete model.reasoning[key];
        changed = true;
      }
    }
    if (Object.keys(model.reasoning).length === 0) {
      delete model.reasoning;
      changed = true;
    }
  }
  return changed;
};
const assignDescriptorField = (target, key, value) => {
  if (
    key === "reasoning" &&
    value &&
    typeof value === "object" &&
    target[key] &&
    typeof target[key] === "object"
  ) {
    const merged = { ...target[key], ...value };
    if (JSON.stringify(target[key]) === JSON.stringify(merged)) return false;
    target[key] = merged;
    return true;
  }
  if (JSON.stringify(target[key]) === JSON.stringify(value)) return false;
  target[key] = value;
  return true;
};
const descriptorFor = (name) => {
  const existing = catalogRowForName(name);
  const descriptor = normalizeReasoningDescriptor({
    // Codex's renderer matches model rows by id/slug/name before it reads
    // supportedReasoningLevels. Injected routed rows therefore need the
    // visible route name in every stable identity slot. Rich upstream
    // identity remains authoritative when a row already exists.
    id: existing?.id || existing?.model || existing?.slug || name,
    slug: existing?.slug || existing?.model || existing?.id || name,
    name:
      existing?.name || existing?.displayName || existing?.display_name || name,
    ...(existing || {}),
    ...(existing?.reasoning && typeof existing.reasoning === "object"
      ? { reasoning: { ...existing.reasoning } }
      : {}),
    model: name,
    displayName:
      existing?.displayName || existing?.display_name || existing?.name || name,
    hidden: false,
  });
  const providerName =
    descriptor.providerName ||
    descriptor.provider_name ||
    (typeof descriptor.provider === "string"
      ? descriptor.provider
      : descriptor.provider?.name);
  if (typeof providerName === "string" && providerName.trim()) {
    descriptor.providerName = providerName.trim();
    descriptor.provider_name = providerName.trim();
  }
  return descriptor;
};
const codexModelCatalogDiagnostics = () => {
  const efforts = modelNames().map(
    (name) => descriptorFor(name).supportedReasoningEfforts || [],
  );
  return {
    reasoningModelCount: efforts.filter((levels) => levels.length > 0).length,
    maxEffortModelCount: efforts.filter((levels) =>
      levels.some((level) => level.reasoningEffort === "max"),
    ).length,
    ultraEffortModelCount: efforts.filter((levels) =>
      levels.some((level) => level.reasoningEffort === "ultra"),
    ).length,
  };
};
const setPropertyIfWritable = (target, key, value) => {
  if (!target || typeof target !== "object" || Object.isFrozen(target))
    return false;
  const property = Object.getOwnPropertyDescriptor(target, key);
  if (property && "writable" in property && property.writable === false)
    return false;
  if (!property && Object.isSealed(target)) return false;
  if (Object.is(target[key], value)) return false;
  try {
    target[key] = value;
  } catch {
    return false;
  }
  return Object.is(target[key], value);
};
const mutableModelTarget = (model) => {
  if (!model || typeof model !== "object") return model;
  const frozenReasoning =
    model.reasoning &&
    typeof model.reasoning === "object" &&
    (Object.isFrozen(model.reasoning) || Object.isSealed(model.reasoning));
  if (!Object.isFrozen(model) && !Object.isSealed(model) && !frozenReasoning)
    return model;
  return {
    ...model,
    ...(model.reasoning && typeof model.reasoning === "object"
      ? { reasoning: { ...model.reasoning } }
      : {}),
  };
};
const stringArray = (value) =>
  Array.isArray(value) && value.every((item) => typeof item === "string");
const modelArray = (value, allowEmpty = false) =>
  Array.isArray(value) &&
  (allowEmpty || value.length > 0) &&
  value.every((item) => modelIdentityValues(item).length > 0);
const projectModelNames = (existing, namesByIdentity, managedOnly) => {
  if (managedOnly) return [...namesByIdentity.values()];
  const existingIdentities = new Set(existing.map(normalizedIdentity));
  const retired = retiredManagedNames();
  const routed = [];
  const missing = [];
  for (const [identity, name] of namesByIdentity) {
    (existingIdentities.has(identity) ? routed : missing).push(name);
  }
  const untouched = existing.filter((name) => {
    const identity = normalizedIdentity(name);
    return (
      !namesByIdentity.has(identity) &&
      !retired.has(identity) &&
      catalogRowForName(name)?.enabled !== false
    );
  });
  return [...routed, ...untouched, ...missing];
};
const patchModelNameArray = (models, namesByIdentity, managedOnly) => {
  if (!stringArray(models)) return false;
  const ordered = projectModelNames(models, namesByIdentity, managedOnly);
  const changed =
    models.length !== ordered.length ||
    models.some((name, index) => name !== ordered[index]);
  if (changed) {
    if (Object.isFrozen(models) || Object.isSealed(models)) return false;
    try {
      models.splice(0, models.length, ...ordered);
    } catch {
      return false;
    }
  }
  return changed;
};
const replaceModelRows = (models, ordered) => {
  if (
    models.length === ordered.length &&
    models.every((model, index) => model === ordered[index])
  )
    return false;
  try {
    models.splice(0, models.length, ...ordered);
  } catch {
    return false;
  }
  return true;
};
const patchModelArray = (models, allowEmpty, managedOnly, canonicalOnly) => {
  if (!modelArray(models, allowEmpty)) return false;
  if (Object.isFrozen(models) || Object.isSealed(models)) return false;
  const names = modelNames();
  const descriptors = names.map(descriptorFor);
  // Replies from an earlier catalog can carry native metadata for a model ID
  // reused by the current routing configuration. Replace those rows outright.
  if (canonicalOnly) return replaceModelRows(models, descriptors);
  const retired = retiredManagedNames();
  const existing = models.filter((model) => {
    if (isRetiredManagedModel(model, retired)) return false;
    const row = catalogRowForModel(model);
    return row?.enabled !== false && (!managedOnly || row !== null);
  });
  const routedByName = new Map();
  const used = new Set();
  let changed = false;
  for (const [index, name] of names.entries()) {
    const descriptor = descriptors[index];
    const normalizedName = normalizedIdentity(name);
    const current =
      existing.find(
        (model) =>
          !used.has(model) &&
          normalizedIdentity(model.model) === normalizedName,
      ) ||
      existing.find(
        (model) =>
          !used.has(model) &&
          visibleIdentitiesIntersect(model, descriptor) &&
          descriptors.filter((item) => visibleIdentitiesIntersect(model, item))
            .length === 1,
      );
    if (!current) {
      existing.push(descriptor);
      routedByName.set(normalizedIdentity(name), descriptor);
      changed = true;
      continue;
    }
    const target = mutableModelTarget(current);
    if (target !== current) {
      existing[existing.indexOf(current)] = target;
      changed = true;
    }
    used.add(current);
    if (clearStaleReasoningFields(target, descriptor)) changed = true;
    for (const [key, value] of Object.entries(descriptor)) {
      if (assignDescriptorField(target, key, value)) changed = true;
    }
    routedByName.set(normalizedIdentity(name), target);
  }
  // Keep routed models in catalog order (including provider groups) while retaining any
  // unrelated Codex entries after them. Mutate the original array so renderer references live.
  const orderedRouted = names
    .map((name) => routedByName.get(normalizedIdentity(name)))
    .filter(Boolean);
  const untouched = managedOnly
    ? []
    : existing.filter((model) => !orderedRouted.includes(model));
  return replaceModelRows(models, [...orderedRouted, ...untouched]) || changed;
};
const removeHiddenNames = (container, key, namesByIdentity) => {
  if (!Array.isArray(container?.[key])) return false;
  const before = container[key].length;
  const filtered = container[key].filter(
    (name) => !namesByIdentity.has(normalizedIdentity(name)),
  );
  if (before === filtered.length) return false;
  return setPropertyIfWritable(container, key, filtered);
};
const patchNameSet = (setLike, namesByIdentity, managedOnly) => {
  if (!(setLike instanceof Set)) return false;
  const existing = [...setLike];
  const ordered = projectModelNames(existing, namesByIdentity, managedOnly);
  if (
    existing.length === ordered.length &&
    existing.every((name, index) => name === ordered[index])
  )
    return false;
  setLike.clear();
  for (const name of ordered) setLike.add(name);
  return true;
};
const patchModelContainer = (
  value,
  managedOnly = false,
  { modelList = false, canonicalOnly = false, seenArrays = new Set() } = {},
) => {
  if (!value || typeof value !== "object") return false;
  const looksLikeModelGate =
    "availableModels" in value ||
    "available_models" in value ||
    "useHiddenModels" in value ||
    "use_hidden_models" in value ||
    "defaultModel" in value ||
    "default_model" in value;
  if (!modelList && !looksLikeModelGate) return false;

  const containerModels = value.models;
  const result = value.result;
  const messageResult = value.message?.result;
  const allowEmptyGateModels =
    "defaultModel" in value ||
    "availableModels" in value ||
    "available_models" in value;
  let changed = false;
  for (const models of [
    modelList ? value : null,
    value.data,
    containerModels,
    result,
    result?.data,
    result?.models,
    value.pages?.[0]?.data,
    messageResult?.data,
    messageResult?.models,
  ]) {
    if (!Array.isArray(models) || seenArrays.has(models)) continue;
    const allowEmpty =
      modelList || (models === containerModels && allowEmptyGateModels);
    if (!allowEmpty && models.length === 0) continue;
    seenArrays.add(models);
    if (patchModelArray(models, allowEmpty, managedOnly, canonicalOnly))
      changed = true;
  }
  if (!looksLikeModelGate) return changed;

  const names = modelNames();
  const namesByIdentity = new Map(
    names.map((name) => [normalizedIdentity(name), name]),
  );
  if (patchModelNameArray(containerModels, namesByIdentity, managedOnly))
    changed = true;
  for (const key of ["availableModels", "available_models"]) {
    const models = value[key];
    if (
      patchNameSet(models, namesByIdentity, managedOnly) ||
      patchModelNameArray(models, namesByIdentity, managedOnly)
    )
      changed = true;
  }
  if (removeHiddenNames(value, "hiddenModels", namesByIdentity)) changed = true;
  if (removeHiddenNames(value, "hidden_models", namesByIdentity))
    changed = true;
  if ("useHiddenModels" in value && value.useHiddenModels !== false) {
    if (setPropertyIfWritable(value, "useHiddenModels", false)) changed = true;
  }
  if ("use_hidden_models" in value && value.use_hidden_models !== false) {
    if (setPropertyIfWritable(value, "use_hidden_models", false))
      changed = true;
  }
  if (canonicalOnly) {
    const name =
      namesByIdentity.get(normalizedIdentity(currentPayload().defaultModel)) ??
      names[0];
    if (
      "default_model" in value &&
      setPropertyIfWritable(value, "default_model", name ?? null)
    )
      changed = true;
    if (
      "defaultModel" in value &&
      setPropertyIfWritable(
        value,
        "defaultModel",
        name ? descriptorFor(name) : null,
      )
    )
      changed = true;
    return changed;
  }
  if (typeof value.default_model === "string" && names.length) {
    const defaultModel =
      namesByIdentity.get(normalizedIdentity(value.default_model)) ?? names[0];
    if (
      defaultModel !== value.default_model &&
      setPropertyIfWritable(value, "default_model", defaultModel)
    )
      changed = true;
  }
  if ("defaultModel" in value && value.defaultModel == null && names.length) {
    if (setPropertyIfWritable(value, "defaultModel", descriptorFor(names[0])))
      changed = true;
  }
  return changed;
};
const isManagedCodexModelQuery = (key) => {
  const payload = currentPayload();
  const provider =
    typeof payload.modelProvider === "string"
      ? payload.modelProvider.trim()
      : "";
  if (
    !Array.isArray(key) ||
    key[0] !== "models" ||
    key[1] !== "list" ||
    key[2] !== "local" ||
    !["chatgpt", "apikey", "no-auth"].includes(key[3]) ||
    payload.catalogAvailable !== true ||
    !provider ||
    provider === "openai"
  )
    return false;

  const tail = key.slice(5);
  if (
    tail.every(
      (part) =>
        part === null ||
        (typeof part !== "object" && typeof part !== "function"),
    )
  )
    return tail.length === 0 || tail.includes(provider);

  // Desktop also places the provider in an options object between two strings.
  // Only the own data property identifies the provider in that key shape.
  const [account, options, catalog] = tail;
  if (
    tail.length !== 3 ||
    typeof account !== "string" ||
    typeof catalog !== "string" ||
    !options ||
    typeof options !== "object"
  )
    return false;
  try {
    if (Array.isArray(options)) return false;
    const field = Object.getOwnPropertyDescriptor(options, "modelProvider");
    return !!field && Object.hasOwn(field, "value") && field.value === provider;
  } catch {
    return false;
  }
};
// Desktop filters model/list a second time using app-wide effort preferences
// and an official Ultra flag. Restore only managed rows after that selection;
// retain its other availability decisions and leave every other host alone.
const restoreCodexCatalogReasoningSelection = (key, selection) => {
  if (!isManagedCodexModelQuery(key) || !Array.isArray(selection?.models))
    return selection;
  const orderedNames = modelNames();
  const names = new Set(orderedNames.map(normalizedIdentity));
  const ranks = new Map(
    orderedNames.map((name, index) => [normalizedIdentity(name), index]),
  );
  // An explicit empty catalog is authoritative. A query cache can still
  // contain rows from before this injection, but none can belong to the
  // current managed provider. Every managed selection is restricted to the
  // current enabled catalog, including when it has no visible rows.
  const authoritativeEmptyCatalog =
    currentPayload().catalogAvailable === true &&
    Array.isArray(currentPayload().modelNames) &&
    names.size === 0;
  const retired = retiredManagedNames();
  let changed = false;
  const selectedModels = selection.models.flatMap((model) => {
    const row = catalogRowForModel(model);
    if (isRetiredManagedModel(model, retired) || row?.enabled === false) {
      changed = true;
      return [];
    }
    if (authoritativeEmptyCatalog) {
      changed = true;
      return [];
    }
    // A managed local query is projected strictly from the current CCSwitch
    // catalog. Native/provider-fetched rows outside that catalog must not
    // survive the second renderer-side filter.
    if (!row) {
      changed = true;
      return [];
    }
    const name = row?.model || model?.model;
    if (!names.has(normalizedIdentity(name))) {
      changed = true;
      return [];
    }
    const descriptor = descriptorFor(name);
    const next = { ...model };
    if (model.reasoning && typeof model.reasoning === "object")
      next.reasoning = { ...model.reasoning };
    clearStaleReasoningFields(next, descriptor);
    for (const field of reasoningDescriptorFields) {
      if (field in descriptor)
        assignDescriptorField(next, field, descriptor[field]);
    }
    next.supportedReasoningEfforts = descriptor.supportedReasoningEfforts || [];
    if (JSON.stringify(next) === JSON.stringify(model)) return [model];
    changed = true;
    return [next];
  });
  // Native selection may reorder the query rows or return a duplicate public
  // identity. Reapply only current catalog ranks to the rows it retained; never
  // revive a model filtered out for native availability or another host.
  const seen = new Set();
  const models = selectedModels.filter((model) => {
    const identity = normalizedIdentity(catalogRowForModel(model)?.model);
    if (seen.has(identity)) {
      changed = true;
      return false;
    }
    seen.add(identity);
    return true;
  });
  models.sort(
    (left, right) =>
      ranks.get(normalizedIdentity(catalogRowForModel(left)?.model)) -
      ranks.get(normalizedIdentity(catalogRowForModel(right)?.model)),
  );
  if (models.some((model, index) => model !== selectedModels[index]))
    changed = true;
  const hasModelSupportingMaxReasoningEffort = models.some((model) =>
    model.supportedReasoningEfforts?.some(
      (level) => level.reasoningEffort === "max",
    ),
  );
  const hasModelSupportingUltraReasoningEffort = models.some((model) =>
    model.supportedReasoningEfforts?.some(
      (level) => level.reasoningEffort === "ultra",
    ),
  );
  let defaultModel = selection.defaultModel;
  if (defaultModel) {
    const defaultRow = catalogRowForModel(defaultModel);
    const matching = models.filter((model) =>
      defaultRow
        ? catalogRowForModel(model) === defaultRow
        : normalizedIdentity(defaultModel.model)
          ? normalizedIdentity(model.model) ===
            normalizedIdentity(defaultModel.model)
          : visibleIdentitiesIntersect(model, defaultModel),
    );
    if (matching.length === 1) defaultModel = matching[0];
    else if (
      authoritativeEmptyCatalog ||
      matching.length === 0 ||
      isRetiredManagedModel(defaultModel, retired) ||
      catalogRowForModel(defaultModel)?.enabled === false
    )
      defaultModel = models[0];
  }
  if (
    !changed &&
    defaultModel === selection.defaultModel &&
    hasModelSupportingMaxReasoningEffort ===
      selection.hasModelSupportingMaxReasoningEffort &&
    hasModelSupportingUltraReasoningEffort ===
      selection.hasModelSupportingUltraReasoningEffort
  )
    return selection;
  const next = {
    ...selection,
    models,
    hasModelSupportingMaxReasoningEffort,
    hasModelSupportingUltraReasoningEffort,
  };
  if ("defaultModel" in selection) next.defaultModel = defaultModel;
  return next;
};
const unwrapCodexModelReasoningSelector = (select) => {
  const seen = new Set();
  while (typeof select === "function" && !seen.has(select)) {
    seen.add(select);
    let source = state.reasoningSelectorSources?.get(select);
    for (const entries of [
      state.reasoningQueryCaches,
      state.reasoningObserverPrototypes,
    ]) {
      if (source) break;
      for (const entry of entries?.values() || []) {
        if (!entry.selectorSources?.has(select)) continue;
        source = entry.selectorSources.get(select);
        break;
      }
      if (source) break;
    }
    if (!source) break;
    select = source;
  }
  return select;
};
// Codex's native model select reads `supportedReasoningEfforts` unguarded, so a
// managed model/list row that omits the field (a provider that declares no
// efforts) turns the whole picker into an error state. Guarantee the canonical
// empty array before native code runs, without inventing effort levels.
const ensureNativeModelReasoningEfforts = (value) => {
  if (!value || typeof value !== "object" || !Array.isArray(value.data))
    return value;
  let changed = false;
  const data = value.data.map((row) => {
    if (!row || typeof row !== "object") return row;
    if (Array.isArray(row.supportedReasoningEfforts)) return row;
    changed = true;
    return { ...row, supportedReasoningEfforts: [] };
  });
  return changed ? { ...value, data } : value;
};
const nativeReasoningRefreshOption = "__ccSwitchNativeReasoningRefreshVersion";
const nativeReasoningRefreshVersionForOptions = (options) => {
  const value = options?.[nativeReasoningRefreshOption];
  return Number.isSafeInteger(value) && value > 0 ? value : 0;
};
const projectCodexModelReasoningOptions = (
  record,
  options,
  selectorSources,
  nativeRefreshVersion = 0,
) => {
  const baseSelect = unwrapCodexModelReasoningSelector(options?.select);
  let select = baseSelect;
  if (
    isManagedCodexModelQuery(options?.queryKey) &&
    typeof baseSelect === "function"
  ) {
    const queryKey = JSON.stringify(options.queryKey);
    if (
      record.baseSelect !== baseSelect ||
      record.payload !== currentPayload() ||
      record.queryKey !== queryKey ||
      record.nativeRefreshVersion !== nativeRefreshVersion
    ) {
      record.baseSelect = baseSelect;
      record.payload = currentPayload();
      record.queryKey = queryKey;
      record.nativeRefreshVersion = nativeRefreshVersion;
      record.wrappedSelect = function ccSwitchCatalogReasoningSelection(
        ...values
      ) {
        const [rawData, ...rest] = values;
        return restoreCodexCatalogReasoningSelection(
          options.queryKey,
          baseSelect.apply(this, [
            ensureNativeModelReasoningEfforts(rawData),
            ...rest,
          ]),
        );
      };
      selectorSources.set(record.wrappedSelect, baseSelect);
      state.reasoningSelectorSources =
        state.reasoningSelectorSources || new WeakMap();
      state.reasoningSelectorSources.set(record.wrappedSelect, baseSelect);
    }
    select = record.wrappedSelect;
  } else {
    record.baseSelect = baseSelect;
    record.payload = currentPayload();
    record.queryKey = null;
    record.nativeRefreshVersion = nativeRefreshVersion;
    record.wrappedSelect = null;
  }
  return select === options?.select ? options : { ...options, select };
};
const patchCodexModelReasoningQueryObserverPrototype = (prototype) => {
  const payload = currentPayload();
  if (
    payload.catalogAvailable !== true ||
    typeof payload.modelProvider !== "string" ||
    !payload.modelProvider.trim() ||
    payload.modelProvider.trim() === "openai"
  )
    return false;
  if (!prototype || typeof prototype !== "object") return false;
  let descriptor;
  try {
    for (const method of [
      "createResult",
      "getCurrentResult",
      "getCurrentQuery",
      "getOptimisticResult",
      "setOptions",
    ]) {
      if (
        typeof Object.getOwnPropertyDescriptor(prototype, method)?.value !==
        "function"
      )
        return false;
    }
    descriptor = Object.getOwnPropertyDescriptor(prototype, "createResult");
  } catch {
    return false;
  }
  state.reasoningObserverPrototypes =
    state.reasoningObserverPrototypes || new Map();
  const retained = state.reasoningObserverPrototypes.get(prototype);
  if (retained) return descriptor.value === retained.patched;
  const original = descriptor.value;
  const entry = { observers: new WeakMap(), selectorSources: new WeakMap() };
  // Query signals compute snapshots before subscribing. Hook the shared
  // result boundary so those reads use the selector before TanStack memoizes
  // it, and only for the exact Query instances in our registered caches.
  const patched = function ccSwitchCatalogReasoningResult(
    query,
    options,
    ...args
  ) {
    const baseSelect = unwrapCodexModelReasoningSelector(options?.select);
    if (baseSelect !== options?.select)
      options = { ...options, select: baseSelect };
    if (
      isManagedCodexModelQuery(query?.queryKey) &&
      isManagedCodexModelQuery(options?.queryKey) &&
      typeof options?.select === "function"
    ) {
      let registered = false;
      for (const cache of state.reasoningQueryCaches?.keys() || []) {
        if (
          typeof cache.get === "function" && query.queryHash != null
            ? cache.get(query.queryHash) === query
            : cache.getAll().includes(query)
        ) {
          registered = true;
          break;
        }
      }
      if (registered) {
        let record = entry.observers.get(this);
        if (!record) {
          record = {};
          entry.observers.set(this, record);
        }
        options = projectCodexModelReasoningOptions(
          record,
          options,
          entry.selectorSources,
          nativeReasoningRefreshVersionForOptions(options),
        );
      }
    }
    return original.call(this, query, options, ...args);
  };
  entry.patched = patched;
  entry.dispose = () => {
    if (
      Object.getOwnPropertyDescriptor(prototype, "createResult")?.value ===
      patched
    )
      Object.defineProperty(prototype, "createResult", descriptor);
  };
  try {
    Object.defineProperty(prototype, "createResult", {
      ...descriptor,
      value: patched,
    });
  } catch {
    return false;
  }
  state.reasoningObserverPrototypes.set(prototype, entry);
  return true;
};
const patchCodexModelReasoningObserverPrototype = (observer) => {
  try {
    let prototype = Object.getPrototypeOf(observer);
    for (let depth = 0; prototype && depth < 5; depth += 1) {
      if (patchCodexModelReasoningQueryObserverPrototype(prototype)) return;
      prototype = Object.getPrototypeOf(prototype);
    }
  } catch {}
};
const patchCodexModelReasoningQueryCache = (cache) => {
  if (
    typeof cache?.getAll !== "function" ||
    typeof cache?.subscribe !== "function"
  )
    return false;
  state.reasoningQueryCaches = state.reasoningQueryCaches || new Map();
  let entry = state.reasoningQueryCaches.get(cache);
  if (!entry) {
    entry = {
      observers: new WeakMap(),
      selectorSources: new WeakMap(),
      refreshing: false,
      pendingNativeRefreshVersion: 0,
      disposed: false,
    };
    entry.refreshQuery = (
      query,
      forceNative = false,
      nativeRefreshVersion = 0,
    ) => {
      for (const observer of query?.observers || []) {
        patchCodexModelReasoningObserverPrototype(observer);
        let record = entry.observers.get(observer);
        if (!record) {
          if (
            !isManagedCodexModelQuery(query.queryKey) ||
            typeof observer?.setOptions !== "function" ||
            typeof observer.options?.select !== "function"
          )
            continue;
          record = { methods: new Map() };
          entry.observers.set(observer, record);
          const projectOptions = (options) =>
            projectCodexModelReasoningOptions(
              record,
              options,
              entry.selectorSources,
              nativeReasoningRefreshVersionForOptions(options),
            );
          // Optimistic reads run before setOptions on a normal render. Both
          // paths must use the same selector or the slider loses its levels again.
          for (const method of [
            "setOptions",
            "getOptimisticResult",
            "fetchOptimistic",
          ]) {
            const original = observer[method];
            if (typeof original !== "function") continue;
            const patched = function ccSwitchCatalogReasoningOptions(
              options,
              ...args
            ) {
              return original.call(this, projectOptions(options), ...args);
            };
            observer[method] = patched;
            record.methods.set(method, { original, patched });
          }
        }
        if (
          !isManagedCodexModelQuery(observer.options?.queryKey) &&
          !entry.selectorSources.has(observer.options?.select)
        )
          continue;
        // A new selector makes QueryObserver recompute cached data and notify
        // the picker without refetching or mutating the underlying cache.
        const wantsNativeRefresh =
          forceNative &&
          Number.isSafeInteger(nativeRefreshVersion) &&
          nativeRefreshVersion > 0 &&
          record.nativeRefreshVersion !== nativeRefreshVersion;
        const projectedOptions = projectCodexModelReasoningOptions(
          record,
          observer.options,
          entry.selectorSources,
          wantsNativeRefresh ? nativeRefreshVersion : 0,
        );
        if (
          record.payload !== currentPayload() ||
          observer.options?.select !== record.wrappedSelect ||
          wantsNativeRefresh
        ) {
          if (wantsNativeRefresh) {
            // The native scope wrapper is a read-time projection, so its atom
            // value changes without changing TanStack's cached query data.
            // One transient structural-sharing opt-out forces the public
            // observer to publish the already-projected snapshot to mounted
            // React consumers. Restore the caller's option immediately so
            // ordinary query updates retain their original semantics.
            const hadStructuralSharing = Object.prototype.hasOwnProperty.call(
              observer.options || {},
              "structuralSharing",
            );
            const structuralSharing = observer.options?.structuralSharing;
            const setOptions =
              record.methods.get("setOptions")?.original || observer.setOptions;
            setOptions.call(observer, {
              ...projectedOptions,
              [nativeReasoningRefreshOption]: nativeRefreshVersion,
              structuralSharing: false,
            });
            const restoredOptions = { ...observer.options };
            if (hadStructuralSharing)
              restoredOptions.structuralSharing = structuralSharing;
            else delete restoredOptions.structuralSharing;
            setOptions.call(observer, restoredOptions);
            // Keep the version in the record for deduplication, but never
            // retain the private marker on the observer's public options.
            try {
              delete observer.options[nativeReasoningRefreshOption];
            } catch {}
          } else {
            observer.setOptions(projectedOptions);
          }
        }
        // Native reasoning visibility is a renderer-local read-time projection.
        // Once its scope.get wrapper is installed, the mounted picker must
        // re-read the already-cached query result so React subscribers see the
        // newly exposed levels. QueryObserver.updateResult is the documented
        // public recomputation/notification boundary: it performs no fetch and
        // only notifies when the selected snapshot actually changed. Never call
        // private listener collections or mutate the native scope preference.
        if (forceNative && typeof observer.updateResult === "function")
          observer.updateResult();
      }
    };
    entry.refresh = (query, forceNative = false, nativeRefreshVersion = 0) => {
      if (entry.disposed) return;
      if (entry.refreshing) {
        if (
          forceNative &&
          Number.isSafeInteger(nativeRefreshVersion) &&
          nativeRefreshVersion > entry.pendingNativeRefreshVersion
        )
          entry.pendingNativeRefreshVersion = nativeRefreshVersion;
        return;
      }
      entry.refreshing = true;
      try {
        for (const item of query ? [query] : cache.getAll())
          entry.refreshQuery(item, forceNative, nativeRefreshVersion);
      } finally {
        entry.refreshing = false;
        const pending = entry.pendingNativeRefreshVersion;
        entry.pendingNativeRefreshVersion = 0;
        if (pending > 0 && pending > nativeRefreshVersion) {
          const schedule =
            typeof queueMicrotask === "function"
              ? queueMicrotask
              : (callback) => setTimeout(callback, 0);
          schedule(() => {
            if (!entry.disposed) entry.refresh(undefined, true, pending);
          });
        }
      }
    };
    // Explicit post-install boundary used by native reasoning reconciliation.
    // Keeping this separate from ordinary cache events prevents accidental
    // force-notification of unrelated observer updates.
    entry.refreshNative = (nativeRefreshVersion = 0) =>
      entry.refresh(undefined, true, nativeRefreshVersion);
    entry.restoreObserver = (observer) => {
      const record = entry.observers.get(observer);
      if (!record) return;
      for (const [method, { original, patched }] of record.methods) {
        if (observer[method] === patched) observer[method] = original;
      }
      let select = observer.options?.select;
      while (entry.selectorSources.has(select))
        select = entry.selectorSources.get(select);
      entry.observers.delete(observer);
      if (
        select !== observer.options?.select &&
        typeof observer.setOptions === "function"
      )
        observer.setOptions({ ...observer.options, select });
    };
    entry.unsubscribe = cache.subscribe((event) => {
      if (event?.type === "observerRemoved")
        entry.restoreObserver(event.observer);
      else if (
        event?.type === "observerAdded" ||
        event?.type === "observerOptionsUpdated"
      )
        entry.refresh(event.query);
    });
    entry.dispose = () => {
      entry.disposed = true;
      entry.pendingNativeRefreshVersion = 0;
      entry.unsubscribe?.();
      for (const query of cache.getAll()) {
        for (const observer of query?.observers || []) {
          entry.restoreObserver(observer);
        }
      }
    };
    state.reasoningQueryCaches.set(cache, entry);
  }
  // Retained v8 entries cannot replace their instance closures, but their
  // original methods still dispatch through the current prototype hook.
  for (const query of cache.getAll()) {
    for (const observer of query?.observers || [])
      patchCodexModelReasoningObserverPrototype(observer);
  }
  entry.refresh();
  return true;
};
