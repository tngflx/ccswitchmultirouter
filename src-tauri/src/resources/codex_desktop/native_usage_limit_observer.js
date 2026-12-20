// Runnable recoveries need evidence of failure. An interrupted head can also
// be reported for the user to retry with Codex's own control.
const codexNativeUsageLimitPageSize = 32;
const codexNativeUsageLimitMaxDiscoveryPages = 8;
const codexNativeUsageLimitConcurrentReads = 8;
const codexNativeUsageLimitColdHeadBudget = codexNativeUsageLimitPageSize;
const codexNativeSavedProbeLimit = 16;
const codexNativeSilentRecheckLimit = 4;
const codexNativeSilentRecheckIntervalMs = 2000;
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
const codexNativeInterruptedReceipts = new Map();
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
  const source = {
    client,
    request,
    generation: state.runtimeGeneration,
    inspectedIdleHeads: new Map(),
    dismissedUnreadTurns: new Map(),
  };
  codexNativeUsageLimitSources.set(client, source);
  return source;
};
const codexNativeUsageLimitCurrentSources = () =>
  codexContinuationLocalClients()
    .map(codexNativeUsageLimitSourceForClient)
    .filter(codexNativeUsageLimitSourceIsCurrent);

// Desktop omits nextCursor on terminal loaded-session pages, including a
// terminal page that fills the requested limit.
const readCodexLoadedThreadPage = (response) => ({
  ...codexOwnerRemoteReadPage(response, "data", codexNativeUsageLimitPageSize, {
    allowMissingCursor: true,
  }),
  nextCursor: codexContinuationPageCursor(response, true),
});

const codexShutdownMaxRecoveryThreads = 256;
const codexShutdownSourceIds = new WeakMap();
let codexShutdownRendererId = null;
let codexShutdownNextSourceId = 0;
let codexShutdownPreviousSignature = null;
let codexShutdownRevision = 0;

const codexShutdownThreadStatus = (thread) => {
  const rawStatus = codexContinuationOwnData(thread, "status");
  const status = codexContinuationThreadStatusType(rawStatus);
  const pending = codexOwnerContinuationPendingState(thread);
  if (
    !["active", "idle", "systemError", "notLoaded"].includes(status) ||
    pending === "unknown"
  )
    throw new Error("Codex shutdown thread activity is unknown");
  return [status, pending];
};

const readCodexShutdownLoadedThreads = async (source, ensureCurrent) => {
  const threads = new Set();
  const cursors = new Set();
  let cursor = null;
  for (let i = 0; i < codexNativeUsageLimitMaxDiscoveryPages; i += 1) {
    ensureCurrent(source.request);
    const { response, request } = await readOwnedCodexContinuationRequest(
      source.client,
      "thread/loaded/list",
      { cursor, limit: codexNativeUsageLimitPageSize },
    );
    ensureCurrent(request);
    const { values, length, nextCursor } = readCodexLoadedThreadPage(response);
    for (let row = 0; row < length; row += 1) {
      const threadId = codexOwnerRemoteId(
        codexContinuationOwnData(values, String(row)),
      );
      if (!threadId || threads.has(threadId))
        throw new Error("Codex shutdown thread inventory changed");
      threads.add(threadId);
    }
    cursor = nextCursor;
    if (cursor === null) return threads;
    if (cursors.has(cursor)) break;
    cursors.add(cursor);
  }
  throw new Error("Codex shutdown inventory exceeded the read budget");
};

const codexShutdownHasPendingJob = () =>
  Object.values(state.codexContinuationJobs).some(
    (job) =>
      codexContinuationOwnData(job, "runtimeGeneration") ===
        state.runtimeGeneration &&
      codexContinuationOwnData(job, "status") !== "completed",
  );

state.collectCodexShutdownActivity = async (input) => {
  const recoveryThreadIds = Array.isArray(input)
    ? input
    : codexContinuationOwnData(input, "recoveryThreadIds");
  const handoffToken = Array.isArray(input)
    ? undefined
    : codexContinuationOwnData(input, "handoffToken");
  let reserved = false;
  let verified = false;
  const latestHeads = new Map();
  let active = false;
  let pendingWork = false;
  let observedThreads = 0;
  let allThreadsTerminal = false;
  let terminalFailures = 0;
  const incomplete = () => ({
    complete: false,
    active,
    allThreadsTerminal: false,
    pendingWork: active || pendingWork,
    observedThreads: 0,
    terminalFailures: 0,
    latestHeads: [],
    revision: "",
  });
  const sources = codexNativeUsageLimitCurrentSources();
  const generation = state.runtimeGeneration;
  const acknowledgementRevision = codexNativeUsageLimitAcknowledgementRevision;
  const mutationRevision = codexShutdownAdmission.mutationRevision;
  let expired = false;
  let timer;

  const ensureCurrent = () => {
    const clients = state.appServerClients;
    const current = codexNativeUsageLimitCurrentSources();
    if (
      expired ||
      generation !== state.runtimeGeneration ||
      acknowledgementRevision !==
        codexNativeUsageLimitAcknowledgementRevision ||
      mutationRevision !== codexShutdownAdmission.mutationRevision ||
      codexShutdownAdmission.mutationsInFlight !== 0 ||
      (reserved &&
        (!codexShutdownHandoffIsActive() ||
          codexShutdownAdmission.lease.token !== handoffToken)) ||
      !continuationInstallationIsCurrent() ||
      state.scopedAppServerScopeScanComplete === false ||
      !Array.isArray(clients) ||
      clients.some(
        (client) =>
          codexContinuationOwnData(client, "hostId") !== "local" ||
          !sources.some((source) => source.client === client),
      ) ||
      current.length !== sources.length ||
      !sources.every((source) => current.includes(source))
    )
      throw new Error("Codex shutdown request source changed");
  };

  const readSource = async (source) => {
    const ensureSource = (request) => {
      ensureCurrent();
      if (request !== source.request)
        throw new Error("Codex shutdown request hook changed");
    };
    const readLoadedThreads = () =>
      readCodexShutdownLoadedThreads(source, ensureSource);
    const loaded = await readLoadedThreads();
    let sourceAllThreadsTerminal = loaded.size > 0;
    let sourceTerminalFailures = 0;
    let sourcePendingWork = false;
    const references = new Set(recoveryThreadIds);
    const ids = [...new Set([...loaded, ...references])].sort();
    const heads = [];
    for (let i = 0; i < ids.length; i += codexNativeUsageLimitConcurrentReads) {
      const batch = ids.slice(i, i + codexNativeUsageLimitConcurrentReads);
      heads.push(
        ...(await Promise.all(
          batch.map(async (threadId) => {
            const isRecoveryReference = references.has(threadId);
            const { thread } = await readBoundedCodexContinuationThread(
              source.client,
              threadId,
              (request = source.request) => ensureSource(request),
              isRecoveryReference,
            );
            const [status, pending] = codexShutdownThreadStatus(thread);
            const head = thread.turns[0];
            const turnId =
              head && codexOwnerRemoteId(codexContinuationOwnData(head, "id"));
            const turnStatus =
              head &&
              codexContinuationTurnStatus(
                codexContinuationOwnData(head, "status"),
              );
            const working =
              status === "active" ||
              pending === "blocked" ||
              turnStatus === "inProgress";
            active ||= working;
            sourcePendingWork ||= working;
            const terminal =
              status !== "active" &&
              pending === "clear" &&
              ["completed", "interrupted", "failed"].includes(turnStatus);
            if (terminal && turnStatus !== "completed")
              sourceTerminalFailures += 1;
            if (loaded.has(threadId)) {
              sourceAllThreadsTerminal &&= terminal;
            }
            if (
              (isRecoveryReference && !head) ||
              (head &&
                (!turnId ||
                  ![
                    "completed",
                    "interrupted",
                    "failed",
                    "inProgress",
                  ].includes(turnStatus))) ||
              (!working &&
                status === "systemError" &&
                !["failed", "interrupted"].includes(turnStatus)) ||
              (loaded.has(threadId) && status === "notLoaded")
            )
              throw new Error("Codex shutdown latest turn is unavailable");
            if (!working) {
              const confirmed = await readExactCodexContinuationThread(
                source.client,
                threadId,
                false,
              );
              ensureSource(confirmed.request);
              const [currentStatus, currentPending] = codexShutdownThreadStatus(
                confirmed.thread,
              );
              active ||=
                currentStatus === "active" || currentPending === "blocked";
              sourcePendingWork ||=
                currentStatus === "active" || currentPending === "blocked";
              if (currentStatus !== status || currentPending !== pending)
                throw new Error("Codex shutdown thread activity changed");
            }
            const blockingFailure =
              isRecoveryReference &&
              !working &&
              !!classifyCodexBlockingTurn(head, true);
            const latest = [
              turnId ?? null,
              turnStatus ?? null,
              blockingFailure,
            ];
            const prior = latestHeads.get(threadId);
            if (prior?.some((value, index) => value !== latest[index]))
              throw new Error(
                "Codex shutdown clients disagree on the latest turn",
              );
            latestHeads.set(threadId, latest);
            return [threadId, status, pending, ...latest];
          }),
        )),
      );
    }
    const confirmedLoaded = await readLoadedThreads();
    if (
      confirmedLoaded.size !== loaded.size ||
      [...loaded].some((threadId) => !confirmedLoaded.has(threadId))
    )
      throw new Error("Codex shutdown inventory changed during the read");
    if (!codexShutdownSourceIds.has(source))
      codexShutdownSourceIds.set(source, ++codexShutdownNextSourceId);
    return [
      codexShutdownSourceIds.get(source),
      [...loaded].sort(),
      heads,
      sourceAllThreadsTerminal,
      sourcePendingWork,
      sourceTerminalFailures,
    ];
  };

  try {
    if (handoffToken !== undefined) {
      reserved = reserveCodexShutdownHandoff(handoffToken);
      if (!reserved) return incomplete();
    }
    codexShutdownRendererId ??= createCodexUserActionId();
    if (
      !codexShutdownRendererId ||
      !sources.length ||
      sources.length > codexNativeUsageLimitConcurrentReads ||
      !Array.isArray(recoveryThreadIds) ||
      recoveryThreadIds.length > codexShutdownMaxRecoveryThreads ||
      Array.from(recoveryThreadIds).some(
        (threadId) => !codexOwnerRemoteId(threadId),
      )
    )
      return incomplete();
    ensureCurrent();
    const continuationPending = codexShutdownHasPendingJob();
    active ||= continuationPending;
    pendingWork ||= continuationPending;
    const sourceReports = await Promise.race([
      Promise.all(sources.map(readSource)),
      new Promise((resolve) => {
        timer = setTimeout(
          () => resolve(null),
          codexNativeUsageLimitBridgeWaitMs,
        );
      }),
    ]);
    if (!sourceReports) return incomplete();
    ensureCurrent();
    const continuationPendingAfterRead = codexShutdownHasPendingJob();
    active ||= continuationPendingAfterRead;
    pendingWork ||= continuationPendingAfterRead;
    const [firstSource] = sourceReports;
    if (!firstSource) return incomplete();
    const [
      ,
      firstLoaded,
      firstHeads,
      firstTerminal,
      firstSourcePending,
      firstFailures,
    ] = firstSource;
    if (
      sourceReports.some(
        ([, loaded, heads, terminal, sourcePending, failures]) =>
          JSON.stringify(loaded) !== JSON.stringify(firstLoaded) ||
          JSON.stringify(heads.map(([threadId]) => threadId).sort()) !==
            JSON.stringify(firstHeads.map(([threadId]) => threadId).sort()) ||
          terminal !== firstTerminal ||
          sourcePending !== firstSourcePending ||
          failures !== firstFailures,
      )
    )
      return incomplete();
    observedThreads = firstHeads.length;
    allThreadsTerminal = firstLoaded.length > 0 && firstTerminal;
    terminalFailures = firstFailures;
    pendingWork ||= firstSourcePending;
    const revisions = sourceReports;
    const signature = JSON.stringify([
      generation,
      acknowledgementRevision,
      mutationRevision,
      revisions.sort(),
    ]);
    if (signature !== codexShutdownPreviousSignature) {
      codexShutdownPreviousSignature = signature;
      codexShutdownRevision += 1;
    }
    verified = true;
    return {
      complete: true,
      active,
      allThreadsTerminal,
      pendingWork,
      observedThreads,
      terminalFailures,
      latestHeads: [...latestHeads].sort().map(([id, head]) => [id, ...head]),
      revision: `${codexShutdownRendererId}:${codexShutdownRevision}`,
      ...(reserved ? { handoffToken } : {}),
    };
  } catch {
    return incomplete();
  } finally {
    expired = true;
    clearTimeout(timer);
    if (reserved && !verified) state.releaseCodexShutdownHandoff(handoffToken);
  }
};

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

