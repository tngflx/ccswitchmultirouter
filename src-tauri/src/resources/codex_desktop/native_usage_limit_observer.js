// Use exact running observations or the app server's durable unread turn
// delivery. A terminal snapshot by itself cannot establish eligibility.
const codexNativeUsageLimitPageSize = 32;
const codexNativeUsageLimitMaxDiscoveryPages = 8;
const codexNativeUsageLimitConcurrentReads = 8;
// Return before the guardian's four-second CDP deadline.
const codexNativeUsageLimitBridgeWaitMs = 3000;
const codexNativeUsageLimitPendingFreshnessMs = 30000;
const codexNativeUsageLimitAcknowledgementGraceMs = 30000;
const codexNativeUsageLimitUnlistedGraceMs = 30000;
let codexNativeUsageLimitScan = null;
let codexNativeUsageLimitSharedScanId = null;
const codexNativeUsageLimitSources = new WeakMap();
// Thread/list pagination is runtime state only. A source object is replaced
// when its guarded request hook changes, so these WeakMaps naturally drop
// cursors that belong to an invalidated client generation. Keep loaded and
// persisted state in separate records because both readers run concurrently.
const codexNativeUsageLimitLoadedPagination = new WeakMap();
const codexNativeUsageLimitPersistedPagination = new WeakMap();
const codexNativeUsageLimitTurns = new Map();
const codexNativeUsageLimitAcknowledgements = new Map();
let codexNativeUsageLimitAcknowledgementRevision = 0;

const codexNativeUsageLimitSourceIsCurrent = (source) =>
  !!source &&
  codexNativeUsageLimitSources.get(source.client) === source &&
  continuationInstallationIsCurrent() &&
  source.generation === state.runtimeGeneration &&
  codexContinuationClientIsCurrent(source.client) &&
  codexVerifiedAppServerOriginalRequest(
    source.client,
    codexContinuationRequestPatchVersion,
  ) === source.request;

const codexNativeUsageLimitSourceForClient = (client) => {
  if (!client || !codexContinuationClientIsCurrent(client)) return null;
  const current = codexNativeUsageLimitSources.get(client);
  if (codexNativeUsageLimitSourceIsCurrent(current)) return current;
  const request = codexVerifiedAppServerOriginalRequest(
    client,
    codexContinuationRequestPatchVersion,
  );
  if (!request) return null;
  const source = { client, request, generation: state.runtimeGeneration };
  codexNativeUsageLimitSources.set(client, source);
  return source;
};
const codexNativeUsageLimitCurrentSources = () =>
  codexContinuationLocalClients()
    .map(codexNativeUsageLimitSourceForClient)
    .filter(codexNativeUsageLimitSourceIsCurrent);

const codexNativeUsageLimitScanIsCurrent = (scan) =>
  codexNativeUsageLimitScan === scan &&
  scan.generation === state.runtimeGeneration &&
  continuationInstallationIsCurrent();

const codexNativeUsageLimitSameAction = (evidence, current) => {
  // An action in another thread advances the shared revision and copies the
  // local projection. Only this thread's action IDs, methods and times matter.
  return (
    !!evidence &&
    !!current &&
    Object.keys(evidence).every(
      (key) =>
        key === "documentRevision" ||
        key === "localRecord" ||
        evidence[key] === current[key],
    )
  );
};

const codexNativeUsageLimitActionIsCurrent = (threadId, evidence) =>
  codexNativeUsageLimitSameAction(
    evidence,
    readCodexOwnerUserActionEvidence(threadId),
  );

