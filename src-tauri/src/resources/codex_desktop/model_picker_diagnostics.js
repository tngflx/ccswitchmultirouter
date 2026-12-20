// Inspect existing results only: installation currentness must not depend on
// picker readiness, or a pending/error observer would cause reinjection loops.
const codexPickerOwnData = (value, key) => {
  if (!value || !["object", "function"].includes(typeof value))
    return undefined;
  const field = Object.getOwnPropertyDescriptor(value, key);
  if (field && !("value" in field)) throw new Error("unreadable_picker_field");
  return field?.value;
};
const codexPickerDataArray = (value) => {
  if (!Array.isArray(value)) return null;
  const length = codexPickerOwnData(value, "length");
  if (!Number.isSafeInteger(length) || length > 25000)
    throw new Error("unreadable_picker_array");
  return Array.from({ length }, (_, index) => codexPickerOwnData(value, index));
};
// Match the bounded monitor allowlist so legitimate public aliases such as
// ~deepseek/... survive both diagnostic boundaries without admitting secrets.
const codexPickerModelIdentityIsSafe = (value) =>
  typeof value === "string" &&
  value.length <= 256 &&
  /^~?[A-Za-z0-9][A-Za-z0-9._/:@+ -]*$/.test(value) &&
  !value.includes("://") &&
  !/^~?(?:sk|rk|pk)[-_]/i.test(value) &&
  !/(?:api_key|apikey|token|secret)=/i.test(value);