const codexNativeUsageLimitTurnFollowsUserAction = (
  userAction,
  turn,
  turnId,
) => {
  // An interrupt only belongs to an earlier turn when the new server start
  // can be strictly ordered after it. Other mutations always break the proof.
  if (
    [userAction.localMethod, userAction.persistedMethod].some(
      (method) =>
        method !== null &&
        method !== "turn/start" &&
        method !== "turn/interrupt",
    )
  )
    return false;
  const actionAtMs = Math.max(
    userAction.localAtMs ?? 0,
    userAction.persistedAtMs ?? 0,
  );
  return (
    !actionAtMs ||
    codexNativeUsageLimitTurnStartedAfter(turn, turnId, actionAtMs)
  );
};

const codexNativeUsageLimitTurnStartedAfter = (turn, turnId, actionAtMs) => {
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

const codexNativeUsageLimitHasPendingAcknowledgement = (threadId, now) => {
  const acknowledgement = codexNativeUsageLimitAcknowledgements.get(threadId);
  return (
    acknowledgement &&
    codexNativeUsageLimitAcknowledgementIsCurrent(
      threadId,
      acknowledgement,
      now,
    )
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
  pagination.unloadedThreads?.clear();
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
    const page = readCodexLoadedThreadPage(result.response);
    for (let row = 0; row < page.length; row += 1) {
      const threadId = codexOwnerRemoteId(
        codexContinuationOwnData(page.values, String(row)),
      );
      if (!threadId || seenThreads.has(threadId))
        throw new Error("Codex loaded-session binding is unavailable");
      seenThreads.add(threadId);
      threads.add(threadId);
    }
    const { nextCursor } = page;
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
      return {
        ...codexNativeUsageLimitCompleteListing(
          completeThreads,
          candidateThreads,
          !resumedFromCursor,
        ),
        finishedEnumeration: true,
      };
    }
    pagination.cursor = nextCursor;
    cursor = nextCursor;
  }
  return { threads, candidateThreads, complete: false };
};

const codexNativeUsageLimitUntimestampedHead = (thread, previous) =>
  codexContinuationOwnData(thread, "updatedAt") == null &&
  (!previous || previous.runningProof === false);