const codexNativeUsageLimitUnreadActionAllows = (userAction, turn, turnId) => {
  if (
    [userAction.localMethod, userAction.persistedMethod].some(
      (method) => method !== null && method !== "turn/start",
    )
  )
    return false;
  const actionAtMs = Math.max(
    userAction.localAtMs ?? 0,
    userAction.persistedAtMs ?? 0,
  );
  if (!actionAtMs) return true;
  const startedAt = codexContinuationOwnData(turn, "startedAt");
  if (!Number.isSafeInteger(startedAt) || startedAt <= 0) return false;
  const startedAtMs = startedAt * 1000;
  if (!Number.isSafeInteger(startedAtMs)) return false;
  if (actionAtMs < startedAtMs) return true;
  // The turn's seconds timestamp cannot order a same-second replacement.
  // Server-generated UUIDv7 turn IDs carry millisecond precision.
  if (
    actionAtMs >= startedAtMs + 1000 ||
    !/^[\da-f]{8}-[\da-f]{4}-7[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/i.test(
      turnId,
    )
  )
    return false;
  const turnIdAtMs = Number.parseInt(turnId.slice(0, 13).replace("-", ""), 16);
  return turnIdAtMs < startedAtMs + 1000 && actionAtMs < turnIdAtMs;
};

const codexNativeUsageLimitAcknowledgementIsCurrent = (
  threadId,
  acknowledgement,
  now,
) => {
  const age = now - acknowledgement.receivedAtMs;
  return (
    age >= 0 &&
    age <= codexNativeUsageLimitAcknowledgementGraceMs &&
    codexNativeUsageLimitSourceIsCurrent(acknowledgement.source) &&
    codexNativeUsageLimitActionIsCurrent(threadId, acknowledgement.userAction)
  );
};

const keepCodexNativeUsageLimitRunningProof = (previous) =>
  previous &&
  codexNativeUsageLimitSourceIsCurrent(previous.source) &&
  codexNativeUsageLimitActionIsCurrent(previous.threadId, previous.userAction)
    ? { ...previous, observedAtMs: undefined, readFailed: true }
    : null;

const captureCodexNativeUsageLimitAcknowledgement = (
  client,
  threadId,
  model,
  continuation = null,
) => {
  try {
    if (!threadId || (model != null && !codexOwnerRemoteId(model))) return;

    const source = codexNativeUsageLimitSourceForClient(client);
    if (
      !codexNativeUsageLimitSourceIsCurrent(source) ||
      (continuation && source.request !== continuation.request)
    )
      return;
    const userAction = captureCodexOwnerUserActionEvidence(threadId);
    if (
      !userAction ||
      (!continuation && userAction.localMethod !== "turn/start")
    )
      return;

    return (response) => {
      try {
        if (
          !codexNativeUsageLimitSourceIsCurrent(source) ||
          !codexNativeUsageLimitActionIsCurrent(threadId, userAction)
        )
          return;
        const turn = codexContinuationOwnData(response, "turn");
        if (codexContinuationOwnData(turn, "status") !== "inProgress") return;
        const turnId = readCodexContinuationAcknowledgement(
          response,
          threadId,
          continuation?.baseTurnId ?? null,
        );
        const turnModel = codexContinuationOwnData(turn, "model");
        if (
          !turnId ||
          (turnModel != null &&
            (!codexOwnerRemoteId(turnModel) ||
              (model != null && turnModel !== model)))
        )
          return;
        codexNativeUsageLimitAcknowledgements.set(threadId, {
          source,
          turnId,
          model: model ?? turnModel,
          userAction,
          receivedAtMs: Date.now(),
        });
        codexNativeUsageLimitAcknowledgementRevision += 1;
      } catch {
        // An unreadable observation must not affect the original request.
      }
    };
  } catch {
    return undefined;
  }
};

const captureCodexNativeUsageLimitTurnStart = (client, method, params) => {
  try {
    const wrapped = method === "send-cli-request-for-host";
    const actualMethod = wrapped
      ? codexContinuationOwnData(params, "method")
      : method;
    if (
      actualMethod !== "turn/start" ||
      !isLocalAppServerTarget(client, params)
    )
      return;
    const requestParams = wrapped
      ? codexContinuationOwnData(params, "params")
      : params;
    return captureCodexNativeUsageLimitAcknowledgement(
      client,
      codexOwnerRemoteId(codexContinuationOwnData(requestParams, "threadId")),
      codexContinuationOwnData(requestParams, "model"),
    );
  } catch {
    return undefined;
  }
};

const codexNativeUsageLimitCurrentCandidates = (source, pagination) => {
  for (const threadId of pagination.cycleCandidates) {
    if (!codexNativeUsageLimitTurns.get(threadId)?.get(source)?.observedAtMs)
      pagination.cycleCandidates.delete(threadId);
  }
  for (const [threadId, observations] of codexNativeUsageLimitTurns) {
    if (observations.get(source)?.observedAtMs)
      pagination.cycleCandidates.add(threadId);
  }
  return new Set(
    [...pagination.cycleCandidates].filter(
      (threadId) =>
        codexNativeUsageLimitTurns.get(threadId)?.get(source)?.observedAtMs,
    ),
  );
};

const codexNativeUsageLimitPaginationFor = (records, scan, source) => {
  let pagination = records.get(source);
  if (!pagination) {
    pagination = {
      cursor: null,
      completed: null,
      cycleCandidates: new Set(),
      seenThreadIds: new Set(),
      seenCursors: new Set(),
    };
    records.set(source, pagination);
  }
  if (pagination.completed?.scanId !== scan.sharedScanId)
    pagination.completed = null;
  return pagination;
};

const codexNativeUsageLimitResetPagination = (
  scan,
  pagination,
  preserveCandidates = false,
) => {
  // A superseded scan can settle after its replacement has used this record.
  if (!codexNativeUsageLimitScanIsCurrent(scan)) return;
  pagination.cursor = null;
  pagination.completed = null;
  pagination.seenThreadIds.clear();
  pagination.seenCursors.clear();
  if (!preserveCandidates) pagination.cycleCandidates.clear();
};

const codexNativeUsageLimitCompleteListing = (
  threads,
  candidateThreads,
  fresh = false,
) => ({
  threads,
  candidateThreads: new Set(
    [...candidateThreads].filter((threadId) => threads.has(threadId)),
  ),
  retiredCandidateThreads: [...candidateThreads].filter(
    (threadId) => !threads.has(threadId),
  ),
  complete: true,
  fresh,
});

const codexNativeUsageLimitReadLoaded = async (scan, source) => {
  const pagination = codexNativeUsageLimitPaginationFor(
    codexNativeUsageLimitLoadedPagination,
    scan,
    source,
  );
  const threads = new Set();
  const candidateThreads = codexNativeUsageLimitCurrentCandidates(
    source,
    pagination,
  );
  if (pagination.completed)
    return codexNativeUsageLimitCompleteListing(
      pagination.completed.threads,
      candidateThreads,
    );
  const resumedFromCursor = pagination.cursor !== null;
  const cursors = pagination.seenCursors;
  if (pagination.cursor === null) {
    pagination.seenThreadIds.clear();
    cursors.clear();
  }
  const seenThreads = pagination.seenThreadIds;
  let cursor = pagination.cursor;
  if (cursor !== null) cursors.add(cursor);
  for (
    let pageIndex = 0;
    pageIndex < codexNativeUsageLimitMaxDiscoveryPages;
    pageIndex += 1
  ) {
    let result;
    try {
      result = await readOwnedCodexContinuationRequest(
        source.client,
        "thread/loaded/list",
        { cursor, limit: codexNativeUsageLimitPageSize },
      );
    } catch (error) {
      if (error instanceof CodexContinuationReadUnavailable) {
        codexNativeUsageLimitResetPagination(scan, pagination, true);
        return { threads, candidateThreads, complete: false, readFailed: true };
      }
      throw error;
    }
    if (
      !codexNativeUsageLimitScanIsCurrent(scan) ||
      !codexNativeUsageLimitSourceIsCurrent(source) ||
      result.request !== source.request
    )
      throw new Error("Codex loaded-session source changed");
    const page = codexOwnerRemoteReadPage(
      result.response,
      "data",
      codexNativeUsageLimitPageSize,
      // Codex Desktop omits nextCursor on terminal loaded-session pages,
      // including a terminal page that fills the requested limit.
      { allowMissingCursor: true },
    );
    for (let row = 0; row < page.length; row += 1) {
      const threadId = codexOwnerRemoteId(
        codexContinuationOwnData(page.values, String(row)),
      );
      if (!threadId || seenThreads.has(threadId))
        throw new Error("Codex loaded-session binding is unavailable");
      seenThreads.add(threadId);
      threads.add(threadId);
    }
    const nextCursor = codexContinuationPageCursor(result.response, true);
    if (nextCursor === undefined)
      throw new Error("Codex loaded-session cursor is unavailable");
    if (cursors.has(nextCursor))
      throw new Error("Codex loaded-session cursor repeated");
    cursors.add(nextCursor);
    if (nextCursor === null) {
      const completeThreads = new Set(seenThreads);
      codexNativeUsageLimitResetPagination(scan, pagination);
      if (resumedFromCursor)
        pagination.completed = {
          scanId: scan.sharedScanId,
          threads: completeThreads,
        };
      return codexNativeUsageLimitCompleteListing(
        completeThreads,
        candidateThreads,
        !resumedFromCursor,
      );
    }
    pagination.cursor = nextCursor;
    cursor = nextCursor;
  }
  return { threads, candidateThreads, complete: false };
};

const codexNativeUsageLimitReadPersisted = async (scan, source) => {
  const pagination = codexNativeUsageLimitPaginationFor(
    codexNativeUsageLimitPersistedPagination,
    scan,
    source,
  );
  const resumedFromCursor = pagination.cursor !== null;
  const rereadThreads = new Set();
  // A persisted-list receipt is a snapshot of the page that returned it.
  // A capped scan resumes after earlier pages, so carrying those receipts
  // would use stale metadata when thread/read omits its own readState.
  const readStates = new Map();
  const candidateThreads = codexNativeUsageLimitCurrentCandidates(
    source,
    pagination,
  );
  if (pagination.completed)
    return {
      ...codexNativeUsageLimitCompleteListing(
        pagination.completed.threads,
        candidateThreads,
      ),
      readStates,
      resumedFromCursor: true,
    };
  const cursors = pagination.seenCursors;
  if (pagination.cursor === null) {
    pagination.seenThreadIds.clear();
    cursors.clear();
  }
  const seenThreads = pagination.seenThreadIds;
  let cursor = pagination.cursor;
  if (cursor !== null) cursors.add(cursor);
  for (
    let pageIndex = 0;
    pageIndex < codexNativeUsageLimitMaxDiscoveryPages;
    pageIndex += 1
  ) {
    let result;
    try {
      result = await readOwnedCodexContinuationRequest(
        source.client,
        "thread/list",
        {
          cursor,
          limit: codexNativeUsageLimitPageSize,
          sortKey: "updated_at",
          sortDirection: "desc",
          archived: false,
          sourceKinds: ["vscode", "appServer"],
          modelProviders: [],
        },
      );
    } catch (error) {
      if (error instanceof CodexContinuationReadUnavailable) {
        codexNativeUsageLimitResetPagination(scan, pagination, true);
        return {
          threads: rereadThreads,
          rereadThreads,
          readStates,
          candidateThreads,
          resumedFromCursor,
          complete: false,
          readFailed: true,
        };
      }
      throw error;
    }
    if (
      !codexNativeUsageLimitScanIsCurrent(scan) ||
      !codexNativeUsageLimitSourceIsCurrent(source) ||
      result.request !== source.request
    )
      throw new Error("Codex persisted-session source changed");
    const persistedValues = codexContinuationOwnData(result.response, "data");
    const persistedLength = codexOwnerRemoteArrayLength(persistedValues);
    const page = codexOwnerRemoteReadPage(
      result.response,
      "data",
      codexNativeUsageLimitPageSize,
      { allowMissingCursor: persistedLength === 0 },
    );
    let readStatesValue = codexContinuationOwnData(
      result.response,
      "readStates",
    );
    if (readStatesValue === undefined && page.length === 0)
      readStatesValue = {};
    if (
      !readStatesValue ||
      typeof readStatesValue !== "object" ||
      Array.isArray(readStatesValue)
    )
      throw new Error("Codex persisted-session read states are unavailable");
    for (let row = 0; row < page.length; row += 1) {
      const thread = codexContinuationOwnData(page.values, String(row));
      const threadId = codexOwnerRemoteId(
        codexContinuationOwnData(thread, "id"),
      );
      if (!threadId || seenThreads.has(threadId))
        throw new Error("Codex persisted-session binding is unavailable");
      seenThreads.add(threadId);
      rereadThreads.add(threadId);
      const receiptDescriptor = Object.getOwnPropertyDescriptor(
        readStatesValue,
        threadId,
      );
      if (receiptDescriptor && !Object.hasOwn(receiptDescriptor, "value"))
        throw new Error("Codex persisted-session read state is unavailable");
      const receipt = receiptDescriptor?.value;
      const anchor = codexContinuationOwnData(receipt, "firstUnread");
      const turnId = codexOwnerRemoteId(
        codexContinuationOwnData(anchor, "turnId"),
      );
      const revision = codexContinuationOwnData(receipt, "revision");
      if (
        codexContinuationOwnData(anchor, "type") === "turn" &&
        turnId &&
        typeof revision === "string" &&
        revision.length > 0 &&
        revision.length <= 256
      ) {
        const readState = {
          firstUnread: { type: "turn", turnId },
          revision,
        };
        readStates.set(threadId, readState);
      }
    }
    const nextCursor = codexContinuationPageCursor(
      result.response,
      page.length === 0,
    );
    if (nextCursor === undefined)
      throw new Error("Codex persisted-session cursor is unavailable");
    if (cursors.has(nextCursor))
      throw new Error("Codex persisted-session cursor repeated");
    cursors.add(nextCursor);
    if (nextCursor === null) {
      const completeThreads = new Set(seenThreads);
      codexNativeUsageLimitResetPagination(scan, pagination);
      if (resumedFromCursor)
        pagination.completed = {
          scanId: scan.sharedScanId,
          threads: completeThreads,
        };
      return {
        ...codexNativeUsageLimitCompleteListing(
          completeThreads,
          candidateThreads,
          !resumedFromCursor,
        ),
        rereadThreads,
        readStates,
        resumedFromCursor,
      };
    }
    pagination.cursor = nextCursor;
    cursor = nextCursor;
  }
  return {
    threads: seenThreads,
    rereadThreads,
    readStates,
    candidateThreads,
    resumedFromCursor,
    complete: false,
  };
};

const codexNativeUsageLimitReadTurn = async (
  scan,
  source,
  threadId,
  previous,
  idlePeers,
  turnHeads,
  fallbackReadState,
  candidateCarriedFromPersistedScan,
  onUnloadedCandidate,
) => {
  const userAction = captureCodexOwnerUserActionEvidence(threadId);
  if (!userAction) throw new Error("Codex user-action evidence is unavailable");
  const metadataReadAtMs = turnHeads ? Date.now() : null;
  const { thread, request, unreadTurn, readStateOmitted } =
    await readExactCodexContinuationThread(
      source.client,
      threadId,
      false,
      fallbackReadState,
    );
  if (
    request !== source.request ||
    !codexNativeUsageLimitScanIsCurrent(scan) ||
    !codexNativeUsageLimitSourceIsCurrent(source) ||
    !codexNativeUsageLimitActionIsCurrent(threadId, userAction)
  )
    throw new Error("Codex thread evidence changed while reading metadata");
  const status = codexContinuationOwnData(
    codexContinuationOwnData(thread, "status"),
    "type",
  );
  const readAcknowledgement = () => {
    const acknowledgement = codexNativeUsageLimitAcknowledgements.get(threadId);
    return acknowledgement?.source === source ? acknowledgement : null;
  };
  const ownership = codexUsageLimitThreadOwnership(thread);
  if (ownership !== "main") {
    if (readAcknowledgement())
      codexNativeUsageLimitAcknowledgements.delete(threadId);
    // An exact ownership exclusion also applies to candidates other
    // renderers found. Missing metadata cannot establish that exclusion.
    if (ownership === "excluded") scan.excludedThreads.add(threadId);
    else if (onUnloadedCandidate || scan.proxyTurnsByThread.has(threadId))
      scan.invalidatedThreads.add(threadId);
    // An owning peer can invalidate a competing candidate in this scan.
    return idlePeers ? { source, userAction, runningProof: false } : null;
  }
  if (!["active", "idle", "systemError", "notLoaded"].includes(status))
    throw new Error("Codex thread status is unavailable");
  if (status === "notLoaded") onUnloadedCandidate?.();

  const acknowledgement = readAcknowledgement();
  const priorObservation =
    previous?.source === source &&
    codexNativeUsageLimitSameAction(previous.userAction, userAction)
      ? previous
      : null;
  const acknowledgedTurn =
    acknowledgement &&
    codexNativeUsageLimitSameAction(acknowledgement.userAction, userAction)
      ? acknowledgement
      : null;
  if (
    acknowledgement &&
    !acknowledgedTurn &&
    codexNativeUsageLimitActionIsCurrent(threadId, userAction)
  )
    codexNativeUsageLimitAcknowledgements.delete(threadId);
  const readLatestTurn = () =>
    codexNativeUsageLimitReadLatestTurn({
      scan,
      source,
      threadId,
      thread,
      status,
      userAction,
      previous,
      priorObservation,
      unreadTurn,
      acknowledgedTurn,
      readAcknowledgement,
      turnHeads,
      metadataReadAtMs,
      readStateOmitted,
      fallbackReadState,
      candidateCarriedFromPersistedScan,
    });
  const needsProxyHead =
    turnHeads &&
    scan.proxyTurnsByThread.has(threadId) &&
    status !== "notLoaded";
  const needsUnreadHead =
    (status === "idle" || status === "systemError") &&
    (unreadTurn || previous?.unreadRevision);
  if (
    status !== "active" &&
    (priorObservation == null || priorObservation.runningProof === false) &&
    acknowledgedTurn == null &&
    !needsUnreadHead &&
    !needsProxyHead
  ) {
    idlePeers?.set(source, readLatestTurn);
    return null;
  }
  return readLatestTurn();
};

const codexNativeUsageLimitReadLatestTurn = async ({
  scan,
  source,
  threadId,
  thread,
  status,
  userAction,
  previous,
  priorObservation,
  unreadTurn,
  acknowledgedTurn,
  readAcknowledgement,
  turnHeads,
  metadataReadAtMs,
  readStateOmitted,
  fallbackReadState,
  candidateCarriedFromPersistedScan,
}) => {
  const threadModelField = codexOwnerRemoteOwnData(thread, "model");
  const threadModel = codexOwnerRemoteId(threadModelField);
  const modelProvider = codexOwnerRemoteId(
    codexContinuationOwnData(thread, "modelProvider"),
  );
  if (
    (threadModelField != null && !threadModel) ||
    threadModel?.toLowerCase() === "unknown" ||
    !modelProvider
  )
    throw new Error("Codex thread model metadata is unavailable");
  if (
    status !== "active" &&
    !acknowledgedTurn &&
    priorObservation &&
    priorObservation.modelProvider !== modelProvider
  )
    return {
      ...priorObservation,
      modelProvider,
      observedAtMs: undefined,
      runningProof: false,
      readFailed: false,
    };

  const readAtMs = turnHeads ? Date.now() : null;
  const page = await readOwnedCodexContinuationRequest(
    source.client,
    "thread/turns/list",
    {
      threadId,
      cursor: null,
      limit: 1,
      sortDirection: "desc",
      itemsView: "notLoaded",
    },
  );
  if (
    page.request !== source.request ||
    !codexNativeUsageLimitScanIsCurrent(scan) ||
    !codexNativeUsageLimitSourceIsCurrent(source) ||
    !codexNativeUsageLimitActionIsCurrent(threadId, userAction)
  )
    throw new Error(
      "Codex thread evidence changed while reading the latest turn",
    );
  // This read only uses the newest turn and never follows the cursor.
  const { values } = codexOwnerRemoteReadPage(page.response, "data", 1, {
    allowMissingCursor: true,
  });
  const turn = codexContinuationOwnData(values, "0");
  const turnId = codexOwnerRemoteId(codexContinuationOwnData(turn, "id"));
  const turnStatus = codexContinuationOwnData(turn, "status");
  const turnModelField = codexOwnerRemoteOwnData(turn, "model");
  const turnModel = codexOwnerRemoteId(turnModelField);
  if (
    !turnId ||
    !["inProgress", "completed", "failed", "interrupted"].includes(
      turnStatus,
    ) ||
    codexContinuationOwnData(turn, "itemsView") !== "notLoaded" ||
    codexOwnerRemoteArrayLength(codexContinuationOwnData(turn, "items")) !==
      0 ||
    (turnModelField != null && !turnModel)
  )
    throw new Error("Codex latest-turn metadata is unavailable");
  const previousTurn =
    priorObservation?.turnId === turnId &&
    priorObservation.runningProof !== false &&
    priorObservation.modelProvider === modelProvider
      ? priorObservation
      : null;
  const currentAcknowledgement = readAcknowledgement();
  const matchedAcknowledgement =
    currentAcknowledgement &&
    codexNativeUsageLimitSameAction(
      currentAcknowledgement.userAction,
      userAction,
    )
      ? currentAcknowledgement
      : null;
  if (matchedAcknowledgement && matchedAcknowledgement.turnId !== turnId) {
    // The acknowledgement can arrive before the latest-turn read includes it.
    // Keep the count partial until the exact turn is readable or proof expires.
    return null;
  }
  if (matchedAcknowledgement)
    codexNativeUsageLimitAcknowledgements.delete(threadId);
  const modelEvidence = [
    threadModel,
    turnModel,
    previousTurn?.model,
    matchedAcknowledgement?.model,
  ];
  const model = modelEvidence.find((value) => value != null) ?? null;
  const modelIsConsistent =
    model?.toLowerCase() !== "unknown" &&
    modelEvidence.every((value) => value == null || value === model);
  const pendingState = codexOwnerContinuationPendingState(thread);
  const pendingStateIsClear = modelIsConsistent && pendingState === "clear";
  // The metadata and head can straddle a state change. Wait for the latest
  // turn to agree with the thread's loaded activity before displacing proof.
  if (
    turnHeads &&
    status !== "notLoaded" &&
    (status === "active") === (turnStatus === "inProgress")
  )
    turnHeads.set(source, {
      turnId,
      userAction,
      readAtMs,
      metadataReadAtMs,
      model,
      modelProvider,
      blocker: modelIsConsistent
        ? turnStatus === "inProgress"
          ? "active"
          : pendingState === "blocked"
            ? "pending"
            : null
        : null,
      settledCompleted: turnStatus === "completed" && pendingStateIsClear,
    });
  const currentTurn = {
    source,
    threadId,
    turnId,
    model,
    modelProvider,
    userAction,
    unreadRevision:
      unreadTurn?.revision ??
      (readStateOmitted &&
      fallbackReadState != null &&
      priorObservation?.turnId === turnId
        ? priorObservation.unreadRevision
        : undefined),
  };
  // A peer without running proof can verify the failure binding or contradict
  // it. Its terminal observation cannot qualify a turn on its own.
  const rejectedTurn = { ...currentTurn, runningProof: false };
  const unreadReceiptUnavailable =
    unreadTurn == null && fallbackReadState == null;
  if (
    unreadReceiptUnavailable &&
    (candidateCarriedFromPersistedScan ||
      (!readStateOmitted && typeof previous?.unreadRevision === "string") ||
      (readStateOmitted &&
        status !== "notLoaded" &&
        previous?.observedAtMs &&
        typeof previous?.unreadRevision === "string"))
  ) {
    return rejectedTurn;
  }
  if (!modelIsConsistent)
    return status === "active" && previous?.turnId === turnId
      ? { source, threadId, turnId }
      : rejectedTurn;
  if (
    status === "active" &&
    turnStatus === "inProgress" &&
    pendingStateIsClear
  ) {
    // An interrupt can leave the same turn active until the server settles.
    // A replacement can be sampled when its server start time follows the stop.
    const actionMethods = [userAction.localMethod, userAction.persistedMethod];
    const startedAtSeconds = codexContinuationOwnData(turn, "startedAt");
    const startedAfterInterrupt =
      actionMethods.includes("turn/interrupt") &&
      actionMethods.every(
        (method) =>
          method === null ||
          method === "turn/start" ||
          method === "turn/interrupt",
      ) &&
      Number.isSafeInteger(startedAtSeconds) &&
      Number.isSafeInteger(startedAtSeconds * 1000) &&
      startedAtSeconds * 1000 >
        Math.max(userAction.localAtMs ?? 0, userAction.persistedAtMs ?? 0);
    if (
      matchedAcknowledgement ||
      previousTurn ||
      ((previous?.turnId !== turnId || previous.runningProof === false) &&
        (actionMethods.every(
          (method) => method === null || method === "turn/start",
        ) ||
          startedAfterInterrupt))
    )
      return currentTurn;
    if (previous?.turnId === turnId) return { source, threadId, turnId };
    return rejectedTurn;
  }
  const hasRunningProof = previousTurn || matchedAcknowledgement;
  // The metadata and latest-turn calls are separate. Keep the exact proof
  // while either snapshot shows activity and wait for both to settle.
  if (status === "active" || turnStatus === "inProgress")
    return hasRunningProof ? currentTurn : rejectedTurn;
  if (turnStatus !== "failed" && turnStatus !== "interrupted")
    return rejectedTurn;
  const error = codexContinuationOwnData(turn, "error");
  // The exact ticket is matched against the reconciled head and request
  // epoch before publication. Keep proxy-dependent classification separate
  // from native proof so continuation can use the same predicate as the scan.
  const head = turnHeads?.get(source);
  const exactProxyObserved =
    head &&
    scan.proxyTurnsByThread
      .get(threadId)
      ?.some(
        (proxy) =>
          proxy.turnId === turnId && proxy.observedAtMs <= head.readAtMs,
      );
  const proxyVerdict =
    exactProxyObserved && model
      ? classifyCodexUsageLimitContinuationThread(
          thread,
          turn,
          threadId,
          model,
          turnId,
          null,
          true,
        )
      : null;
  if (proxyVerdict?.ready) head.recoverableModel = model;
  if (!codexContinuationIsUsageLimitInterruption(error)) return rejectedTurn;
  const eligibleUnreadTurn =
    unreadTurn?.turnId === turnId &&
    codexNativeUsageLimitUnreadActionAllows(userAction, turn, turnId);
  if (!pendingStateIsClear)
    return hasRunningProof
      ? currentTurn
      : { ...rejectedTurn, settledUsageLimit: eligibleUnreadTurn };
  if (status === "notLoaded") {
    // Continuation needs a loaded thread. Keep running proof for a later
    // read and let an exact unread failure corroborate a loaded peer.
    return {
      ...(hasRunningProof ? currentTurn : rejectedTurn),
      settledUsageLimit: eligibleUnreadTurn,
    };
  }
  const verifiedAtMs = Date.now();
  if (!hasRunningProof) {
    if (!eligibleUnreadTurn)
      return {
        ...rejectedTurn,
        settledUsageLimit:
          !previous?.unreadRevision || previous.turnId !== turnId,
      };
    return {
      ...rejectedTurn,
      unreadRevision: unreadTurn.revision,
      observedAtMs:
        priorObservation?.turnId === turnId &&
        priorObservation.unreadRevision === unreadTurn.revision
          ? (priorObservation.observedAtMs ?? verifiedAtMs)
          : verifiedAtMs,
      verifiedAtMs,
    };
  }
  return {
    ...currentTurn,
    observedAtMs: previousTurn?.observedAtMs ?? verifiedAtMs,
    verifiedAtMs,
  };
};

const readCodexNativeUsageLimitMarkers = () => {
  try {
    return readCodexContinuationMarkers();
  } catch {
    return null;
  }
};

const codexNativeUsageLimitStoredBindingForThread = (
  threadId,
  now,
  readMarkers,
) => {
  const observations = codexNativeUsageLimitTurns.get(threadId);
  if (!observations) return null;
  let candidate;
  let reportedFailure;
  let conflicting = false;
  let unreadable = false;
  for (const turn of observations.values()) {
    if (
      turn.unlistedAtMs != null ||
      !codexNativeUsageLimitSourceIsCurrent(turn.source)
    )
      continue;
    if (
      turn.userAction &&
      !codexNativeUsageLimitActionIsCurrent(threadId, turn.userAction)
    )
      continue;
    if (turn.readFailed) {
      unreadable = true;
      continue;
    }
    if (!turn.observedAtMs && !turn.settledUsageLimit) {
      conflicting = true;
      continue;
    }
    if (
      turn.observedAtMs &&
      (now < turn.verifiedAtMs ||
        now - turn.verifiedAtMs > codexNativeUsageLimitPendingFreshnessMs)
    )
      continue;
    if (
      reportedFailure &&
      (reportedFailure.turnId !== turn.turnId ||
        reportedFailure.modelProvider !== turn.modelProvider ||
        (reportedFailure.model != null &&
          turn.model != null &&
          reportedFailure.model !== turn.model))
    )
      conflicting = true;
    if (
      !reportedFailure ||
      (reportedFailure.model == null && turn.model != null)
    )
      reportedFailure = turn;
    if (
      turn.observedAtMs &&
      (!candidate || (candidate.model == null && turn.model != null))
    )
      candidate = turn;
  }
  if (!candidate) return null;
  // A verified disagreement can invalidate this thread even in a partial
  // snapshot. An unreadable peer only defers this renderer's endorsement.
  if (conflicting) return { conflicting: true };
  if (unreadable) return null;
  if (readMarkers) {
    const markers = readMarkers();
    if (!markers || Object.hasOwn(markers, `${threadId}:${candidate.turnId}`))
      return null;
  }
  return { candidate };
};

const codexNativeUsageLimitBindingForThread = (
  threadId,
  now,
  readMarkers = readCodexNativeUsageLimitMarkers,
) =>
  codexNativeUsageLimitScan?.pendingSharedThreads?.has(threadId)
    ? null
    : codexNativeUsageLimitStoredBindingForThread(threadId, now, readMarkers);

const codexNativeUsageLimitPendingVerification = (
  threadId,
  turnId,
  model,
  observedAtMs,
  client,
) => {
  const scan = codexNativeUsageLimitScan;
  if (
    !scan?.pendingSharedThreads?.has(threadId) ||
    !codexNativeUsageLimitScanIsCurrent(scan)
  )
    return;
  const candidate = codexNativeUsageLimitStoredBindingForThread(
    threadId,
    Date.now(),
    readCodexNativeUsageLimitMarkers,
  )?.candidate;
  // Only use prior evidence to wait for work already in flight. The caller
  // must check the reconciled observation again before any continuation.
  if (
    !candidate ||
    candidate.turnId !== turnId ||
    candidate.observedAtMs !== observedAtMs ||
    (candidate.model !== null && candidate.model !== model) ||
    (client && candidate.source.client !== client)
  )
    return;

  const waiters = scan.sharedThreadWaiters;
  const existing = waiters.get(threadId);
  if (existing) return existing.promise;
  let resolve;
  const promise = new Promise((finish) => {
    resolve = finish;
  });
  const settle = (reviewed) => {
    clearTimeout(timer);
    waiters.delete(threadId);
    resolve(reviewed);
  };
  const timer = setTimeout(
    () => settle(false),
    codexNativeUsageLimitBridgeWaitMs,
  );
  waiters.set(threadId, { promise, settle });
  return promise;
};

const projectCodexNativeUsageLimitCandidate = ({
  threadId,
  turnId,
  model,
  modelProvider,
  observedAtMs,
}) => ({ threadId, turnId, model, modelProvider, observedAtMs });

state.getCodexNativeUsageLimitCandidate = (threadId, turnId, client) => {
  const candidate = codexNativeUsageLimitBindingForThread(
    threadId,
    Date.now(),
  )?.candidate;
  if (
    !candidate ||
    candidate.turnId !== turnId ||
    (client && candidate.source.client !== client)
  )
    return null;
  const projection = projectCodexNativeUsageLimitCandidate(candidate);
  return candidate.unreadRevision
    ? { ...projection, unreadRevision: candidate.unreadRevision }
    : projection;
};

const invalidateCodexNativeUsageLimitUnreadObservation = (
  client,
  { threadId, turnId, unreadRevision, observedAtMs },
) => {
  const observations = codexNativeUsageLimitTurns.get(threadId);
  const source = codexNativeUsageLimitSources.get(client);
  const current = observations?.get(source);
  if (
    current?.turnId !== turnId ||
    current.observedAtMs !== observedAtMs ||
    current.unreadRevision !== unreadRevision
  )
    return;
  observations.delete(source);
  if (!observations.size) codexNativeUsageLimitTurns.delete(threadId);
};

const codexNativeUsageLimitHasCurrentHeadCoverage = (
  scan,
  threadId,
  heads,
  allowListingAbsence = true,
) =>
  scan.sources.every((source) => {
    if (heads?.has(source)) return true;
    if (!allowListingAbsence) return false;
    // A cached or resumed listing cannot establish that this client still
    // lacks the thread. Only a current listing can excuse a missing head.
    const listings = scan.freshListings.get(source);
    return (
      listings &&
      !scan.threadSources.get(threadId)?.has(source) &&
      !listings.loaded.has(threadId) &&
      !listings.persisted.has(threadId)
    );
  });

const codexNativeUsageLimitUnreadyTurns = (scan, proxyTurnsByThread, now) => {
  const unreadyTurns = [];
  for (const [threadId, { heads, nativeCandidate }] of scan.unreadyHeads) {
    if (
      scan.invalidatedThreads.has(threadId) ||
      !codexNativeUsageLimitHasCurrentHeadCoverage(scan, threadId, heads)
    )
      continue;
    const first = heads.values().next().value;
    const { turnId, blocker, model, modelProvider, userAction } = first;
    let readAtMs = first.metadataReadAtMs;
    let agreed = true;
    for (const [source, head] of heads) {
      if (
        head.turnId !== turnId ||
        head.blocker !== blocker ||
        head.model !== model ||
        head.modelProvider !== modelProvider ||
        !codexNativeUsageLimitSameAction(head.userAction, userAction) ||
        !codexNativeUsageLimitActionIsCurrent(threadId, head.userAction) ||
        !codexNativeUsageLimitSourceIsCurrent(source) ||
        now < head.readAtMs
      ) {
        agreed = false;
        break;
      }
      readAtMs = Math.min(readAtMs, head.metadataReadAtMs);
    }
    if (!agreed || now - readAtMs > codexNativeUsageLimitPendingFreshnessMs)
      continue;
    const hadNativeCandidate =
      !proxyTurnsByThread.has(threadId) &&
      nativeCandidate?.turnId === turnId &&
      nativeCandidate.model === model &&
      nativeCandidate.modelProvider === modelProvider &&
      nativeCandidate.observedAtMs <= readAtMs &&
      codexNativeUsageLimitSameAction(nativeCandidate.userAction, userAction);
    const actionAtMs = Math.max(
      userAction.localAtMs ?? 0,
      userAction.persistedAtMs ?? 0,
    );
    const hadExactProxy =
      model &&
      proxyTurnsByThread
        .get(threadId)
        ?.some(
          (proxy) =>
            proxy.turnId === turnId &&
            proxy.observedAtMs <= readAtMs &&
            actionAtMs <= proxy.observedAtMs &&
            scan.proxyTurnsByThread
              .get(threadId)
              ?.some(
                (scanned) =>
                  scanned.turnId === turnId &&
                  scanned.observedAtMs === proxy.observedAtMs,
              ),
        );
    if (hadNativeCandidate || hadExactProxy)
      unreadyTurns.push({ threadId, turnId, readAtMs });
  }
  return unreadyTurns;
};

const codexNativeUsageLimitProxyEvidence = (
  scan,
  proxyTurnsByThread,
  now,
  { complete, allowListingAbsence = true },
  readMarkers,
) => {
  const staleProxyTurns = [];
  const completedProxyTurns = [];
  const unlistedProxyTurns = [];
  const mainChatProxyTurns = [];
  for (const [threadId, proxyTurns] of proxyTurnsByThread) {
    const scannedProxyTurns = scan.proxyTurnsByThread.get(threadId);
    const heads = scan.proxyHeads.get(threadId);
    if (!scannedProxyTurns) continue;
    const first = heads?.values().next().value;
    let earliestReadAtMs = first?.readAtMs ?? Infinity;
    let agreed = true;
    let allSettledCompleted = true;
    let recoverableModel = first?.recoverableModel;
    for (const [source, head] of heads ?? []) {
      if (
        head.turnId !== first.turnId ||
        now < head.readAtMs ||
        now - head.readAtMs > codexNativeUsageLimitPendingFreshnessMs ||
        !codexNativeUsageLimitSourceIsCurrent(source) ||
        !codexNativeUsageLimitActionIsCurrent(threadId, head.userAction)
      ) {
        agreed = false;
        break;
      }
      earliestReadAtMs = Math.min(earliestReadAtMs, head.readAtMs);
      allSettledCompleted &&= head.settledCompleted;
      if (
        head.recoverableModel !== recoverableModel ||
        head.modelProvider !== first.modelProvider
      )
        recoverableModel = null;
    }
    if (!agreed) continue;
    const completionVerified =
      complete &&
      allSettledCompleted &&
      codexNativeUsageLimitHasCurrentHeadCoverage(
        scan,
        threadId,
        heads,
        allowListingAbsence,
      );
    const ownerActionAtMs = Math.max(
      first?.userAction.localAtMs ?? 0,
      first?.userAction.persistedAtMs ?? 0,
    );
    for (const proxy of proxyTurns) {
      // The request timestamp can predate the read even when the failure was
      // recorded later. Limit this scan to tickets it received at startup.
      if (
        proxy.observedAtMs > earliestReadAtMs ||
        !scannedProxyTurns.some(
          (scanned) =>
            scanned.turnId === proxy.turnId &&
            scanned.observedAtMs === proxy.observedAtMs,
        )
      )
        continue;
      if (!first) {
        if (completionVerified) unlistedProxyTurns.push(proxy);
        continue;
      }
      if (
        proxy.turnId !== first.turnId ||
        ownerActionAtMs > proxy.observedAtMs
      ) {
        staleProxyTurns.push(proxy);
      } else if (completionVerified) {
        completedProxyTurns.push(proxy);
      } else if (
        recoverableModel &&
        !scan.invalidatedThreads.has(threadId) &&
        !scan.excludedThreads.has(threadId)
      ) {
        const markers = readMarkers();
        if (markers && !Object.hasOwn(markers, `${threadId}:${proxy.turnId}`))
          mainChatProxyTurns.push({ ...proxy, model: recoverableModel });
      }
    }
  }
  return {
    staleProxyTurns,
    completedProxyTurns,
    unlistedProxyTurns,
    mainChatProxyTurns,
  };
};

const scanCodexNativeUsageLimitCandidates = async (scan) => {
  const { sources, previousScan } = scan;
  scan.previousScan = null;
  try {
    const acknowledgements = new Map(codexNativeUsageLimitAcknowledgements);
    const loadedBySource = new Map();
    const persistedBySource = new Map();
    // Keep the source queue moving when one renderer's listing is slow. A
    // fixed Promise.all batch would hold every later source behind the
    // slowest member of the current batch, starving sessions on those sources
    // until the whole scan settles.
    let nextSourceIndex = 0;
    const readSource = async () => {
      while (codexNativeUsageLimitScanIsCurrent(scan)) {
        const sourceIndex = nextSourceIndex++;
        if (sourceIndex >= sources.length) return;
        const source = sources[sourceIndex];
        const [loaded, persisted] = await Promise.all([
          codexNativeUsageLimitReadLoaded(scan, source).catch(() => {
            codexNativeUsageLimitResetPagination(
              scan,
              codexNativeUsageLimitLoadedPagination.get(source),
            );
            return null;
          }),
          codexNativeUsageLimitReadPersisted(scan, source).catch(() => {
            codexNativeUsageLimitResetPagination(
              scan,
              codexNativeUsageLimitPersistedPagination.get(source),
            );
            return null;
          }),
        ]);
        loadedBySource.set(source, loaded);
        persistedBySource.set(source, persisted);
      }
    };
    await Promise.all(
      Array.from(
        {
          length: Math.min(
            codexNativeUsageLimitConcurrentReads,
            sources.length,
          ),
        },
        readSource,
      ),
    );
    if (!codexNativeUsageLimitScanIsCurrent(scan)) return false;
    const threadSources = new Map();
    const freshListings = new Map();
    let allThreadsRead = true;
    let listingReadFailed = false;
    for (const source of sources) {
      const loaded = loadedBySource.get(source);
      const persisted = persistedBySource.get(source);
      if (!loaded || !persisted || loaded.readFailed || persisted.readFailed)
        listingReadFailed = true;
      if (!loaded && !persisted) {
        allThreadsRead = false;
        continue;
      }
      if (!loaded?.complete || !persisted?.complete) allThreadsRead = false;
      if (loaded?.fresh && persisted?.fresh)
        freshListings.set(source, {
          loaded: loaded.threads,
          persisted: persisted.threads,
        });
      const discovered = new Set(loaded?.threads ?? []);
      for (const threadId of loaded?.candidateThreads ?? [])
        discovered.add(threadId);
      // Check fresh unread receipts and previously verified candidates seen
      // on earlier pages. Their membership can guide a recheck, but a
      // persisted-only candidate still needs current unread evidence.
      for (const threadId of persisted?.readStates.keys() ?? [])
        discovered.add(threadId);
      for (const threadId of persisted?.candidateThreads ?? []) {
        if (
          persisted.threads.has(threadId) &&
          (!loaded?.complete ||
            loaded.threads.has(threadId) ||
            (persisted.resumedFromCursor &&
              !persisted.rereadThreads?.has(threadId)))
        )
          discovered.add(threadId);
      }
      for (const threadId of discovered) {
        // Loaded thread IDs alone cannot identify an app-server connection.
        if (!threadSources.has(threadId))
          threadSources.set(threadId, new Set());
        threadSources.get(threadId).add(source);
      }
      // A source can retire an old candidate only when its counterpart also
      // completed a verified enumeration. A failed or capped counterpart has
      // not established that the row is absent.
      if (loaded?.complete && persisted?.complete) {
        for (const threadId of loaded.retiredCandidateThreads ?? []) {
          if (persisted.threads.has(threadId)) continue;
          const observations = codexNativeUsageLimitTurns.get(threadId);
          observations?.delete(source);
          if (observations && !observations.size)
            codexNativeUsageLimitTurns.delete(threadId);
        }
        for (const threadId of persisted.retiredCandidateThreads ?? []) {
          if (loaded.threads.has(threadId)) continue;
          const observations = codexNativeUsageLimitTurns.get(threadId);
          observations?.delete(source);
          if (observations && !observations.size)
            codexNativeUsageLimitTurns.delete(threadId);
        }
      }
    }
    scan.threadSources = threadSources;
    scan.freshListings = freshListings;
    const allSourcesListed = allThreadsRead;
    scan.listingReadFailed = listingReadFailed;
    scan.moreListingPages = !allSourcesListed && !listingReadFailed;
    const now = Date.now();
    for (const [threadId, observations] of codexNativeUsageLimitTurns) {
      for (const [source, previous] of observations) {
        const loaded = loadedBySource.get(source);
        const unlistedAge = now - (previous.unlistedAtMs ?? now);
        if (
          !codexNativeUsageLimitSourceIsCurrent(source) ||
          unlistedAge < 0 ||
          unlistedAge > codexNativeUsageLimitUnlistedGraceMs
        ) {
          observations.delete(source);
        } else if (
          loaded?.threads &&
          !loaded.threads.has(threadId) &&
          !threadSources.get(threadId)?.has(source)
        ) {
          // Keep running proof briefly for a thread absent from both lists.
          // A thread listed for recheck is reconciled by its exact read.
          const proof =
            previous.runningProof !== false &&
            keepCodexNativeUsageLimitRunningProof(previous);
          if (proof)
            observations.set(source, {
              ...proof,
              unlistedAtMs: previous.unlistedAtMs ?? now,
            });
          else observations.delete(source);
        } else if (
          threadSources.has(threadId) &&
          (loaded || previous.unlistedAtMs == null)
        ) {
          // Keep reading an already observed turn through its exact client.
          threadSources.get(threadId).add(source);
        } else if (previous.unlistedAtMs == null) {
          const proof = keepCodexNativeUsageLimitRunningProof(previous);
          if (proof) observations.set(source, proof);
          else observations.delete(source);
        }
      }
      if (!observations.size) codexNativeUsageLimitTurns.delete(threadId);
    }
    // A start acknowledged during pagination may first appear on the next pass.
    for (const [threadId, acknowledgement] of acknowledgements) {
      if (
        codexNativeUsageLimitAcknowledgements.get(threadId) !== acknowledgement
      )
        continue;
      if (
        !codexNativeUsageLimitAcknowledgementIsCurrent(
          threadId,
          acknowledgement,
          now,
        )
      )
        codexNativeUsageLimitAcknowledgements.delete(threadId);
      else {
        if (!threadSources.has(threadId))
          threadSources.set(threadId, new Set());
        threadSources.get(threadId).add(acknowledgement.source);
      }
    }
    // A window that already finished this sweep only needs to recheck
    // tracked turns, new membership, and newly available unread receipts.
    const discovered = Array.from(threadSources);
    const loaded = previousScan
      ? discovered.filter(([threadId, clients]) => {
          const previous = previousScan.threadSources.get(threadId);
          const needsRead =
            !previous ||
            previous.size !== clients.size ||
            previousScan.invalidatedThreads.has(threadId) ||
            scan.proxyTurnsByThread.has(threadId) ||
            codexNativeUsageLimitTurns.has(threadId) ||
            codexNativeUsageLimitAcknowledgements.has(threadId) ||
            [...clients].some(
              (source) =>
                !previous.has(source) ||
                persistedBySource.get(source)?.readStates.has(threadId),
            );
          if (!needsRead && previousScan.excludedThreads.has(threadId))
            scan.excludedThreads.add(threadId);
          return needsRead;
        })
      : discovered;
    scan.pendingSharedThreads = new Set(
      loaded.filter(([, sources]) => sources.size > 1).map(([id]) => id),
    );
    let nextThread = 0;
    await Promise.all(
      Array.from(
        {
          length: Math.min(loaded.length, codexNativeUsageLimitConcurrentReads),
        },
        async () => {
          while (
            nextThread < loaded.length &&
            codexNativeUsageLimitScanIsCurrent(scan)
          ) {
            const [threadId, listedSources] = loaded[nextThread++];
            const previous = codexNativeUsageLimitTurns.get(threadId);
            const acknowledgement =
              codexNativeUsageLimitAcknowledgements.get(threadId);
            if (
              acknowledgement &&
              codexNativeUsageLimitSourceIsCurrent(acknowledgement.source)
            )
              listedSources.add(acknowledgement.source);
            if (listedSources.size > 1) scan.pendingSharedThreads.add(threadId);
            const observations = new Map();
            let previouslyCountedSourceUnloaded = false;
            for (const [source, turn] of previous ?? []) {
              if (turn.unlistedAtMs != null && !listedSources.has(source))
                observations.set(source, turn);
            }
            const idlePeers = listedSources.size > 1 ? new Map() : null;
            // Verify the latest turn on every client that listed this thread.
            // Cached observations and acknowledgements cannot verify listing.
            const hasProxyTurn = scan.proxyTurnsByThread.has(threadId);
            // Prior proof identifies the turn to recheck. The published scan
            // applies current continuation markers once across all candidates.
            const nativeCandidate = codexNativeUsageLimitStoredBindingForThread(
              threadId,
              now,
            )?.candidate;
            const turnHeads =
              (hasProxyTurn || nativeCandidate) &&
              allSourcesListed &&
              [...listedSources].every((source) =>
                loadedBySource.get(source)?.threads?.has(threadId),
              )
                ? new Map()
                : null;
            const observe = async (source, read) => {
              const turn = await read.catch(() => {
                allThreadsRead = false;
                return (
                  keepCodexNativeUsageLimitRunningProof(
                    previous?.get(source),
                  ) ??
                  (listedSources.size > 1 ? { source, readFailed: true } : null)
                );
              });
              if (turn) observations.set(source, turn);
            };
            for (const source of listedSources) {
              const prior = previous?.get(source);
              const persisted = persistedBySource.get(source);
              const candidateCarriedFromPersistedScan =
                persisted?.resumedFromCursor === true &&
                persisted.candidateThreads?.has(threadId) === true &&
                persisted.rereadThreads?.has(threadId) !== true;
              await observe(
                source,
                codexNativeUsageLimitReadTurn(
                  scan,
                  source,
                  threadId,
                  prior,
                  idlePeers,
                  turnHeads,
                  persisted?.readStates.get(threadId),
                  candidateCarriedFromPersistedScan,
                  prior?.observedAtMs
                    ? () => {
                        previouslyCountedSourceUnloaded = true;
                      }
                    : null,
                ),
              );
              if (!codexNativeUsageLimitScanIsCurrent(scan)) return;
            }
            // Read the latest turn from an idle peer only when it can affect
            // a candidate. Reuse its metadata from this scan.
            if (
              idlePeers?.size &&
              ([...observations.values()].some((turn) => turn.observedAtMs) ||
                (nativeCandidate &&
                  turnHeads &&
                  [...turnHeads.values()].some((head) => head.blocker)))
            ) {
              for (const [source, readLatestTurn] of idlePeers) {
                await observe(source, readLatestTurn());
                if (!codexNativeUsageLimitScanIsCurrent(scan)) return;
              }
            }
            if (
              ![...observations.values()].some((turn) => turn.observedAtMs) &&
              (previouslyCountedSourceUnloaded ||
                (previous &&
                  [...observations].some(([source, turn]) => {
                    const prior = previous.get(source);
                    return (
                      prior?.observedAtMs &&
                      !turn.readFailed &&
                      ((turn.runningProof === false &&
                        !turn.settledUsageLimit) ||
                        (turn.userAction && turn.turnId !== prior.turnId))
                    );
                  })))
            ) {
              // A verified change to a previously counted failure must reach
              // the guardian even if another thread makes this scan partial.
              scan.invalidatedThreads.add(threadId);
            }
            if (
              !Array.from(observations.values()).some(
                (turn) =>
                  !turn.readFailed &&
                  (turn.runningProof !== false || turn.observedAtMs),
              )
            ) {
              // Once no source has running proof, an old terminal read has
              // nothing to contradict. Resume metadata-only polling.
              for (const [source, turn] of observations) {
                if (turn.runningProof === false) observations.delete(source);
              }
            }
            // Reconcile a thread's clients together so a faster response
            // cannot briefly publish a conflicting candidate.
            if (observations.size)
              codexNativeUsageLimitTurns.set(threadId, observations);
            else codexNativeUsageLimitTurns.delete(threadId);
            if (turnHeads?.size === listedSources.size) {
              if (hasProxyTurn) scan.proxyHeads.set(threadId, turnHeads);
              if (turnHeads.values().next().value.blocker)
                scan.unreadyHeads.set(threadId, {
                  heads: turnHeads,
                  nativeCandidate,
                });
            }
            scan.pendingSharedThreads.delete(threadId);
            scan.sharedThreadWaiters.get(threadId)?.settle(true);
          }
        },
      ),
    );
    if (!codexNativeUsageLimitScanIsCurrent(scan)) return false;
    for (const source of sources) {
      for (const pagination of [
        codexNativeUsageLimitLoadedPagination.get(source),
        codexNativeUsageLimitPersistedPagination.get(source),
      ]) {
        if (!pagination) continue;
        // A multi-poll listing can finish before another listing. Keep its
        // membership within the current sweep, which can span renderers.
        // Restart completed listings after a listing error so a failed peer
        // cannot freeze discovery on healthy clients.
        if (
          (scan.sharedScanId === null && allSourcesListed) ||
          listingReadFailed
        )
          pagination.completed = null;
        if (pagination.cursor === null) continue;
        for (const [threadId, observations] of codexNativeUsageLimitTurns) {
          if (observations.get(source)?.observedAtMs)
            pagination.cycleCandidates.add(threadId);
        }
      }
    }
    return (
      allThreadsRead &&
      ![...codexNativeUsageLimitAcknowledgements].some(
        ([threadId, acknowledgement]) =>
          codexNativeUsageLimitAcknowledgementIsCurrent(
            threadId,
            acknowledgement,
            Date.now(),
          ),
      )
    );
  } catch {
    scan.listingReadFailed = true;
    if (codexNativeUsageLimitScanIsCurrent(scan)) {
      for (const [threadId, observations] of codexNativeUsageLimitTurns) {
        for (const [source, previous] of observations) {
          const proof = keepCodexNativeUsageLimitRunningProof(previous);
          if (proof) observations.set(source, proof);
          else observations.delete(source);
        }
        if (!observations.size) codexNativeUsageLimitTurns.delete(threadId);
      }
    }
    return false;
  } finally {
    for (const waiter of scan.sharedThreadWaiters.values())
      waiter.settle(false);
  }
};

const codexNativeUsageLimitRecheckInputs = (proxyTurnsByThread) => {
  if (
    codexNativeUsageLimitAcknowledgements.size ||
    !codexContinuationActionDocumentReady ||
    codexContinuationActionPersistenceIsUncertain()
  )
    return null;
  try {
    const actionDocument = localStorage.getItem(continuationActionStorageKey);
    const localActions = readCodexContinuationLocalActionProjection(true);
    if (typeof actionDocument !== "string") return null;
    return {
      actionDocument,
      localActions,
      acknowledgementRevision: codexNativeUsageLimitAcknowledgementRevision,
      // The scan can add threads to its input map while reads are pending.
      proxyTurnsByThread: new Map(proxyTurnsByThread),
    };
  } catch {
    return null;
  }
};

const codexNativeUsageLimitSameRecheckInputs = (previous, current) =>
  previous &&
  current &&
  previous.actionDocument === current.actionDocument &&
  previous.localActions === current.localActions &&
  previous.acknowledgementRevision === current.acknowledgementRevision &&
  previous.proxyTurnsByThread.size === current.proxyTurnsByThread.size &&
  [...previous.proxyTurnsByThread].every(([threadId, previousTurns]) => {
    const turns = current.proxyTurnsByThread.get(threadId);
    return (
      turns?.length === previousTurns.length &&
      previousTurns.every(
        (turn, index) =>
          turn.turnId === turns[index].turnId &&
          turn.observedAtMs === turns[index].observedAtMs,
      )
    );
  });

const codexNativeUsageLimitProjectScan = (scan, now, readMarkers) => {
  const candidates = [];
  const conflictingThreadIds = [];
  const threadIds =
    scan.threadSources?.keys() ?? codexNativeUsageLimitTurns.keys();
  for (const threadId of threadIds) {
    const binding = codexNativeUsageLimitBindingForThread(
      threadId,
      now,
      readMarkers,
    );
    if (
      binding?.conflicting ||
      scan.invalidatedThreads.has(threadId) ||
      scan.excludedThreads.has(threadId)
    )
      conflictingThreadIds.push(threadId);
    else if (binding?.candidate)
      candidates.push(projectCodexNativeUsageLimitCandidate(binding.candidate));
  }
  return { candidates, conflictingThreadIds };
};

state.collectCodexNativeUsageLimitCandidates = async (
  proxyTurns = [],
  sharedScanId = codexNativeUsageLimitSharedScanId,
) => {
  if (
    codexNativeUsageLimitScan &&
    (!codexNativeUsageLimitScanIsCurrent(codexNativeUsageLimitScan) ||
      !codexNativeUsageLimitScan.sources.every(
        codexNativeUsageLimitSourceIsCurrent,
      ))
  ) {
    codexNativeUsageLimitScan.superseded = true;
    codexNativeUsageLimitScan = null;
    return null;
  }
  if (sharedScanId !== codexNativeUsageLimitSharedScanId) {
    codexNativeUsageLimitSharedScanId = sharedScanId;
    if (codexNativeUsageLimitScan) {
      codexNativeUsageLimitScan.superseded = true;
      codexNativeUsageLimitScan = null;
    }
  }
  const proxyTurnsByThread = new Map();
  let proxyTurnCount = 0;
  for (const proxyTurn of Array.isArray(proxyTurns) ? proxyTurns : []) {
    const threadId = codexOwnerRemoteId(
      codexContinuationOwnData(proxyTurn, "threadId"),
    );
    const turnId = codexOwnerRemoteId(
      codexContinuationOwnData(proxyTurn, "turnId"),
    );
    const observedAtMs = codexContinuationOwnData(proxyTurn, "observedAtMs");
    if (
      !threadId ||
      !turnId ||
      !Number.isSafeInteger(observedAtMs) ||
      observedAtMs <= 0
    )
      continue;
    if (!proxyTurnsByThread.has(threadId)) proxyTurnsByThread.set(threadId, []);
    proxyTurnsByThread.get(threadId).push({ threadId, turnId, observedAtMs });
    proxyTurnCount += 1;
  }
  let markers;
  const readMarkers = () => {
    if (markers === undefined) markers = readCodexNativeUsageLimitMarkers();
    return markers;
  };
  const previousScan = codexNativeUsageLimitScan;
  if (!previousScan || previousScan.reportedCompleteAtMs !== undefined) {
    const sources = codexNativeUsageLimitCurrentSources();
    if (!sources.length) return null;
    const now = Date.now();
    const age = now - previousScan?.reportedCompleteAtMs;
    const canReuse =
      sources.length === previousScan?.sources.length &&
      sources.every((source) => previousScan.sources.includes(source)) &&
      age >= 0 &&
      age <= codexNativeUsageLimitPendingFreshnessMs;
    if (
      canReuse &&
      !codexNativeUsageLimitTurns.size &&
      !codexNativeUsageLimitAcknowledgements.size &&
      !previousScan.invalidatedThreads.size
    ) {
      // Other windows may still be scanning. Keep completion when the only
      // remaining evidence is settled heads whose actions and ages still match.
      const { completedProxyTurns } = codexNativeUsageLimitProxyEvidence(
        previousScan,
        proxyTurnsByThread,
        now,
        { complete: true, allowListingAbsence: false },
        readMarkers,
      );
      if (completedProxyTurns.length === proxyTurnCount)
        return {
          candidates: [],
          complete: true,
          ...(previousScan.excludedThreads.size
            ? { conflictingThreadIds: [...previousScan.excludedThreads] }
            : {}),
          ...(proxyTurnCount ? { completedProxyTurns } : {}),
        };
    }
    const recheckInputs = canReuse
      ? codexNativeUsageLimitRecheckInputs(proxyTurnsByThread)
      : null;
    if (
      canReuse &&
      previousScan.recheckedCandidates &&
      !previousScan.unreadyHeads.size &&
      codexNativeUsageLimitSameRecheckInputs(
        previousScan.recheckInputs,
        recheckInputs,
      )
    ) {
      // Let the peer finish this sweep after one fresh head recheck. Reuse
      // only while the same exact candidates still pass their proof checks.
      const { candidates, conflictingThreadIds } =
        codexNativeUsageLimitProjectScan(previousScan, now, readMarkers);
      if (
        candidates.length === previousScan.recheckedCandidates.length &&
        candidates.every((candidate, index) => {
          const previous = previousScan.recheckedCandidates[index];
          return Object.keys(candidate).every(
            (key) => candidate[key] === previous[key],
          );
        })
      ) {
        const { staleProxyTurns, completedProxyTurns, mainChatProxyTurns } =
          codexNativeUsageLimitProxyEvidence(
            previousScan,
            proxyTurnsByThread,
            now,
            { complete: true, allowListingAbsence: false },
            readMarkers,
          );
        return {
          candidates,
          complete: true,
          ...(conflictingThreadIds.length ? { conflictingThreadIds } : {}),
          ...(staleProxyTurns.length ? { staleProxyTurns } : {}),
          ...(completedProxyTurns.length ? { completedProxyTurns } : {}),
          ...(mainChatProxyTurns.length ? { mainChatProxyTurns } : {}),
        };
      }
    }
    if (previousScan) previousScan.superseded = true;
    codexNativeUsageLimitScan = {
      sources,
      generation: state.runtimeGeneration,
      sharedScanId,
      threadSources: null,
      previousScan: canReuse ? previousScan : null,
      recheckInputs,
      sharedThreadWaiters: new Map(),
      invalidatedThreads: new Set(),
      excludedThreads: new Set(),
      proxyTurnsByThread,
      proxyHeads: new Map(),
      unreadyHeads: new Map(),
    };
  }
  const scan = codexNativeUsageLimitScan;
  // A proxy failure can be recorded after a native scan has started. Add
  // newly observed threads to the in-flight scan so they receive a head read.
  // Keep an already-sampled thread's original proxy binding until the next
  // scan. Replacing it here would mark a changed request as stale before the
  // native read that fenced the original binding has completed.
  for (const [threadId, turns] of proxyTurnsByThread) {
    if (!scan.proxyTurnsByThread.has(threadId))
      scan.proxyTurnsByThread.set(threadId, turns);
  }
  scan.finished ??= scanCodexNativeUsageLimitCandidates(scan);
  let timer;
  try {
    const completed = await Promise.race([
      scan.finished,
      new Promise((resolve) => {
        timer = setTimeout(
          () => resolve(null),
          codexNativeUsageLimitBridgeWaitMs,
        );
      }),
    ]);
    if (
      scan.superseded ||
      !scan.sources.every(codexNativeUsageLimitSourceIsCurrent)
    ) {
      if (codexNativeUsageLimitScan === scan) codexNativeUsageLimitScan = null;
      return null;
    }
    // If a client appeared during the scan, its loaded threads are sampled on
    // the next pass. Preserve independently confirmed candidates in the meantime.
    const sameSources =
      codexNativeUsageLimitCurrentSources().length === scan.sources.length;
    const complete = completed === true && sameSources;
    const now = Date.now();
    if (completed !== null && codexNativeUsageLimitScan === scan) {
      if (complete && sharedScanId !== null) scan.reportedCompleteAtMs = now;
      else codexNativeUsageLimitScan = null;
    }
    // Keep recent evidence while the scan is pending. The next complete scan
    // replaces it, and continuation re-reads the exact turn before sending.
    const { candidates, conflictingThreadIds } =
      codexNativeUsageLimitProjectScan(scan, now, readMarkers);
    if (
      complete &&
      candidates.length &&
      scan.recheckInputs &&
      codexNativeUsageLimitSameRecheckInputs(
        scan.recheckInputs,
        codexNativeUsageLimitRecheckInputs(proxyTurnsByThread),
      )
    )
      scan.recheckedCandidates = candidates;
    const scanInProgress =
      sharedScanId !== null &&
      sameSources &&
      !complete &&
      !scan.listingReadFailed &&
      (completed === null || scan.moreListingPages);
    const {
      staleProxyTurns = [],
      completedProxyTurns = [],
      unlistedProxyTurns = [],
      mainChatProxyTurns = [],
    } = sameSources
      ? codexNativeUsageLimitProxyEvidence(
          scan,
          proxyTurnsByThread,
          now,
          { complete },
          readMarkers,
        )
      : {};
    const unreadyTurns = sameSources
      ? codexNativeUsageLimitUnreadyTurns(scan, proxyTurnsByThread, now)
      : [];
    return {
      candidates,
      complete,
      ...(scanInProgress ? { scanInProgress: true } : {}),
      ...(conflictingThreadIds.length ? { conflictingThreadIds } : {}),
      ...(staleProxyTurns.length ? { staleProxyTurns } : {}),
      ...(completedProxyTurns.length ? { completedProxyTurns } : {}),
      ...(unlistedProxyTurns.length ? { unlistedProxyTurns } : {}),
      ...(mainChatProxyTurns.length ? { mainChatProxyTurns } : {}),
      ...(unreadyTurns.length ? { unreadyTurns } : {}),
    };
  } finally {
    clearTimeout(timer);
  }
};