const codexPickerModelSnapshot = (model) => {
  const snapshot = Object.create(null);
  for (const key of [
    "model",
    "id",
    "slug",
    "canonicalSlug",
    "canonical_slug",
    "name",
  ]) {
    const value = codexPickerOwnData(model, key);
    if (typeof value === "string") snapshot[key] = value;
  }
  const aliases = codexPickerOwnData(model, "aliases");
  if (Array.isArray(aliases)) {
    snapshot.aliases = codexPickerDataArray(aliases).filter(
      (alias) => typeof alias === "string",
    );
  } else if (aliases && typeof aliases === "object") {
    snapshot.aliases = Object.create(null);
    for (const [key, field] of Object.entries(
      Object.getOwnPropertyDescriptors(aliases),
    )) {
      if (!("value" in field)) throw new Error("unreadable_picker_alias");
      if (typeof field.value === "string") snapshot.aliases[key] = field.value;
    }
  }
  return snapshot;
};
const codexPickerCatalogHasOnlyNonGradedControls = (catalog, getNames) => {
  if (
    state.catalogReleased === true ||
    catalog.catalogReleased === true ||
    typeof catalog.modelProvider !== "string" ||
    !catalog.modelProvider.trim() ||
    catalog.modelProvider.trim() === "openai"
  )
    return false;
  try {
    const names = getNames();
    return (
      names.length > 0 &&
      names.every((name) => {
        const descriptor = descriptorFor(name);
        if (descriptor.ccSwitchReasoningControl?.kind === "boolean")
          return true;
        const row = catalogRowForName(name);
        if (codexPickerOwnData(row, "ccSwitchReasoningControl") !== undefined)
          return false;
        const levels = codexPickerDataArray(
          codexPickerOwnData(row, "supported_reasoning_levels"),
        );
        const control =
          descriptor.reasoning?.controlKind ??
          descriptor.reasoning?.control_kind;
        return (
          levels?.length === 0 &&
          descriptor.supportedReasoningEfforts.length === 0 &&
          (control === undefined ||
            ["none", "budget", "fixed"].includes(control))
        );
      })
    );
  } catch {
    return false;
  }
};
const codexModelPickerDiagnostics = (options) => {
  let includeModelObservations = false;
  try {
    includeModelObservations =
      codexPickerOwnData(options, "includeModelObservations") === true;
  } catch {}
  // Opt-in, bounded evidence from the same current-owner inspection below.
  // A successful native query row is not proof of a mounted/visible menu.
  const modelObservations = includeModelObservations
    ? {
        renderedMenuVerified: false,
        queryRowsVerified: false,
        truncated: false,
        unavailable: false,
        unavailableReasons: [],
        rows: [],
      }
    : null;
  const observationReasons = new Set();
  const observedRows = new Set();
  const observationUnavailable = (reason) => {
    if (modelObservations) observationReasons.add(reason);
  };
  const observationEffortIsSafe = (effort) =>
    CODEX_NATIVE_REASONING_EFFORTS.has(effort) || effort === "ultra";

  const diagnostics = {
    status: "pending",
    pickerObserverCount: 0,
    successObserverCount: 0,
    errorObserverCount: 0,
    pendingObserverCount: 0,
    unsupportedObserverCount: 0,
    unreadableObserverCount: 0,
    nativeVisibilityUnverifiedObserverCount: 0,
    booleanControlUnverifiedModelCount: 0,
    booleanControlReadyModelCount: 0,
    booleanControlNotObservedModelCount: 0,
    effortMismatchCount: 0,
    flagMismatchCount: 0,
    missingMaxModelCount: 0,
    missingUltraModelCount: 0,
    selectedMaxModelCount: 0,
    selectedUltraModelCount: 0,
  };
  const finishDiagnostics = () => {
    if (modelObservations) {
      if (!modelObservations.rows.length)
        observationUnavailable("no_verified_query_rows");
      modelObservations.unavailableReasons = [...observationReasons];
      modelObservations.unavailable = observationReasons.size > 0;
      modelObservations.queryRowsVerified =
        modelObservations.rows.length > 0 && !modelObservations.unavailable;
      diagnostics.modelObservations = modelObservations;
    }
    return diagnostics;
  };
  const catalog = currentPayload();
  // An unavailable catalog cannot establish picker compatibility. In contrast,
  // an explicit available empty catalog deliberately has no models to select.
  if (catalog.catalogAvailable !== true) {
    diagnostics.status = "unverified";
    observationUnavailable("catalog_unavailable");
    return finishDiagnostics();
  }
  const authoritativeEmptyCatalog =
    Array.isArray(catalog.modelNames) && catalog.modelNames.length === 0;
  // Resolving enabled names scans the catalog for each name. Share that work
  // across observers for this sample only, even when the payload changes in place.
  let names;
  let nameSet;
  const getNames = () => (names ??= modelNames());
  const hasName = (name) => (nameSet ??= new Set(getNames())).has(name);
  const seen = new Set();
  const mismatches = new Set();
  const missingMax = new Set();
  const missingUltra = new Set();
  const selectedMax = new Set();
  const selectedUltra = new Set();
  const booleanReadyModels = new Set();
  const booleanUnverifiedModels = new Set();
  const booleanNotObservedModels = new Set();
  let currentBooleanSelections;
  // Keep old hooks for orderly release, but a complete current owner snapshot
  // can exclude orphaned cache observers from readiness after navigation. An
  // incomplete/unloaded snapshot is unknown, never an authoritative empty set.
  const ownerInspection =
    modelObservations &&
    typeof codexNativeReasoningOwnerInspection === "function"
      ? codexNativeReasoningOwnerInspection()
      : undefined;
  const ownerProof =
    state.nativeReasoningVisibilityRequired === true &&
    typeof codexCurrentNativeReasoningOwnerProof === "function"
      ? codexCurrentNativeReasoningOwnerProof(ownerInspection)
      : null;
  if (ownerInspection) {
    diagnostics.ownerInspection = {
      ...ownerInspection,
      status: ownerProof
        ? "verified"
        : state.nativeReasoningVisibilityRequired === true
          ? "unverified"
          : "not_required",
    };
  }
  const currentNativeCaches = ownerProof?.caches ?? null;
  const nativeVisibilityPending =
    state.nativeReasoningVisibilityRequired === true &&
    !authoritativeEmptyCatalog &&
    currentNativeCaches === null &&
    state.scopedAppServerScopeScanComplete === false;
  // Prove current cache ownership independently. An explicitly non-graded
  // catalog has no native effort menu to check, while Boolean controls still
  // need their own proof below.
  const nativeProofRequired =
    state.nativeReasoningVisibilityRequired === true &&
    !authoritativeEmptyCatalog &&
    (currentNativeCaches === null ||
      !codexPickerCatalogHasOnlyNonGradedControls(catalog, getNames));
  if (modelObservations && !currentNativeCaches)
    observationUnavailable("native_owner_unverified");
  for (const cache of state.reasoningQueryCaches?.keys() || []) {
    if (currentNativeCaches && !currentNativeCaches.has(cache)) continue;
    let nativeVisibility = {
      status: nativeProofRequired
        ? nativeVisibilityPending
          ? "pending"
          : "unverified"
        : "not_required",
      missingEfforts: [],
    };
    let nativeHiddenEfforts = new Set();
    let queries;
    try {
      const getAll = codexDeclaredMethod(cache, "getAll");
      if (!getAll) throw new Error("unreadable_picker_cache");
      queries = codexPickerDataArray(getAll.call(cache));
      if (!queries) throw new Error("unreadable_picker_cache");
    } catch {
      diagnostics.unreadableObserverCount += 1;
      observationUnavailable("unreadable_picker_evidence");
      continue;
    }
    const hasManagedQuery = queries.some((query) => {
      try {
        return isManagedCodexModelQuery(
          codexPickerDataArray(codexPickerOwnData(query, "queryKey")),
        );
      } catch {
        return false;
      }
    });
    if (hasManagedQuery && nativeProofRequired) {
      // A null current-owner snapshot is unknown, never permission to trust an
      // older cache. Avoid reading the native signal at all for caches with no
      // managed local picker query (remote/empty owners remain Pending).
      if (
        currentNativeCaches !== null &&
        typeof readCodexNativeReasoningVisibility === "function"
      ) {
        try {
          const efforts = modelObservations
            ? [...CODEX_NATIVE_REASONING_EFFORTS, "ultra"]
            : Array.from(
                new Set(
                  getNames().flatMap((model) =>
                    (descriptorFor(model).supportedReasoningEfforts || []).map(
                      (level) => level.reasoningEffort,
                    ),
                  ),
                ),
              );
          nativeVisibility = readCodexNativeReasoningVisibility(
            cache,
            efforts,
            ownerProof,
          );
        } catch {}
      }
      nativeHiddenEfforts = new Set(nativeVisibility.missingEfforts);
    }
    for (const query of queries) {
      let observers;
      try {
        const key = codexPickerDataArray(codexPickerOwnData(query, "queryKey"));
        if (!isManagedCodexModelQuery(key)) continue;
        observers = codexPickerDataArray(
          codexPickerOwnData(query, "observers"),
        );
        if (!observers) throw new Error("unreadable_picker_observers");
      } catch {
        diagnostics.unreadableObserverCount += 1;
        observationUnavailable("unreadable_picker_evidence");
        continue;
      }
      for (const observer of observers) {
        if (seen.has(observer)) continue;
        seen.add(observer);
        try {
          const options = codexPickerOwnData(observer, "options");
          const key = codexPickerDataArray(
            codexPickerOwnData(options, "queryKey"),
          );
          if (!isManagedCodexModelQuery(key)) continue;
          diagnostics.pickerObserverCount += 1;
          const getCurrentResult = codexDeclaredMethod(
            observer,
            "getCurrentResult",
          );
          if (!getCurrentResult) throw new Error("unreadable_picker_result");
          const result = getCurrentResult.call(observer);
          const status = codexPickerOwnData(result, "status");
          if (status === "error") {
            diagnostics.errorObserverCount += 1;
            observationUnavailable("picker_query_error");
            continue;
          }
          if (status !== "success") {
            diagnostics.pendingObserverCount += 1;
            observationUnavailable("picker_query_pending");
            continue;
          }
          diagnostics.successObserverCount += 1;
          const selection = codexPickerOwnData(result, "data");
          const models = codexPickerDataArray(
            codexPickerOwnData(selection, "models"),
          );
          if (!models) {
            diagnostics.unsupportedObserverCount += 1;
            observationUnavailable("unsupported_picker_selection");
            continue;
          }
          if (!models.length && getNames().length) {
            diagnostics.pendingObserverCount += 1;
            observationUnavailable("picker_query_pending");
            continue;
          }
          if (modelObservations && nativeVisibility.status !== "known")
            observationUnavailable("native_visibility_unverified");
          if (nativeVisibility.status === "unverified")
            diagnostics.nativeVisibilityUnverifiedObserverCount += 1;
          let hasMax = false;
          let hasUltra = false;
          let unsupported = false;
          for (const model of models) {
            const row = catalogRowForModel(codexPickerModelSnapshot(model));
            if (!row || row.enabled === false || !hasName(row.model)) {
              unsupported = true;
              observationUnavailable("unsupported_picker_selection");
              continue;
            }
            const descriptor = descriptorFor(row.model);
            const control = descriptor.ccSwitchReasoningControl;
            if (control?.kind === "boolean") {
              try {
                if (currentBooleanSelections === undefined) {
                  const readSelections = codexPickerOwnData(
                    state,
                    "readNativeBooleanReasoningSelectionDiagnostics",
                  );
                  currentBooleanSelections =
                    typeof readSelections === "function"
                      ? (readSelections() ?? null)
                      : null;
                }
                const readControl = codexPickerOwnData(
                  state,
                  "readNativeBooleanReasoningControlDiagnostics",
                );
                const proof =
                  typeof readControl === "function"
                    ? readControl(row.model, currentBooleanSelections)
                    : null;
                const visibleStates = codexPickerDataArray(
                  codexPickerOwnData(proof, "visibleStates"),
                );
                const selectedState = codexPickerOwnData(
                  proof,
                  "selectedState",
                );
                const binaryUiReady =
                  codexPickerOwnData(proof, "status") === "ready" &&
                  codexPickerOwnData(proof, "model") === row.model &&
                  (selectedState === "on" ||
                    (control.disableAllowed && selectedState === "off")) &&
                  Array.isArray(visibleStates) &&
                  JSON.stringify(visibleStates) ===
                    JSON.stringify(
                      control.disableAllowed ? ["off", "on"] : ["on"],
                    );
                if (binaryUiReady) booleanReadyModels.add(row.model);
                else if (
                  codexPickerOwnData(proof, "status") === "not_observed" ||
                  codexPickerOwnData(proof, "status") === "not_active"
                )
                  booleanNotObservedModels.add(row.model);
                else booleanUnverifiedModels.add(row.model);
              } catch (error) {
                // An unreadable later proof must not leave a previous observer's
                // positive result counted as current control readiness.
                booleanUnverifiedModels.add(row.model);
                throw error;
              }
            }
            const expected = new Set(
              (descriptor.supportedReasoningEfforts || []).map(
                (level) => level.reasoningEffort,
              ),
            );
            const levels = codexPickerDataArray(
              codexPickerOwnData(model, "supportedReasoningEfforts"),
            );
            const actual = new Set();
            let invalid = !levels;
            for (const level of levels || []) {
              const effort = codexPickerOwnData(level, "reasoningEffort");
              if (typeof effort !== "string" || !effort.trim()) invalid = true;
              else actual.add(effort.trim());
            }
            if (
              modelObservations &&
              currentNativeCaches?.has(cache) &&
              nativeVisibility.status === "known"
            ) {
              const modelIdentity = row.model;
              const canonicalExpected =
                control?.kind === "boolean" ? [] : [...expected];
              const observedEfforts = [...actual];
              if (
                invalid ||
                !codexPickerModelIdentityIsSafe(modelIdentity) ||
                !canonicalExpected.every(observationEffortIsSafe) ||
                !observedEfforts.every(observationEffortIsSafe)
              ) {
                observationUnavailable("invalid_model_observation");
              } else {
                const nativeVisibleEfforts = observedEfforts.filter(
                  (effort) => !nativeHiddenEfforts.has(effort),
                );
                const observation = {
                  model: modelIdentity,
                  expectedEfforts: canonicalExpected,
                  observedEfforts,
                  nativeVisibleEfforts,
                  missingEfforts: canonicalExpected.filter(
                    (effort) =>
                      !actual.has(effort) || nativeHiddenEfforts.has(effort),
                  ),
                };
                const identity = JSON.stringify(observation);
                if (!observedRows.has(identity)) {
                  if (modelObservations.rows.length < 64) {
                    observedRows.add(identity);
                    modelObservations.rows.push(observation);
                  } else {
                    modelObservations.truncated = true;
                    observationUnavailable("row_limit");
                  }
                }
              }
            }
            if (
              invalid ||
              actual.size !== expected.size ||
              [...expected].some(
                (effort) =>
                  !actual.has(effort) ||
                  (nativeHiddenEfforts.has(effort) &&
                    // Binary transport aliases are not graded levels. Their
                    // presence is still checked strictly; missing independent
                    // UI proof remains Unverified through the Boolean counters
                    // above, not a fabricated graded-preference mismatch.
                    !(
                      control?.kind === "boolean" &&
                      ["none", "medium"].includes(effort)
                    )),
              )
            )
              mismatches.add(row.model);
            if (
              expected.has("max") &&
              (!actual.has("max") || nativeHiddenEfforts.has("max"))
            )
              missingMax.add(row.model);
            if (
              expected.has("ultra") &&
              (!actual.has("ultra") || nativeHiddenEfforts.has("ultra"))
            )
              missingUltra.add(row.model);
            if (actual.has("max")) {
              selectedMax.add(row.model);
              hasMax = true;
            }
            if (actual.has("ultra")) {
              selectedUltra.add(row.model);
              hasUltra = true;
            }
          }
          if (unsupported) diagnostics.unsupportedObserverCount += 1;
          else {
            for (const [field, expected] of [
              ["hasModelSupportingMaxReasoningEffort", hasMax],
              ["hasModelSupportingUltraReasoningEffort", hasUltra],
            ]) {
              const flag = codexPickerOwnData(selection, field);
              if (typeof flag === "boolean" && flag !== expected)
                diagnostics.flagMismatchCount += 1;
            }
          }
        } catch {
          diagnostics.unreadableObserverCount += 1;
          observationUnavailable("unreadable_picker_evidence");
        }
      }
    }
  }
  diagnostics.effortMismatchCount = mismatches.size;
  diagnostics.missingMaxModelCount = missingMax.size;
  diagnostics.missingUltraModelCount = missingUltra.size;
  diagnostics.selectedMaxModelCount = selectedMax.size;
  diagnostics.selectedUltraModelCount = selectedUltra.size;
  diagnostics.booleanControlUnverifiedModelCount = booleanUnverifiedModels.size;
  // Proofs remain per observer; counts are per canonical public model. Any
  // uncertain proof wins regardless of observer order, never last-proof-wins.
  diagnostics.booleanControlReadyModelCount = [...booleanReadyModels].filter(
    (model) => !booleanUnverifiedModels.has(model),
  ).length;
  diagnostics.booleanControlNotObservedModelCount = [
    ...booleanNotObservedModels,
  ].filter(
    (model) =>
      !booleanReadyModels.has(model) && !booleanUnverifiedModels.has(model),
  ).length;
  if (diagnostics.errorObserverCount) diagnostics.status = "error";
  else if (diagnostics.effortMismatchCount || diagnostics.flagMismatchCount)
    diagnostics.status = "mismatch";
  else if (
    diagnostics.unreadableObserverCount ||
    diagnostics.unsupportedObserverCount ||
    diagnostics.nativeVisibilityUnverifiedObserverCount ||
    diagnostics.booleanControlUnverifiedModelCount
  )
    diagnostics.status = "unverified";
  else if (nativeVisibilityPending) diagnostics.status = "pending";
  else if (authoritativeEmptyCatalog && !diagnostics.successObserverCount)
    diagnostics.status = "not_required";
  else if (diagnostics.pickerObserverCount && !diagnostics.pendingObserverCount)
    diagnostics.status = "ready";
  return finishDiagnostics();
};
Object.defineProperty(codexModelPickerDiagnostics, "readOnly", { value: true });