const codexNativeUsageLimitReadPersisted = async (scan, source) => {
  const pagination = codexNativeUsageLimitPaginationFor(
    codexNativeUsageLimitPersistedPagination,
    scan,
    source,
  );
  // A prior scan may have omitted timestamp-free rows from earlier pages.
  if (scan.includeColdHeads && pagination.includeColdHeads === false)
    codexNativeUsageLimitResetPagination(scan, pagination, true);
  pagination.includeColdHeads = scan.includeColdHeads;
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
      unloadedThreads: pagination.completed.unloadedThreads,
      resumedFromCursor: true,
    };
  const unloadedThreads = (pagination.unloadedThreads ??= new Map());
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
          sourceKinds: ["vscode", "appServer", "cli"],
          modelProviders: [],
        },
      );
    } catch (error) {
      if (error instanceof CodexContinuationReadUnavailable) {
        // Reset clears the accumulated map. Only keep rows validated in
        // this pass, never rows inherited from a previous cursor window.
        const partialUnloadedThreads = new Map();
        for (const threadId of rereadThreads) {
          const listed = unloadedThreads.get(threadId);
          if (listed) partialUnloadedThreads.set(threadId, listed);
        }
        codexNativeUsageLimitResetPagination(scan, pagination, true);
        return {
          threads: rereadThreads,
          rereadThreads,
          readStates,
          unloadedThreads: partialUnloadedThreads,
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
    const readStatesDescriptor = Object.getOwnPropertyDescriptor(
      result.response,
      "readStates",
    );
    const readStatesValue = readStatesDescriptor
      ? readStatesDescriptor.value
      : {};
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
      const revision = codexContinuationOwnData(receipt, "revision");
      const explicitlyRead = codexContinuationReadStateIsExplicitlyRead(
        receiptDescriptor,
        receipt,
      );
      // A saved row may have no timestamp and no unread anchor after
      // relaunch. A read receipt guides inspection, not recovery permission.
      const status = codexContinuationThreadStatusType(
        codexContinuationOwnData(thread, "status"),
      );
      const updatedAt = codexContinuationOwnData(thread, "updatedAt");
      const previous = codexNativeUsageLimitTurns.get(threadId)?.get(source);
      const untimestampedColdHead =
        scan.includeColdHeads &&
        (!receiptDescriptor || explicitlyRead) &&
        codexNativeUsageLimitUntimestampedHead(thread, previous);
      if (
        (status === "notLoaded" ||
          ((status === "idle" || status === "systemError") &&
            (untimestampedColdHead ||
              (Number.isSafeInteger(updatedAt) && updatedAt > 0)))) &&
        (untimestampedColdHead && status !== "notLoaded"
          ? codexUsageLimitThreadOwnership(thread) === "main"
          : codexUsageLimitThreadOwnership(thread) !== "excluded")
      ) {
        unloadedThreads.set(threadId, {
          status,
          updatedAt: Number.isSafeInteger(updatedAt) ? updatedAt : null,
          model: codexContinuationOwnData(thread, "model"),
          modelProvider: codexContinuationOwnData(thread, "modelProvider"),
          readRevision: explicitlyRead ? (revision ?? null) : undefined,
          pendingState: codexOwnerContinuationPendingState(thread),
        });
      }
      const anchor = codexContinuationOwnData(receipt, "firstUnread");
      const turnId = codexOwnerRemoteId(
        codexContinuationOwnData(anchor, "turnId"),
      );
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
      const completeUnloadedThreads = new Map(unloadedThreads);
      codexNativeUsageLimitResetPagination(scan, pagination);
      if (resumedFromCursor)
        pagination.completed = {
          scanId: scan.sharedScanId,
          threads: completeThreads,
          unloadedThreads: completeUnloadedThreads,
        };
      return {
        ...codexNativeUsageLimitCompleteListing(
          completeThreads,
          candidateThreads,
          !resumedFromCursor,
        ),
        rereadThreads,
        readStates,
        unloadedThreads: completeUnloadedThreads,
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
    unloadedThreads,
    candidateThreads,
    resumedFromCursor,
    complete: false,
  };
};

const codexNativeUsageLimitInspectionIsFresh = (scan, inspected, threadId) => {
  if (!inspected) return false;
  if (scan.probeIds.has(threadId) && inspected.scanId !== scan.sharedScanId)
    return false;
  const age = Date.now() - inspected.checkedAtMs;
  // Finish a paginated sweep before spending its budget on expired misses.
  return (
    age >= 0 &&
    (age < codexNativeUsageLimitPendingFreshnessMs ||
      (scan.sharedScanId !== null && inspected.scanId === scan.sharedScanId))
  );
};

const readCodexNativeUsageLimitInspectionActions = () => {
  if (
    !codexContinuationActionDocumentReady ||
    codexContinuationActionPersistenceIsUncertain()
  )
    return null;
  try {
    return {
      persisted: readCodexContinuationActionDocument().actions,
      local: codexContinuationActionOwnFields(
        readCodexContinuationLocalActionProjection(true),
      ),
    };
  } catch {
    return null;
  }
};

const codexNativeLoadableRecoveryIsFresh = (readAtMs, now) =>
  Number.isSafeInteger(readAtMs) &&
  readAtMs > 0 &&
  now >= readAtMs &&
  now - readAtMs <= codexNativeUsageLimitPendingFreshnessMs;

const codexNativeLoadableRecoverySourcesAgree = (known, current) =>
  known?.length === current.length &&
  current.every((source) => known.includes(source));

const codexNativeLoadableRecoveryHead = (
  turn,
  previous,
  kind,
  unloaded,
  sources,
) => {
  const prior = previous?.loadableRecovery;
  // The receipt binds the clicked turn. Each successful read extends its
  // verification while the exact binding, user action, and sources agree.
  const carryReceipt =
    prior?.kind === kind &&
    previous.observedAtMs &&
    previous.turnId === turn.turnId &&
    previous.model === turn.model &&
    previous.modelProvider === turn.modelProvider &&
    previous.unreadRevision === turn.unreadRevision &&
    previous.source === turn.source &&
    codexNativeUsageLimitSameAction(previous.userAction, turn.userAction) &&
    codexNativeLoadableRecoveryIsFresh(
      previous.verifiedAtMs,
      turn.verifiedAtMs,
    ) &&
    codexNativeLoadableRecoverySourcesAgree(
      previous.loadableRecoverySources,
      sources,
    );
  const actionAtMs = Math.max(
    turn.userAction.localAtMs ?? 0,
    turn.userAction.persistedAtMs ?? 0,
  );
  const issueReceipt =
    unloaded &&
    turn.verifiedAtMs > actionAtMs &&
    (!prior || turn.verifiedAtMs > prior.readAtMs);
  return {
    ...turn,
    loadableRecoveryKind: kind,
    ...(carryReceipt
      ? {
          loadableRecovery: prior,
          loadableRecoverySources: previous.loadableRecoverySources,
        }
      : issueReceipt
        ? { loadableRecovery: { kind, readAtMs: turn.verifiedAtMs } }
        : {}),
  };
};

const codexNativeUsageLimitReadTurn = async (
  scan,
  source,
  threadId,
  previous,
  idlePeers,
  coldProxyPeers,
  turnHeads,
  fallbackReadState,
  candidateCarriedFromPersistedScan,
  listedThread,
  listedAsLoaded,
  onUnloadedCandidate,
) => {
  const userAction = captureCodexOwnerUserActionEvidence(threadId);
  if (!userAction) throw new Error("Codex user-action evidence is unavailable");
  const reportPeerHead = scan.currentThreadHeads && listedAsLoaded;
  const savedTurnId = scan.savedProbes.get(threadId);
  const metadataReadAtMs =
    turnHeads || reportPeerHead || savedTurnId ? Date.now() : null;
  const {
    thread,
    request,
    unreadTurn,
    readStateOmitted,
    readStateIsExplicitlyRead,
  } = await readExactCodexContinuationThread(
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
  const rawStatus = codexContinuationOwnData(thread, "status");
  const status = codexContinuationThreadStatusType(rawStatus);
  const rawStatusType =
    rawStatus && typeof rawStatus === "object"
      ? codexContinuationOwnData(rawStatus, "type")
      : rawStatus;
  const isPausedStatus = rawStatusType === "paused";
  const readAcknowledgement = () => {
    const acknowledgement = codexNativeUsageLimitAcknowledgements.get(threadId);
    return acknowledgement?.source === source ? acknowledgement : null;
  };
  const ownership = codexUsageLimitThreadOwnership(thread);
  if (ownership !== "main") {
    if (!listedAsLoaded && listedThread) {
      source.inspectedIdleHeads.set(threadId, {
        persistedThread: listedThread,
        userAction,
        excluded: ownership === "excluded",
        checkedAtMs: Date.now(),
        scanId: scan.sharedScanId,
      });
    }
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
  // A chat can be evicted between listing and reading. The exact read
  // still permits reporting a saved head, never starting an unloaded turn.
  const persistedThread =
    !listedAsLoaded || (scan.includeColdHeads && status === "notLoaded")
      ? listedThread
      : undefined;
  const savedProbe = scan.savedProbes.has(threadId);
  const canReadSavedHead = Boolean(persistedThread) || savedProbe;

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
  const hasProxyTicket = turnHeads && scan.proxyTurnsByThread.has(threadId);
  const readLatestTurn = (inspectColdHead = false) =>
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
      reportPeerHead,
      readStateOmitted,
      readStateIsExplicitlyRead,
      fallbackReadState,
      candidateCarriedFromPersistedScan,
      canReadSavedHead,
      savedProbe,
      savedTurnId,
      inspectColdHead,
    });
  const needsProxyHead = hasProxyTicket && status !== "notLoaded";
  const settled = status === "idle" || status === "systemError";
  const needsKnownHead =
    (settled || (status === "notLoaded" && canReadSavedHead)) &&
    (unreadTurn || previous?.unreadRevision || previous?.observedAtMs);
  if (
    status !== "active" &&
    (priorObservation == null || priorObservation.runningProof === false) &&
    acknowledgedTurn == null &&
    !needsKnownHead &&
    !needsProxyHead
  ) {
    if (hasProxyTicket && status === "notLoaded")
      coldProxyPeers?.set(source, readLatestTurn);
    else idlePeers?.set(source, readLatestTurn);
    if (!settled && !(status === "notLoaded" && canReadSavedHead)) return null;
    const updatedAt = codexContinuationOwnData(thread, "updatedAt");
    const knownStop = [
      userAction.localMethod,
      userAction.persistedMethod,
    ].includes("turn/interrupt");
    const inspectColdHead =
      readStateIsExplicitlyRead ||
      (status === "idle" && knownStop) ||
      isPausedStatus ||
      canReadSavedHead ||
      (scan.includeColdHeads &&
        readStateOmitted &&
        codexNativeUsageLimitUntimestampedHead(thread, previous)) ||
      (Number.isSafeInteger(updatedAt) && updatedAt > 0);
    if (!inspectColdHead) return null;
    const inspected = source.inspectedIdleHeads.get(threadId);
    const pendingState = codexOwnerContinuationPendingState(thread);
    if (
      inspected?.updatedAt === updatedAt &&
      inspected?.status === status &&
      inspected.pendingState === pendingState &&
      inspected.readStateIsExplicitlyRead === readStateIsExplicitlyRead &&
      inspected.persistedThread?.readRevision === listedThread?.readRevision &&
      inspected.savedTurnId === savedTurnId &&
      codexNativeUsageLimitSameAction(inspected.userAction, userAction) &&
      codexNativeUsageLimitInspectionIsFresh(scan, inspected, threadId)
    )
      return null;
    if (scan.remainingColdHeads === 0) {
      scan.deferredColdHeads = true;
      return null;
    }
    scan.remainingColdHeads -= 1;
    idlePeers?.delete(source);
    coldProxyPeers?.delete(source);
    const result = await readLatestTurn(true);
    if (result && !result.observedAtMs && !result.readFailed) {
      // Keep the oldest unchecked heads first for the next bounded sample.
      source.inspectedIdleHeads.delete(threadId);
      source.inspectedIdleHeads.set(threadId, {
        updatedAt,
        status,
        pendingState,
        readStateIsExplicitlyRead,
        userAction,
        persistedThread: listedThread,
        savedTurnId,
        checkedAtMs: Date.now(),
        scanId: scan.sharedScanId,
      });
    }
    return result;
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
  reportPeerHead,
  readStateOmitted,
  readStateIsExplicitlyRead,
  fallbackReadState,
  candidateCarriedFromPersistedScan,
  canReadSavedHead,
  savedProbe,
  savedTurnId,
  inspectColdHead,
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
  const providerChanged =
    status !== "active" &&
    !acknowledgedTurn &&
    priorObservation &&
    priorObservation.modelProvider !== modelProvider;
  const proxyTurns = turnHeads && scan.proxyTurnsByThread.get(threadId);
  if (providerChanged && !proxyTurns && !savedTurnId)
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
  const { values, length } = codexOwnerRemoteReadPage(
    page.response,
    "data",
    1,
    {
      allowMissingCursor: true,
    },
  );
  if (length === 0 && inspectColdHead && !previous && !proxyTurns)
    return { source, threadId, runningProof: false };
  const isSettled = status === "idle" || status === "systemError";
  const turn = codexContinuationOwnData(values, "0");
  const turnId = codexOwnerRemoteId(codexContinuationOwnData(turn, "id"));
  const turnStatus = codexContinuationTurnStatus(
    codexContinuationOwnData(turn, "status"),
  );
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
    if (
      (previous?.interrupted || previous?.unloadedFailure) &&
      previous.turnId !== matchedAcknowledgement.turnId
    )
      scan.invalidatedThreads.add(threadId);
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
  const activityMatches =
    (status === "active") === (turnStatus === "inProgress");
  if (
    savedTurnId &&
    activityMatches &&
    modelIsConsistent &&
    (turnId !== savedTurnId || turnStatus !== "interrupted")
  ) {
    scan.displacedSavedInterruptions.push({
      source,
      userAction,
      threadId,
      turnId: savedTurnId,
      readAtMs: metadataReadAtMs,
    });
  }
  if (
    reportPeerHead &&
    status !== "notLoaded" &&
    modelIsConsistent &&
    activityMatches
  ) {
    let heads = scan.currentThreadHeads.get(threadId);
    if (!heads) {
      heads = new Map();
      scan.currentThreadHeads.set(threadId, heads);
    }
    heads.set(source, {
      turnId,
      userAction,
      readAtMs: metadataReadAtMs,
      blocksSameTurn:
        turnStatus === "inProgress" ||
        turnStatus === "completed" ||
        pendingState === "blocked",
    });
  }
  // The metadata and head can straddle a state change. Wait for the latest
  // turn to agree with the thread's loaded activity before displacing proof.
  if (turnHeads && (status !== "notLoaded" || proxyTurns) && activityMatches)
    turnHeads.set(source, {
      unloaded: status === "notLoaded",
      turnId,
      userAction,
      readAtMs,
      metadataReadAtMs,
      model,
      modelProvider,
      blocker:
        status !== "notLoaded" && modelIsConsistent
          ? turnStatus === "inProgress"
            ? "active"
            : pendingState === "blocked"
              ? "pending"
              : null
          : null,
      settledCompleted:
        status !== "notLoaded" &&
        turnStatus === "completed" &&
        pendingStateIsClear,
    });
  const head = turnHeads?.get(source);
  const nativeModels = modelEvidence.filter(
    (value) => value != null && value.toLowerCase() !== "unknown",
  );
  const hasNativeModel = [threadModel, turnModel].some(
    (value) => value != null && value.toLowerCase() !== "unknown",
  );
  for (const proxy of proxyTurns ?? []) {
    if (!head || proxy.turnId !== turnId || proxy.observedAtMs > head.readAtMs)
      continue;
    const expectedModel = model ?? proxy.requestModel;
    const allowMissingProxyModel = proxy.requestModel !== null;
    const knownConflict =
      nativeModels.some((value) => value !== nativeModels[0]) ||
      (providerChanged && priorObservation.turnId === turnId) ||
      (allowMissingProxyModel &&
        nativeModels.some((value) => value !== proxy.requestModel));
    // Missing model data alone is a local miss, not contradictory evidence.
    // To veto peer evidence, this renderer must have read the exact head and
    // its metadata after the ticket's request epoch.
    const canBlock = proxy.observedAtMs <= head.metadataReadAtMs;
    const canVerifyModel =
      !knownConflict &&
      modelIsConsistent &&
      (hasNativeModel || (allowMissingProxyModel && canBlock));
    let blocked = knownConflict || turnStatus === "completed";
    if (!blocked && canVerifyModel) {
      const verdict = classifyCodexUsageLimitContinuationThread(
        thread,
        turn,
        threadId,
        expectedModel,
        turnId,
        null,
        true,
        allowMissingProxyModel,
      );
      if (verdict.ready || verdict.exactUnloadedPeer) {
        head.recoverableProxyModels ??= new Map();
        head.recoverableProxyModels.set(proxy, expectedModel);
      } else {
        blocked = true;
      }
    } else if (!blocked && canBlock) {
      // Without a usable model, only exact activity, pending state, or an
      // incompatible terminal outcome can contradict another renderer.
      blocked =
        pendingState !== "clear" || !classifyCodexBlockingTurn(turn, true);
    }
    if (canBlock && blocked) {
      head.blockedProxyTurns ??= new Set();
      head.blockedProxyTurns.add(proxy);
    }
  }
  if (providerChanged) {
    if (head) head.recoverableProxyModels = undefined;
    return {
      ...priorObservation,
      modelProvider,
      observedAtMs: undefined,
      runningProof: false,
      readFailed: false,
    };
  }
  const currentTurn = {
    source,
    threadId,
    turnId,
    model,
    modelProvider,
    userAction,
    savedProbe,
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
  const observationAtMs = turnHeads ? metadataReadAtMs : Date.now();
  const error = Object.getOwnPropertyDescriptor(turn, "error");
  if (
    (isSettled || (status === "notLoaded" && canReadSavedHead)) &&
    turnStatus === "interrupted" &&
    pendingStateIsClear &&
    (!error || (Object.hasOwn(error, "value") && error.value == null))
  ) {
    // The app can expose Play for a silent interruption, including a user's
    // Stop. Report the stopped head without authorizing a replacement turn.
    return codexNativeLoadableRecoveryHead(
      {
        ...rejectedTurn,
        interrupted: true,
        unreadRevision: undefined,
        observedAtMs:
          priorObservation?.turnId === turnId && priorObservation.interrupted
            ? priorObservation.observedAtMs
            : observationAtMs,
        verifiedAtMs: observationAtMs,
        unloaded: status === "notLoaded",
      },
      priorObservation,
      "interrupted",
      scan.includeColdHeads && status === "notLoaded",
      scan.sources,
    );
  }
  const unreadReceiptUnavailable =
    unreadTurn == null && fallbackReadState == null;
  // A continued listing cannot attest an earlier unread receipt. An exact
  // limit first verified without one can be rechecked on its own evidence.
  const independentLimit =
    priorObservation?.turnId === turnId &&
    !priorObservation.unreadRevision &&
    (priorObservation.coldUsageLimit ||
      (priorObservation.unloadedFailure &&
        priorObservation.loadableRecoveryKind === "usageLimit"));
  const dismissed = source.dismissedUnreadTurns.get(threadId);
  if (
    dismissed &&
    (dismissed.turnId !== turnId ||
      !codexNativeUsageLimitSameAction(dismissed.userAction, userAction) ||
      unreadTurn?.turnId === turnId)
  )
    source.dismissedUnreadTurns.delete(threadId);
  if (
    readStateIsExplicitlyRead &&
    previous?.turnId === turnId &&
    previous.unreadRevision &&
    codexNativeUsageLimitSameAction(previous.userAction, userAction)
  )
    source.dismissedUnreadTurns.set(threadId, { turnId, userAction });
  if (
    source.dismissedUnreadTurns.has(threadId) ||
    (unreadReceiptUnavailable &&
      ((candidateCarriedFromPersistedScan && !independentLimit) ||
        (!readStateOmitted && typeof previous?.unreadRevision === "string") ||
        (readStateOmitted &&
          status !== "notLoaded" &&
          previous?.observedAtMs &&
          !previous.unloadedFailure &&
          typeof previous?.unreadRevision === "string")))
  ) {
    if (head) head.recoverableProxyModels = undefined;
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
    const startedAfterInterrupt =
      previous?.turnId !== turnId &&
      actionMethods.includes("turn/interrupt") &&
      codexNativeUsageLimitTurnFollowsUserAction(userAction, turn, turnId);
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
  const failureKind = classifyCodexBlockingTurn(turn);
  if (!failureKind) return rejectedTurn;
  const eligibleUnreadTurn =
    unreadTurn?.turnId === turnId &&
    codexNativeUsageLimitTurnFollowsUserAction(userAction, turn, turnId);
  const eligibleExplicitReadTurn =
    readStateIsExplicitlyRead &&
    isSettled &&
    codexNativeUsageLimitTurnFollowsUserAction(userAction, turn, turnId);
  // Some desktop clients omit readState for settled turns. A confirmed
  // usage-limit failure on the latest loaded turn is still exact evidence.
  const eligibleUsageLimitWithoutReceipt =
    ((inspectColdHead && !previous && !scan.proxyTurnsByThread.has(threadId)) ||
      independentLimit ||
      (priorObservation?.unloadedFailure &&
        priorObservation.turnId === turnId)) &&
    readStateOmitted &&
    unreadTurn == null &&
    failureKind === "usageLimit" &&
    isSettled &&
    codexNativeUsageLimitTurnFollowsUserAction(userAction, turn, turnId);
  const canCorroborateWithoutReceipt =
    !previous?.unreadRevision || previous.turnId !== turnId;
  // An unread receipt binds a turn, but it cannot override pending work on
  // any peer. Keep running proof so the turn can qualify once work settles.
  if (!pendingStateIsClear) return hasRunningProof ? currentTurn : rejectedTurn;
  const exactUsageLimit =
    failureKind === "usageLimit" &&
    model != null &&
    (unreadTurn == null || unreadTurn.turnId === turnId);
  const loadableUsageLimit = (observation) =>
    exactUsageLimit
      ? codexNativeLoadableRecoveryHead(
          observation,
          priorObservation,
          "usageLimit",
          scan.includeColdHeads &&
            status === "notLoaded" &&
            observation.unloadedFailure === true,
          scan.sources,
        )
      : observation;
  if (status === "notLoaded") {
    // A cold peer can corroborate an exact, settled failure without its own
    // unread receipt. A saved failure can also be reported for opening in Codex.
    const unloadedFailure =
      canReadSavedHead &&
      failureKind !== "missing" &&
      codexNativeUsageLimitTurnFollowsUserAction(userAction, turn, turnId);
    return loadableUsageLimit({
      ...(hasRunningProof ? currentTurn : rejectedTurn),
      settledUsageLimit: eligibleUnreadTurn || canCorroborateWithoutReceipt,
      ...(unloadedFailure
        ? {
            unloadedFailure: true,
            observedAtMs:
              priorObservation?.unloadedFailure &&
              priorObservation.turnId === turnId
                ? priorObservation.observedAtMs
                : observationAtMs,
            verifiedAtMs: observationAtMs,
          }
        : {}),
    });
  }
  const verifiedAtMs = Date.now();
  if (!hasRunningProof) {
    if (
      !eligibleUnreadTurn &&
      !eligibleExplicitReadTurn &&
      !eligibleUsageLimitWithoutReceipt
    )
      return loadableUsageLimit({
        ...rejectedTurn,
        settledUsageLimit: canCorroborateWithoutReceipt,
      });
    return loadableUsageLimit({
      ...rejectedTurn,
      ...(eligibleUsageLimitWithoutReceipt ? { coldUsageLimit: true } : {}),
      ...(eligibleUnreadTurn ? { unreadRevision: unreadTurn.revision } : {}),
      observedAtMs:
        priorObservation?.turnId === turnId &&
        (eligibleUnreadTurn
          ? priorObservation.unreadRevision === unreadTurn.revision
          : priorObservation.observedAtMs !== undefined)
          ? (priorObservation.observedAtMs ?? verifiedAtMs)
          : verifiedAtMs,
      verifiedAtMs,
    });
  }
  return loadableUsageLimit({
    ...currentTurn,
    observedAtMs: previousTurn?.observedAtMs ?? verifiedAtMs,
    verifiedAtMs,
  });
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
  let conflictingLoadableKind = false;
  let unreadable = false;
  const unsettledTurns = [];
  let expired = false;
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
      // An active or otherwise unsettled head is an unready observation. It
      // cannot authorize recovery by itself. If another renderer has already
      // proved a failure for this same thread, retain the conflict fence below
      // so the peer cannot authorize a replacement from a stale view.
      unsettledTurns.push(turn);
      continue;
    }
    if (
      turn.observedAtMs &&
      (now < turn.verifiedAtMs ||
        now - turn.verifiedAtMs > codexNativeUsageLimitPendingFreshnessMs)
    ) {
      expired = true;
      continue;
    }
    if (
      reportedFailure &&
      (reportedFailure.turnId !== turn.turnId ||
        reportedFailure.modelProvider !== turn.modelProvider ||
        (reportedFailure.observedAtMs &&
          turn.observedAtMs &&
          reportedFailure.interrupted !== turn.interrupted) ||
        (reportedFailure.model != null &&
          turn.model != null &&
          reportedFailure.model !== turn.model))
    )
      conflicting = true;
    if (
      reportedFailure &&
      reportedFailure.loadableRecoveryKind !== turn.loadableRecoveryKind
    )
      conflictingLoadableKind = true;
    if (
      !reportedFailure ||
      (reportedFailure.model == null && turn.model != null)
    )
      reportedFailure = turn;
    if (
      turn.observedAtMs &&
      (!candidate ||
        ((candidate.unloadedFailure || candidate.unloaded) &&
          !(turn.unloadedFailure || turn.unloaded)) ||
        (candidate.unloadedFailure === turn.unloadedFailure &&
          candidate.unloaded === turn.unloaded &&
          candidate.model == null &&
          turn.model != null))
    )
      candidate = turn;
  }
  if (!candidate) return expired ? { expired: true } : null;
  if (unsettledTurns.length) {
    const unsettledMatchesCandidate = unsettledTurns.every(
      (turn) =>
        turn.turnId === candidate.turnId &&
        turn.modelProvider === candidate.modelProvider &&
        (turn.model == null ||
          candidate.model == null ||
          turn.model === candidate.model),
    );
    if (unsettledMatchesCandidate) return null;
    conflicting = true;
  }
  // A verified disagreement can invalidate this thread even in a partial
  // snapshot. An unreadable peer only defers this renderer's endorsement.
  if (conflicting) return { conflicting: true };
  if (unreadable) return null;
  if (readMarkers) {
    const markers = readMarkers();
    if (!markers || Object.hasOwn(markers, `${threadId}:${candidate.turnId}`))
      return null;
  }
  return {
    candidate,
    loadablePeersAgree: !conflictingLoadableKind && !expired,
  };
};

const codexNativeUsageLimitBindingForThread = (
  threadId,
  now,
  readMarkers = readCodexNativeUsageLimitMarkers,
) =>
  codexNativeUsageLimitScan?.pendingSharedThreads?.has(threadId)
    ? null
    : codexNativeUsageLimitStoredBindingForThread(threadId, now, readMarkers);

state.getCodexNativeInterruptedTurnReceipt = (
  threadId,
  turnId,
  readAtMs,
  client,
) => {
  const receipt = codexNativeInterruptedReceipts.get(threadId);
  if (
    !receipt ||
    receipt.turnId !== turnId ||
    receipt.readAtMs < readAtMs ||
    Date.now() - receipt.verifiedAtMs >
      codexNativeUsageLimitPendingFreshnessMs ||
    (client && receipt.source.client !== client) ||
    !codexNativeUsageLimitSourceIsCurrent(receipt.source) ||
    !codexNativeUsageLimitActionIsCurrent(threadId, receipt.userAction)
  )
    return null;
  const actionAtMs = Math.max(
    receipt.userAction.localAtMs ?? 0,
    receipt.userAction.persistedAtMs ?? 0,
  );
  return actionAtMs > readAtMs ? null : receipt;
};

const readCodexNativeLoadableRecoveryReceipt = (
  threadId,
  turnId,
  readAtMs,
  kind,
  client,
  readBinding,
) => {
  const now = Date.now();
  if (
    !Number.isSafeInteger(readAtMs) ||
    readAtMs <= 0 ||
    codexNativeUsageLimitScan?.invalidatedThreads.has(threadId) ||
    codexNativeUsageLimitScan?.excludedThreads.has(threadId)
  )
    return null;
  if (codexNativeUsageLimitHasPendingAcknowledgement(threadId, now))
    return null;
  const binding = readBinding(threadId, now, readCodexNativeUsageLimitMarkers);
  const candidate = binding?.candidate;
  const receipt = candidate?.loadableRecovery;
  if (
    !candidate ||
    !binding?.loadablePeersAgree ||
    candidate.turnId !== turnId ||
    (client !== undefined && candidate.source.client !== client) ||
    receipt?.kind !== kind ||
    !codexNativeLoadableRecoveryIsFresh(candidate.verifiedAtMs, now) ||
    receipt.readAtMs !== readAtMs ||
    !codexNativeLoadableRecoverySourcesAgree(
      candidate.loadableRecoverySources,
      codexNativeUsageLimitCurrentSources(),
    )
  )
    return null;
  const { source, userAction, model, modelProvider, unreadRevision } =
    candidate;
  return {
    threadId,
    turnId,
    readAtMs,
    source,
    userAction,
    model,
    modelProvider,
    ...(unreadRevision ? { unreadRevision } : {}),
  };
};

state.getCodexNativeLoadableRecoveryReceipt = (
  threadId,
  turnId,
  readAtMs,
  kind,
  client,
) =>
  readCodexNativeLoadableRecoveryReceipt(
    threadId,
    turnId,
    readAtMs,
    kind,
    client,
    codexNativeUsageLimitBindingForThread,
  );

// A missing receipt alone can also mean a changed or active head. Only a
// complete, agreeing scan can identify a window that does not own the turn.
const codexNativeInterruptedPeerCheck = (threadId, turnId, readAtMs) => {
  const scan = codexNativeUsageLimitScan;
  const action = readCodexOwnerUserActionEvidence(threadId);
  if (!scan || !action || codexNativeInterruptedReceipts.has(threadId))
    return null;
  return (snapshot) => {
    if (
      snapshot?.complete !== true ||
      scan.superseded ||
      (codexNativeUsageLimitScan && codexNativeUsageLimitScan !== scan) ||
      !scan.sources.every(codexNativeUsageLimitSourceIsCurrent) ||
      scan.invalidatedThreads.has(threadId) ||
      scan.excludedThreads.has(threadId) ||
      snapshot.conflictingThreadIds?.includes(threadId) ||
      codexNativeInterruptedReceipts.has(threadId) ||
      codexNativeUsageLimitAcknowledgements.has(threadId) ||
      !codexNativeUsageLimitActionIsCurrent(threadId, action) ||
      codexContinuationHasNewerUserAction(threadId, readAtMs)
    )
      return false;
    const markers = readCodexNativeUsageLimitMarkers();
    if (!markers || Object.hasOwn(markers, `${threadId}:${turnId}`))
      return false;
    if (!codexNativeUsageLimitTurns.has(threadId))
      return codexNativeUsageLimitHasCurrentHeadCoverage(scan, threadId);
    const peer = codexNativeUsageLimitBindingForThread(
      threadId,
      Date.now(),
    )?.candidate;
    return (
      peer?.unloaded === true &&
      peer.interrupted === true &&
      peer.turnId === turnId
    );
  };
};

const codexNativeUsageLimitPendingThread = (threadId) => {
  const scan = codexNativeUsageLimitScan;
  return scan?.pendingSharedThreads?.has(threadId) &&
    codexNativeUsageLimitScanIsCurrent(scan)
    ? scan
    : null;
};

const waitForCodexNativeUsageLimitThread = (scan, threadId) => {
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

const codexNativeLoadableRecoveryPendingVerification = (
  threadId,
  turnId,
  readAtMs,
  kind,
  client,
) => {
  const scan = codexNativeUsageLimitPendingThread(threadId);
  if (!scan) return;
  // The previous binding determines whether waiting can help. Authorizing
  // either RPC requires a receipt from the reconciled observation.
  const prior = readCodexNativeLoadableRecoveryReceipt(
    threadId,
    turnId,
    readAtMs,
    kind,
    client,
    codexNativeUsageLimitStoredBindingForThread,
  );
  if (!prior) return;
  return waitForCodexNativeUsageLimitThread(scan, threadId).then((reviewed) => {
    if (!reviewed) return false;
    const current = state.getCodexNativeLoadableRecoveryReceipt(
      threadId,
      turnId,
      readAtMs,
      kind,
      client,
    );
    return (
      !!current &&
      current.source === prior.source &&
      current.model === prior.model &&
      current.modelProvider === prior.modelProvider &&
      current.unreadRevision === prior.unreadRevision &&
      codexNativeUsageLimitSameAction(prior.userAction, current.userAction)
    );
  });
};

const codexNativeUsageLimitPendingVerification = (
  threadId,
  turnId,
  model,
  observedAtMs,
  client,
) => {
  const scan = codexNativeUsageLimitPendingThread(threadId);
  if (!scan) return;
  const candidate = codexNativeUsageLimitStoredBindingForThread(
    threadId,
    Date.now(),
    readCodexNativeUsageLimitMarkers,
  )?.candidate;
  // Only use prior evidence to wait for work already in flight. The caller
  // must check the reconciled observation again before any continuation.
  if (
    !candidate ||
    candidate.interrupted ||
    candidate.unloadedFailure ||
    candidate.turnId !== turnId ||
    candidate.observedAtMs !== observedAtMs ||
    (candidate.model !== null && candidate.model !== model) ||
    (client && candidate.source.client !== client)
  )
    return;

  return waitForCodexNativeUsageLimitThread(scan, threadId);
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
    candidate.interrupted ||
    candidate.unloadedFailure ||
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

const codexNativeUsageLimitSameProxyTurn = (left, right) =>
  left.turnId === right.turnId &&
  left.observedAtMs === right.observedAtMs &&
  left.requestModel === right.requestModel;

const codexNativeUsageLimitProjectCurrentHeads = (scan, now) => {
  const currentThreadHeads = [];
  for (const [threadId, heads] of scan.currentThreadHeads ?? []) {
    for (const [source, head] of heads) {
      const { turnId, readAtMs, blocksSameTurn, userAction } = head;
      if (
        now >= readAtMs &&
        now - readAtMs <= codexNativeUsageLimitPendingFreshnessMs &&
        codexNativeUsageLimitSourceIsCurrent(source) &&
        codexNativeUsageLimitActionIsCurrent(threadId, userAction)
      )
        currentThreadHeads.push({ threadId, turnId, readAtMs, blocksSameTurn });
    }
  }
  return currentThreadHeads.length ? { currentThreadHeads } : {};
};

const codexNativeUsageLimitProjectDisplacedSavedInterruptions = (scan, now) => {
  const receipts = new Map();
  for (const {
    source,
    userAction,
    threadId,
    turnId,
    readAtMs,
  } of scan.displacedSavedInterruptions) {
    if (
      scan.savedProbes.get(threadId) !== turnId ||
      now < readAtMs ||
      now - readAtMs > codexNativeUsageLimitPendingFreshnessMs ||
      (receipts.get(threadId)?.readAtMs ?? 0) >= readAtMs ||
      !codexNativeUsageLimitSourceIsCurrent(source) ||
      !codexNativeUsageLimitActionIsCurrent(threadId, userAction)
    )
      continue;
    receipts.set(threadId, { threadId, turnId, readAtMs });
  }
  return [...receipts.values()];
};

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
    const hadExactProxy = proxyTurnsByThread
      .get(threadId)
      ?.some(
        (proxy) =>
          proxy.turnId === turnId &&
          (model || proxy.requestModel) &&
          (!model || !proxy.requestModel || model === proxy.requestModel) &&
          proxy.observedAtMs <= readAtMs &&
          actionAtMs <= proxy.observedAtMs &&
          scan.proxyTurnsByThread
            .get(threadId)
            ?.some((scanned) =>
              codexNativeUsageLimitSameProxyTurn(scanned, proxy),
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
  const blockedProxyTurns = [];
  const unlistedProxyTurns = [];
  const mainChatProxyTurns = [];
  for (const [threadId, proxyTurns] of proxyTurnsByThread) {
    const scannedProxyTurns = scan.proxyTurnsByThread.get(threadId);
    const proxyHeads = scan.proxyHeads.get(threadId);
    const heads = proxyHeads?.heads;
    if (!scannedProxyTurns) continue;
    const first = heads?.values().next().value;
    const headIsCurrent = (source, head) =>
      now >= head.readAtMs &&
      now - head.metadataReadAtMs <= codexNativeUsageLimitPendingFreshnessMs &&
      codexNativeUsageLimitSourceIsCurrent(source) &&
      codexNativeUsageLimitActionIsCurrent(threadId, head.userAction);
    const currentHeads = [...(heads ?? [])].filter(([source, head]) =>
      headIsCurrent(source, head),
    );
    const hasLoadedHead = currentHeads.some(([, head]) => !head.unloaded);
    let earliestReadAtMs = first?.readAtMs ?? Infinity;
    let agreed =
      (!heads || proxyHeads.allListedHeadsRead) &&
      currentHeads.length === (heads?.size ?? 0);
    let allSettledCompleted = true;
    let providerAgrees = true;
    for (const [, head] of currentHeads) {
      if (head.turnId !== first.turnId) {
        agreed = false;
        break;
      }
      earliestReadAtMs = Math.min(earliestReadAtMs, head.readAtMs);
      allSettledCompleted &&= head.settledCompleted;
      providerAgrees &&= head.modelProvider === first.modelProvider;
    }
    const completionVerified =
      agreed &&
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
      const scanned = scannedProxyTurns.find((turn) =>
        codexNativeUsageLimitSameProxyTurn(turn, proxy),
      );
      if (!scanned) continue;
      const receipt = {
        threadId,
        turnId: proxy.turnId,
        observedAtMs: proxy.observedAtMs,
      };
      const matchingHeads = currentHeads.flatMap(([, head]) =>
        head.turnId === proxy.turnId &&
        proxy.observedAtMs <= head.metadataReadAtMs
          ? [head]
          : [],
      );
      const confirmedModels = new Set(
        matchingHeads
          .map((head) => head.model)
          .filter(
            (model) => model != null && model.toLowerCase() !== "unknown",
          ),
      );
      const blocked =
        matchingHeads.some((head) => head.blockedProxyTurns?.has(scanned)) ||
        matchingHeads.some(
          (head) => head.modelProvider !== matchingHeads[0].modelProvider,
        ) ||
        confirmedModels.size > 1;
      const canReconcile =
        agreed && hasLoadedHead && proxy.observedAtMs <= earliestReadAtMs;
      if (!first) {
        if (completionVerified) unlistedProxyTurns.push(receipt);
        continue;
      }
      if (
        canReconcile &&
        (proxy.turnId !== first.turnId || ownerActionAtMs > proxy.observedAtMs)
      ) {
        staleProxyTurns.push(receipt);
      } else if (canReconcile && completionVerified) {
        completedProxyTurns.push(receipt);
      } else if (blocked) {
        blockedProxyTurns.push(receipt);
      } else if (
        canReconcile &&
        providerAgrees &&
        !scan.invalidatedThreads.has(threadId) &&
        !scan.excludedThreads.has(threadId)
      ) {
        const model = first.recoverableProxyModels?.get(scanned);
        if (!model) continue;
        let peersAgree = true;
        for (const head of heads.values()) {
          if (head.recoverableProxyModels?.get(scanned) !== model) {
            peersAgree = false;
            break;
          }
        }
        if (!peersAgree) continue;
        const markers = readMarkers();
        if (markers && !Object.hasOwn(markers, `${threadId}:${proxy.turnId}`))
          mainChatProxyTurns.push(
            projectCodexNativeUsageLimitCandidate({
              ...receipt,
              model,
              modelProvider: first.modelProvider,
            }),
          );
      }
    }
  }
  return {
    staleProxyTurns,
    completedProxyTurns,
    blockedProxyTurns,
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
    const discoveredProxyThreads = new Set(scan.proxyTurnsByThread.keys());
    const freshListings = new Map();
    let allThreadsRead = true;
    let listingReadFailed = false;
    if (scan.includeColdHeads) {
      const now = Date.now();
      // Keep verifying an observed saved chat even after its hint rotates out.
      for (const [threadId, observations] of codexNativeUsageLimitTurns) {
        for (const turn of observations.values()) {
          if (
            turn.savedProbe &&
            turn.observedAtMs &&
            codexNativeUsageLimitSourceIsCurrent(turn.source) &&
            codexNativeLoadableRecoveryIsFresh(turn.verifiedAtMs, now)
          ) {
            if (!scan.savedProbes.has(threadId))
              scan.savedProbes.set(threadId, turn.turnId);
            break;
          }
        }
      }
    }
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
      if (loaded?.finishedEnumeration && persisted?.complete) {
        for (const threadId of source.inspectedIdleHeads.keys()) {
          if (!loaded.threads.has(threadId) && !persisted.threads.has(threadId))
            source.inspectedIdleHeads.delete(threadId);
        }
        for (const threadId of source.dismissedUnreadTurns.keys()) {
          if (!loaded.threads.has(threadId) && !persisted.threads.has(threadId))
            source.dismissedUnreadTurns.delete(threadId);
        }
      }
      if (loaded?.fresh && persisted?.fresh)
        freshListings.set(source, {
          loaded: loaded.threads,
          persisted: persisted.threads,
        });
      const discovered = new Set(loaded?.threads ?? []);
      // The saved DB supplies only IDs. A current owned client can read a
      // chat by ID even when neither paginated listing returns it.
      for (const threadId of scan.savedProbes.keys()) discovered.add(threadId);
      for (const threadId of loaded?.candidateThreads ?? [])
        discovered.add(threadId);
      // Prioritize exact failures before the bounded sweep of saved chats.
      if (persisted)
        for (const threadId of discoveredProxyThreads)
          if (persisted.threads.has(threadId)) discovered.add(threadId);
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
            persisted.unloadedThreads.has(threadId) ||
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
          if (persisted.threads.has(threadId) || scan.savedProbes.has(threadId))
            continue;
          const observations = codexNativeUsageLimitTurns.get(threadId);
          observations?.delete(source);
          if (observations && !observations.size)
            codexNativeUsageLimitTurns.delete(threadId);
        }
        for (const threadId of persisted.retiredCandidateThreads ?? []) {
          if (loaded.threads.has(threadId) || scan.savedProbes.has(threadId))
            continue;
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
          loaded?.finishedEnumeration &&
          persistedBySource.get(source)?.complete &&
          !loaded.threads.has(threadId) &&
          !threadSources.get(threadId)?.has(source)
        ) {
          // Start aging proof only after a current loaded enumeration is
          // complete. Capped pages can omit a thread seen earlier, and cached
          // completions cannot establish a new absence.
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
    const prioritizedThreads = new Set(threadSources.keys());
    // Saved history only prioritizes a live lookup. Source membership,
    // ownership and turn evidence still come from the current Codex client.
    if (scan.includeColdHeads && scan.sharedScanId !== null) {
      let remaining = codexNativeSilentRecheckLimit;
      for (const [source, persisted] of persistedBySource) {
        if (
          !persisted?.complete ||
          source.sampledScanId === scan.sharedScanId ||
          now - source.sampledAtMs < codexNativeSilentRecheckIntervalMs
        )
          continue;
        source.sampledScanId = scan.sharedScanId;
        source.sampledAtMs = now;
        for (const [threadId, inspected] of source.inspectedIdleHeads) {
          if (remaining === 0) break;
          if (
            inspected.excluded ||
            inspected.readFailed ||
            inspected.scanId === scan.sharedScanId ||
            now - inspected.checkedAtMs < codexNativeSilentRecheckIntervalMs ||
            scan.probeIds.has(threadId) ||
            !persisted.unloadedThreads.has(threadId)
          )
            continue;
          scan.probeIds.add(threadId);
          remaining -= 1;
        }
      }
      for (const threadId of scan.probeIds) {
        if (threadSources.has(threadId)) continue;
        for (const [source, persisted] of persistedBySource) {
          if (!persisted?.unloadedThreads.has(threadId)) continue;
          if (
            source.inspectedIdleHeads.get(threadId)?.scanId ===
            scan.sharedScanId
          )
            continue;
          threadSources.set(threadId, new Set([source]));
          break;
        }
      }
    }
    const cachedExcludedThreads = new Set();
    let inspectionActions;
    const inspectedActionIsCurrent = ({ userAction, readFailed }) => {
      if (readFailed && !userAction) return true;
      if (!userAction) return false;
      if (inspectionActions === undefined)
        inspectionActions = readCodexNativeUsageLimitInspectionActions();
      if (!inspectionActions) return false;
      const { threadId } = userAction;
      const persisted = inspectionActions.persisted[threadId];
      const local = inspectionActions.local[threadId];
      return (
        userAction.localActionId === (local?.actionId ?? null) &&
        userAction.localMethod === (local?.method ?? null) &&
        userAction.localAtMs === (local?.atMs ?? null) &&
        userAction.persistedActionId === (persisted?.actionId ?? null) &&
        userAction.persistedMethod === (persisted?.method ?? null) &&
        userAction.persistedAtMs === (persisted?.atMs ?? null)
      );
    };
    // Saved rows can have neither a local action nor an unread receipt after
    // relaunch. Sample their latest heads within a separate metadata budget.
    for (const [source, persisted] of persistedBySource) {
      for (const [threadId, listed] of persisted?.unloadedThreads ?? []) {
        if (prioritizedThreads.has(threadId)) continue;
        const inspected = source.inspectedIdleHeads.get(threadId);
        if (
          inspected?.persistedThread?.status === listed.status &&
          inspected?.persistedThread?.updatedAt === listed.updatedAt &&
          inspected?.persistedThread?.model === listed.model &&
          inspected?.persistedThread?.modelProvider === listed.modelProvider &&
          inspected?.persistedThread?.readRevision === listed.readRevision &&
          inspected?.persistedThread?.pendingState === listed.pendingState &&
          codexNativeUsageLimitInspectionIsFresh(scan, inspected, threadId) &&
          inspectedActionIsCurrent(inspected)
        ) {
          if (inspected.readFailed) allThreadsRead = false;
          if (inspected.excluded) cachedExcludedThreads.add(threadId);
          continue;
        }
        if (!threadSources.has(threadId))
          threadSources.set(threadId, new Set());
        threadSources.get(threadId).add(source);
      }
    }
    // A peer may know a newer head without having loaded the chat or recorded
    // an unread receipt. Enroll peers that list this chat as saved.
    for (const [threadId, clients] of threadSources) {
      for (const [source, persisted] of persistedBySource) {
        if (persisted?.unloadedThreads.has(threadId)) clients.add(source);
      }
    }
    for (const threadId of cachedExcludedThreads) {
      if (!threadSources.has(threadId)) scan.excludedThreads.add(threadId);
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
            scan.savedProbes.has(threadId) ||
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
            const hasProxyTurn = scan.proxyTurnsByThread.has(threadId);
            // A coalesced poll can add a ticket after discovery.
            if (hasProxyTurn && !discoveredProxyThreads.has(threadId)) {
              for (const [source, persisted] of persistedBySource) {
                if (persisted?.threads.has(threadId)) listedSources.add(source);
              }
            }
            if (
              !prioritizedThreads.has(threadId) &&
              !hasProxyTurn &&
              !acknowledgement
            ) {
              if (scan.remainingUnloadedReads === 0) {
                scan.deferredColdHeads = true;
                continue;
              }
              scan.remainingUnloadedReads -= 1;
            }
            if (listedSources.size > 1) scan.pendingSharedThreads.add(threadId);
            const observations = new Map();
            let previouslyCountedSourceUnloaded = false;
            for (const [source, turn] of previous ?? []) {
              if (turn.unlistedAtMs != null && !listedSources.has(source))
                observations.set(source, turn);
            }
            const idlePeers = listedSources.size > 1 ? new Map() : null;
            const coldProxyPeers = hasProxyTurn && idlePeers ? new Map() : null;
            // Prior proof identifies the turn to recheck. The published scan
            // applies current continuation markers once across all candidates.
            const nativeCandidate = codexNativeUsageLimitStoredBindingForThread(
              threadId,
              now,
            )?.candidate;
            // Cached observations and acknowledgements cannot verify listing.
            const turnHeads =
              (hasProxyTurn || nativeCandidate) &&
              allSourcesListed &&
              [...listedSources].every(
                (source) =>
                  loadedBySource.get(source)?.threads.has(threadId) ||
                  (hasProxyTurn &&
                    persistedBySource.get(source)?.threads.has(threadId)),
              )
                ? new Map()
                : null;
            const observe = async (source, read) => {
              const turn = await read.catch(() => {
                const unlistedProbe =
                  scan.savedProbes.has(threadId) &&
                  !loadedBySource.get(source)?.threads.has(threadId) &&
                  !persistedBySource.get(source)?.threads.has(threadId);
                // A missing hinted chat can stay unconfirmed independently
                // of a successful live inventory for the other chats.
                if (!unlistedProbe) allThreadsRead = false;
                const persistedThread = persistedBySource
                  .get(source)
                  ?.unloadedThreads?.get(threadId);
                if (
                  persistedThread &&
                  !prioritizedThreads.has(threadId) &&
                  !hasProxyTurn &&
                  codexNativeUsageLimitScanIsCurrent(scan) &&
                  codexNativeUsageLimitSourceIsCurrent(source)
                )
                  source.inspectedIdleHeads.set(threadId, {
                    persistedThread,
                    readFailed: true,
                    checkedAtMs: Date.now(),
                    scanId: scan.sharedScanId,
                  });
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
                  coldProxyPeers,
                  turnHeads,
                  persisted?.readStates.get(threadId),
                  candidateCarriedFromPersistedScan,
                  persisted?.unloadedThreads.get(threadId),
                  loadedBySource.get(source)?.threads.has(threadId),
                  prior?.observedAtMs
                    ? () => {
                        previouslyCountedSourceUnloaded = true;
                      }
                    : null,
                ),
              );
              if (!codexNativeUsageLimitScanIsCurrent(scan)) return;
            }
            // A cold peer can corroborate or contradict a loaded exact failure,
            // but never authorize one. Do not read cold history when no loaded
            // client verified the ticket. Each peer supplies at most one head.
            if (
              coldProxyPeers?.size &&
              [...turnHeads.values()].some(
                (head) => !head.unloaded && head.recoverableProxyModels?.size,
              )
            ) {
              for (const [source, readLatestTurn] of coldProxyPeers) {
                await observe(source, readLatestTurn());
                if (!codexNativeUsageLimitScanIsCurrent(scan)) return;
              }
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
            if (
              allSourcesListed ||
              (scan.savedProbes.has(threadId) &&
                listedSources.size === sources.length)
            ) {
              for (const turn of observations.values()) {
                if (turn.loadableRecovery && !turn.readFailed)
                  turn.loadableRecoverySources = sources;
              }
            }
            if (observations.size)
              codexNativeUsageLimitTurns.set(threadId, observations);
            else codexNativeUsageLimitTurns.delete(threadId);
            const allListedHeadsRead = turnHeads?.size === listedSources.size;
            if (hasProxyTurn && turnHeads?.size)
              scan.proxyHeads.set(threadId, {
                heads: turnHeads,
                allListedHeadsRead,
              });
            if (allListedHeadsRead) {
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
      !scan.deferredColdHeads &&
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
      previousTurns.every((turn, index) =>
        codexNativeUsageLimitSameProxyTurn(turn, turns[index]),
      )
    );
  });

const codexNativeUsageLimitProjectScan = (scan, now, readMarkers) => {
  let expiredHeads = false;
  const candidates = [];
  const interruptedTurns = [];
  const readyInterruptedTurns = [];
  const unloadedFailureTurns = [];
  const loadableInterruptedTurns = [];
  const loadableUsageLimitTurns = [];
  const conflictingThreadIds = new Set(scan.excludedThreads);
  const currentSources = scan.includeColdHeads
    ? codexNativeUsageLimitCurrentSources()
    : [];
  const threadIds =
    scan.threadSources?.keys() ?? codexNativeUsageLimitTurns.keys();
  for (const threadId of threadIds) {
    const binding = codexNativeUsageLimitBindingForThread(
      threadId,
      now,
      readMarkers,
    );
    if (binding?.expired) expiredHeads = true;
    const candidate = binding?.candidate;
    if (
      binding?.conflicting ||
      scan.invalidatedThreads.has(threadId) ||
      scan.excludedThreads.has(threadId) ||
      (candidate &&
        codexNativeUsageLimitHasPendingAcknowledgement(threadId, now))
    ) {
      codexNativeInterruptedReceipts.delete(threadId);
      conflictingThreadIds.add(threadId);
      continue;
    }
    if (candidate?.interrupted) {
      const { turnId, verifiedAtMs } = candidate;
      interruptedTurns.push({ threadId, turnId, readAtMs: verifiedAtMs });
      if (!candidate.unloadedFailure && !candidate.unloaded) {
        const receipt = {
          threadId,
          turnId,
          readAtMs: verifiedAtMs,
          verifiedAtMs,
          source: candidate.source,
          userAction: candidate.userAction,
          model: candidate.model,
          modelProvider: candidate.modelProvider,
        };
        codexNativeInterruptedReceipts.set(threadId, receipt);
        readyInterruptedTurns.push({
          threadId,
          turnId,
          readAtMs: verifiedAtMs,
          model: candidate.model,
        });
      } else codexNativeInterruptedReceipts.delete(threadId);
    } else if (candidate?.unloadedFailure) {
      codexNativeInterruptedReceipts.delete(threadId);
      const { turnId, verifiedAtMs } = candidate;
      unloadedFailureTurns.push({ threadId, turnId, readAtMs: verifiedAtMs });
    } else if (candidate) {
      codexNativeInterruptedReceipts.delete(threadId);
      candidates.push(projectCodexNativeUsageLimitCandidate(candidate));
    } else codexNativeInterruptedReceipts.delete(threadId);
    const receipt = candidate?.loadableRecovery;
    if (
      scan.includeColdHeads &&
      (candidate?.unloaded || candidate?.unloadedFailure) &&
      binding.loadablePeersAgree &&
      receipt &&
      codexNativeLoadableRecoveryIsFresh(candidate.verifiedAtMs, now) &&
      codexNativeLoadableRecoverySourcesAgree(
        candidate.loadableRecoverySources,
        currentSources,
      )
    ) {
      const head = {
        threadId,
        turnId: candidate.turnId,
        readAtMs: receipt.readAtMs,
        verifiedAtMs: candidate.verifiedAtMs,
        model: candidate.model,
      };
      if (receipt.kind === "interrupted") loadableInterruptedTurns.push(head);
      else loadableUsageLimitTurns.push(head);
    }
  }
  return {
    expiredHeads,
    candidates,
    interruptedTurns,
    readyInterruptedTurns,
    unloadedFailureTurns,
    loadableInterruptedTurns,
    loadableUsageLimitTurns,
    conflictingThreadIds: [...conflictingThreadIds],
  };
};

state.collectCodexNativeUsageLimitCandidates = async (
  proxyTurns = [],
  sharedScanId = codexNativeUsageLimitSharedScanId,
  includeColdHeads = false,
  includePeerHeads = false,
  savedProbeHeads = [],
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
  const savedProbes = new Map();
  if (
    includeColdHeads &&
    sharedScanId !== null &&
    Array.isArray(savedProbeHeads)
  ) {
    for (const head of savedProbeHeads.slice(0, codexNativeSavedProbeLimit)) {
      const threadId = codexOwnerRemoteId(
        codexContinuationOwnData(head, "threadId"),
      );
      const turnId = codexOwnerRemoteId(
        codexContinuationOwnData(head, "turnId"),
      );
      if (threadId && turnId) savedProbes.set(threadId, turnId);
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
    const requestModel = codexContinuationProxyRequestModel(
      codexContinuationOwnData(proxyTurn, "requestModel"),
    );
    proxyTurnsByThread
      .get(threadId)
      .push({ threadId, turnId, observedAtMs, requestModel });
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
      (!includeColdHeads || previousScan?.includeColdHeads) &&
      (!includePeerHeads || previousScan?.currentThreadHeads) &&
      sources.length === previousScan?.sources.length &&
      sources.every((source) => previousScan.sources.includes(source)) &&
      age >= 0 &&
      age <= codexNativeUsageLimitPendingFreshnessMs;
    if (
      canReuse &&
      savedProbes.size === 0 &&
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
          ...(includePeerHeads
            ? codexNativeUsageLimitProjectCurrentHeads(previousScan, now)
            : {}),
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
      savedProbes.size === 0 &&
      previousScan.recheckedCandidates &&
      !previousScan.unreadyHeads.size &&
      codexNativeUsageLimitSameRecheckInputs(
        previousScan.recheckInputs,
        recheckInputs,
      )
    ) {
      // Let the peer finish this sweep after one fresh head recheck. Reuse
      // only while the same exact candidates still pass their proof checks.
      const {
        expiredHeads,
        candidates,
        interruptedTurns,
        readyInterruptedTurns,
        unloadedFailureTurns,
        conflictingThreadIds,
      } = codexNativeUsageLimitProjectScan(previousScan, now, readMarkers);
      if (
        !expiredHeads &&
        !interruptedTurns.length &&
        !unloadedFailureTurns.length &&
        candidates.length === previousScan.recheckedCandidates.length &&
        candidates.every((candidate, index) => {
          const previous = previousScan.recheckedCandidates[index];
          return Object.keys(candidate).every(
            (key) => candidate[key] === previous[key],
          );
        })
      ) {
        const {
          staleProxyTurns,
          completedProxyTurns,
          blockedProxyTurns,
          mainChatProxyTurns,
        } = codexNativeUsageLimitProxyEvidence(
          previousScan,
          proxyTurnsByThread,
          now,
          { complete: true, allowListingAbsence: false },
          readMarkers,
        );
        return {
          candidates,
          complete: true,
          ...(includePeerHeads
            ? codexNativeUsageLimitProjectCurrentHeads(previousScan, now)
            : {}),
          ...(conflictingThreadIds.length ? { conflictingThreadIds } : {}),
          ...(readyInterruptedTurns.length ? { readyInterruptedTurns } : {}),
          ...(staleProxyTurns.length ? { staleProxyTurns } : {}),
          ...(completedProxyTurns.length ? { completedProxyTurns } : {}),
          ...(blockedProxyTurns.length ? { blockedProxyTurns } : {}),
          ...(mainChatProxyTurns.length ? { mainChatProxyTurns } : {}),
        };
      }
    }
    if (previousScan) previousScan.superseded = true;
    codexNativeUsageLimitScan = {
      sources,
      generation: state.runtimeGeneration,
      sharedScanId,
      includeColdHeads: includeColdHeads === true,
      savedProbes: new Map(),
      probeIds: new Set(),
      threadSources: null,
      previousScan: canReuse ? previousScan : null,
      recheckInputs,
      sharedThreadWaiters: new Map(),
      invalidatedThreads: new Set(),
      excludedThreads: new Set(),
      proxyTurnsByThread,
      proxyHeads: new Map(),
      unreadyHeads: new Map(),
      currentThreadHeads: includePeerHeads === true ? new Map() : null,
      remainingColdHeads: codexNativeUsageLimitColdHeadBudget,
      remainingUnloadedReads: codexNativeUsageLimitColdHeadBudget,
      deferredColdHeads: false,
      displacedSavedInterruptions: [],
    };
  }
  const scan = codexNativeUsageLimitScan;
  // A saved sweep may advance while the native listing is still paginating.
  // Merge its next bounded hint window into the same scan before the worker
  // starts so an omitted chat does not wait for another native generation.
  for (const [threadId, turnId] of savedProbes) {
    scan.savedProbes.set(threadId, turnId);
    scan.probeIds.add(threadId);
  }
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
    const now = Date.now();
    // Keep recent evidence while the scan is pending. The next complete scan
    // replaces it, and continuation re-reads the exact turn before sending.
    const {
      expiredHeads,
      candidates,
      interruptedTurns,
      readyInterruptedTurns,
      unloadedFailureTurns,
      loadableInterruptedTurns,
      loadableUsageLimitTurns,
      conflictingThreadIds,
    } = codexNativeUsageLimitProjectScan(scan, now, readMarkers);
    // A slow enumeration can finish after an early head has expired. Finish
    // the pass, but never cache that omission as a complete inventory.
    const complete = completed === true && sameSources && !expiredHeads;
    if (completed !== null && codexNativeUsageLimitScan === scan) {
      if (complete && sharedScanId !== null) scan.reportedCompleteAtMs = now;
      else codexNativeUsageLimitScan = null;
    }
    if (
      complete &&
      candidates.length &&
      !interruptedTurns.length &&
      !unloadedFailureTurns.length &&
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
      (completed === null ||
        scan.moreListingPages ||
        scan.deferredColdHeads ||
        (completed === true && expiredHeads));
    const {
      staleProxyTurns = [],
      completedProxyTurns = [],
      blockedProxyTurns = [],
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
    const displacedSavedInterruptions = sameSources
      ? codexNativeUsageLimitProjectDisplacedSavedInterruptions(scan, now)
      : [];
    return {
      candidates,
      complete,
      ...(sameSources && includePeerHeads
        ? codexNativeUsageLimitProjectCurrentHeads(scan, now)
        : {}),
      ...(scanInProgress ? { scanInProgress: true } : {}),
      ...(conflictingThreadIds.length ? { conflictingThreadIds } : {}),
      ...(interruptedTurns.length ? { interruptedTurns } : {}),
      ...(readyInterruptedTurns.length ? { readyInterruptedTurns } : {}),
      ...(unloadedFailureTurns.length ? { unloadedFailureTurns } : {}),
      ...(loadableInterruptedTurns.length ? { loadableInterruptedTurns } : {}),
      ...(loadableUsageLimitTurns.length ? { loadableUsageLimitTurns } : {}),
      ...(staleProxyTurns.length ? { staleProxyTurns } : {}),
      ...(completedProxyTurns.length ? { completedProxyTurns } : {}),
      ...(blockedProxyTurns.length ? { blockedProxyTurns } : {}),
      ...(unlistedProxyTurns.length ? { unlistedProxyTurns } : {}),
      ...(mainChatProxyTurns.length ? { mainChatProxyTurns } : {}),
      ...(unreadyTurns.length ? { unreadyTurns } : {}),
      ...(displacedSavedInterruptions.length
        ? { displacedSavedInterruptions }
        : {}),
    };
  } finally {
    clearTimeout(timer);
  }
};
