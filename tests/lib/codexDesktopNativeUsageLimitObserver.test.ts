import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it, onTestFinished, vi } from "vitest";

const resource = (name: string) =>
  readFileSync(resolve("src-tauri/src/resources/codex_desktop", name), "utf8");
const continuation = resource("continuation.js").replace(
  "__CCSWITCH_TERMINAL_ERROR_POLICY__",
  readFileSync(
    "src-tauri/src/proxy/providers/terminal_error_policy.json",
    "utf8",
  ),
);
const observer = new Function(
  "state",
  "localStorage",
  "installationIsCurrent",
  "crypto",
  `${resource("client_discovery.js")}
   ${resource("app_server_model_list_scope.js")}
   ${continuation}
   ${resource("owner_remote_view.js")}
   ${resource("native_usage_limit_observer.js")}
   return {
     rememberAction: rememberCodexUserTurnAction,
     beginMutation: beginCodexShutdownMutation,
     confirmHandoff: (token) => state.confirmCodexShutdownHandoff(token),
     wrapRpc: (rpc) => codexScopedRpcFacade({ client: { hostId: "local", rpc }, rpc }).wrappedRpc,
     captureTurnStart: (...args) => captureCodexNativeUsageLimitTurnStart(...args),
   };`,
);

const usageLimit = {
  codexErrorInfo: "usageLimitExceeded",
  message: "You've hit your usage limit. Try again later.",
};
const planUsageLimit = {
  ...usageLimit,
  message:
    "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at 7:45 PM.",
};
const dailyUsageLimit = {
  code: "usage_limit_reached",
  type: "usage_limit_reached",
  message:
    "Daily usage limit exceeded. The upstream provider’s daily Codex allowance is exhausted.",
};

const session = (id: string, status = "active", turnStatus = "inProgress") => ({
  readState: undefined as unknown,
  thread: {
    id,
    source: "appServer",
    status: {
      type: status,
      ...(status === "active" ? { activeFlags: [] } : {}),
    },
    model: "request-model",
    modelProvider: "openai",
    turns: [],
  },
  turn: {
    id: `${id}-turn`,
    status: turnStatus,
    items: [],
    itemsView: "notLoaded",
    error: null as Record<string, unknown> | null,
  },
});
type Session = ReturnType<typeof session>;
type Candidate = {
  threadId: string;
  turnId: string;
  model: string | null;
  modelProvider: string;
  observedAtMs: number;
};

type ProxyTurn = Pick<Candidate, "threadId" | "turnId" | "observedAtMs">;
type ProxyScanTurn = ProxyTurn & { requestModel?: string };
type TurnRead = Pick<Candidate, "threadId" | "turnId"> & { readAtMs: number };
type SavedProbe = Pick<TurnRead, "threadId" | "turnId">;

const savedProbe = ({ thread, turn }: Session): SavedProbe => ({
  threadId: thread.id,
  turnId: turn.id,
});

type Scan = {
  candidates: Candidate[];
  complete: boolean;
  scanInProgress?: boolean;
  staleProxyTurns?: ProxyTurn[];
  completedProxyTurns?: ProxyTurn[];
  blockedProxyTurns?: ProxyTurn[];
  unlistedProxyTurns?: ProxyTurn[];
  mainChatProxyTurns?: (ProxyTurn & { model: string; modelProvider: string })[];
  conflictingThreadIds?: string[];
  currentThreadHeads?: (TurnRead & { blocksSameTurn: boolean })[];
  displacedSavedInterruptions?: TurnRead[];
  unreadyTurns?: TurnRead[];
  interruptedTurns?: TurnRead[];
  readyInterruptedTurns?: (TurnRead & { model: string | null })[];
  unloadedFailureTurns?: TurnRead[];
  loadableInterruptedTurns?: (TurnRead & {
    verifiedAtMs: number;
    model: string | null;
  })[];
  loadableUsageLimitTurns?: (TurnRead & {
    verifiedAtMs: number;
    model: string | null;
  })[];
};

const incompleteScan = (candidates: unknown[] = []) => ({
  candidates,
  complete: false,
});

const expectCompleteScan = (scan: Scan | null) => {
  expect(scan?.complete).toBe(true);
  return expect(scan?.candidates);
};

const continuationMarkerKey = "ccswitch-codex-continuations-v1";

const fail = (
  target: Session,
  error: NonNullable<Session["turn"]["error"]> = usageLimit,
  status = "failed",
) => {
  target.thread.status.type = "systemError";
  target.turn.status = status;
  target.turn.error = { ...error, additionalDetails: "private fixture" };
};

const harness = (...sessions: Session[]) => {
  const storage = new Map<string, string>();
  const readContinuationMarkers = vi.fn(
    () => storage.get(continuationMarkerKey) ?? null,
  );
  let active = true;
  let randomIndex = 0;
  const state = {
    runtimeGeneration: 1,
    appServerClients: [] as object[],
  } as {
    runtimeGeneration: number;
    appServerClients: object[];
    collectCodexShutdownActivity: (
      input:
        | string[]
        | {
            recoveryThreadIds: string[];
            handoffToken: string;
          },
    ) => Promise<{
      complete: boolean;
      active: boolean;
      allThreadsTerminal: boolean;
      pendingWork: boolean;
      observedThreads: number;
      terminalFailures: number;
      latestHeads: [string, string | null, string | null, boolean][];
      revision: string;
      handoffToken?: string;
    }>;
    releaseCodexShutdownHandoff: (token: string) => boolean;
    collectCodexNativeUsageLimitCandidates: (
      proxyTurns?: ProxyScanTurn[],
      scanId?: string | null,
      includeColdHeads?: boolean,
      includePeerHeads?: boolean,
      savedProbes?: SavedProbe[],
    ) => Promise<Scan | null>;
    getCodexNativeUsageLimitCandidate: (
      threadId: string,
      turnId: string,
      client?: object,
    ) => Candidate | null;
    getCodexNativeLoadableRecoveryReceipt: (
      threadId: string,
      turnId: string,
      readAtMs: number,
      kind: "interrupted" | "usageLimit",
      client?: object,
    ) => (TurnRead & { model: string | null; modelProvider: string }) | null;
    startCodexInterruptedContinuation: (
      threadId: string,
      operationId: string,
      readAtMs: number,
      turnId: string,
    ) => { started: boolean; jobId: string };
    startCodexLoadableContinuation: (
      threadId: string,
      operationId: string,
      readAtMs: number,
      turnId: string,
      kind: "interrupted" | "usageLimit",
      loadRequired?: boolean,
      actionCutoffMs?: number,
    ) => { started: boolean; jobId: string };
    loadCodexContinuation: (jobId: string) => { started: boolean };
    startCodexUsageLimitContinuation: (
      threadId: string,
      operationId: string,
      model: string | null,
      observedAtMs: number,
      turnId: string,
      requireNativeObservation: boolean,
    ) => { started: boolean; jobId: string };
    confirmCodexContinuation: (jobId: string) => { started: boolean };
    commitCodexContinuation: (jobId: string) => { started: boolean };
    readCodexContinuationJob: (jobId: string) => unknown;
  };
  const installObserver = () =>
    observer(
      state,
      {
        getItem: (key: string) =>
          key === continuationMarkerKey
            ? readContinuationMarkers()
            : (storage.get(key) ?? null),
        setItem: (key: string, value: string) => storage.set(key, value),
      },
      () => active,
      { getRandomValues: (bytes: Uint8Array) => bytes.fill(++randomIndex) },
    ) as {
      rememberAction: (method: string, params: object) => void;
      beginMutation: (
        method: string,
        params: object,
      ) => (() => void) | undefined;
      confirmHandoff: (token: string) => {
        confirmed: boolean;
        handoffToken: string;
        generation?: number;
      };
      captureTurnStart: (
        client: object,
        method: string,
        params: object,
      ) => ((result: unknown) => void) | undefined;
    };
  const {
    rememberAction,
    captureTurnStart,
    beginMutation,
    wrapRpc,
    confirmHandoff,
  } = installObserver() as ReturnType<typeof installObserver> & {
    wrapRpc: <T extends object>(rpc: T) => T;
  };
  const startTurn = vi.fn<
    (params: Record<string, unknown>) => Promise<unknown>
  >(async () => {
    throw new Error("Unexpected test turn start");
  });
  const request = vi.fn(
    async (method: string, params: Record<string, unknown>) => {
      if (method === "turn/start") return startTurn(params);
      if (method === "thread/loaded/list") {
        const start = Number(params.cursor ?? 0);
        const end = start + Number(params.limit);
        return {
          data: sessions.slice(start, end).map(({ thread }) => thread.id),
          nextCursor: end < sessions.length ? String(end) : null,
        };
      }
      if (method === "thread/list") {
        const start = Number(params.cursor ?? 0);
        const end = start + Number(params.limit);
        const page = sessions.slice(start, end);
        const readStates = Object.fromEntries(
          page
            .filter(({ readState }) => readState !== undefined)
            .map(({ thread, readState }) => [
              thread.id,
              structuredClone(readState),
            ]),
        );
        return {
          data: page.map(({ thread }) => structuredClone(thread)),
          readStates,
          nextCursor: end < sessions.length ? String(end) : null,
        };
      }
      const target = sessions.find(
        ({ thread }) => thread.id === params.threadId,
      );
      if (method === "thread/read" && params.includeTurns === false) {
        const response: Record<string, unknown> = {
          thread: structuredClone(target?.thread),
        };
        if (target?.readState !== undefined)
          response.readState = structuredClone(target.readState);
        return response;
      }
      if (method === "thread/read" && params.includeTurns === true && target)
        return {
          thread: structuredClone({ ...target.thread, turns: [target.turn] }),
        };
      if (method === "thread/turns/list" && params.limit === 1)
        return { data: [structuredClone(target?.turn)], nextCursor: null };
      throw new Error("Unexpected test RPC");
    },
  );
  const makeClient = (
    hostId = "local",
    original = request,
    { usePersistedFixtureOnError = true } = {},
  ) => {
    const persistedAwareRequest = async (
      method: string,
      params: Record<string, unknown>,
    ) => {
      if (method !== "thread/list" || !usePersistedFixtureOnError)
        return original(method, params);
      try {
        return await original(method, params);
      } catch {
        const start = Number(params.cursor ?? 0);
        const end = start + Number(params.limit);
        const page = sessions.slice(start, end);
        return {
          data: page.map(({ thread }) => structuredClone(thread)),
          readStates: Object.fromEntries(
            page
              .filter(({ readState }) => readState !== undefined)
              .map(({ thread, readState }) => [
                thread.id,
                structuredClone(readState),
              ]),
          ),
          nextCursor: end < sessions.length ? String(end) : null,
        };
      }
    };
    const client = {
      hostId,
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
      sendRequest: persistedAwareRequest,
    };
    const wrapper = vi.fn(persistedAwareRequest);
    Object.defineProperty(wrapper, "__ccSwitchRequestHook", {
      value: Object.freeze({
        client,
        original: persistedAwareRequest,
        version: "standalone",
      }),
    });
    return Object.assign(client, {
      __ccSwitchOriginalSendRequest: persistedAwareRequest,
      sendRequest: wrapper,
      __ccSwitchModelRequestPatch: "standalone",
    });
  };
  state.appServerClients = [makeClient()];
  return {
    state,
    request,
    startTurn,
    rememberAction,
    captureTurnStart,
    beginMutation,
    confirmHandoff,
    wrapRpc,
    reinstallObserver: installObserver,
    makeClient,
    storage,
    readContinuationMarkers,
    retire: () => {
      active = false;
    },
  };
};

describe("Codex Desktop shutdown activity", () => {
  const handoffToken = "a".repeat(32);
  const handoffInput = { recoveryThreadIds: [], handoffToken };

  it("guards named RPC turns and preserves their original acknowledgement promise", async () => {
    const { state, wrapRpc } = harness(
      session("finished", "idle", "completed"),
    );
    let acknowledge!: (value: object) => void;
    const acknowledgement = new Promise<object>((resolve) => {
      acknowledge = resolve;
    });
    const startTurn = vi.fn(() => acknowledgement);
    const rpc = wrapRpc({ startTurn });
    const result = rpc.startTurn();
    expect(result).toBe(acknowledgement);
    expect(
      await state.collectCodexShutdownActivity(handoffInput),
    ).toMatchObject({ complete: false });
    acknowledge({ turn: { id: "done", status: "completed" } });
    await result;
    expect(
      await state.collectCodexShutdownActivity(handoffInput),
    ).toMatchObject({ complete: true, handoffToken });
    expect(() => rpc.startTurn()).toThrow(
      "Windows shutdown is being requested.",
    );
    expect(startTurn).toHaveBeenCalledTimes(1);
    state.releaseCodexShutdownHandoff(handoffToken);
  });

  it("reserves direct mutations only for the final handoff and releases its exact token", async () => {
    const { state, beginMutation, confirmHandoff } = harness(
      session("finished", "idle", "completed"),
    );
    const quiet = await state.collectCodexShutdownActivity([]);
    expect(await state.collectCodexShutdownActivity(handoffInput)).toEqual({
      ...quiet,
      handoffToken,
    });
    expect(confirmHandoff(handoffToken)).toMatchObject({
      confirmed: true,
      handoffToken,
    });
    for (const method of [
      "turn/start",
      "turn/steer",
      "thread/start",
      "thread/resume",
      "thread/fork",
    ]) {
      expect(() => beginMutation(method, {})).toThrow(
        "Windows shutdown is being requested.",
      );
    }
    expect(() =>
      beginMutation("send-cli-request-for-host", { method: "turn/start" }),
    ).toThrow();
    expect(beginMutation("thread/read", {})).toBeUndefined();
    state.releaseCodexShutdownHandoff("b".repeat(32));
    expect(() => beginMutation("turn/start", {})).toThrow();
    state.releaseCodexShutdownHandoff(handoffToken);
    expect(beginMutation("turn/start", {})).toBeTypeOf("function");
  });

  it("tracks mutations before acknowledgement and notices completed mutations between scans", async () => {
    const { state, beginMutation } = harness(
      session("finished", "idle", "completed"),
    );
    const quiet = await state.collectCodexShutdownActivity([]);
    const finish = beginMutation("turn/start", {});
    expect(
      await state.collectCodexShutdownActivity(handoffInput),
    ).toMatchObject({ complete: false });
    finish?.();
    finish?.();
    const changed = await state.collectCodexShutdownActivity([]);
    expect(changed.complete).toBe(true);
    expect(changed.revision).not.toBe(quiet.revision);
    expect(await state.collectCodexShutdownActivity([])).toEqual(changed);
  });

  it("releases failed final verification and prevents a late canceled acquisition", async () => {
    const target = session("finished", "idle", "completed");
    const { state, beginMutation } = harness(target);
    Object.assign(target.thread, { pendingApproval: "unknown" });
    expect(
      await state.collectCodexShutdownActivity(handoffInput),
    ).toMatchObject({ complete: false });
    const finish = beginMutation("turn/start", {});
    expect(finish).toBeTypeOf("function");
    finish?.();
    Object.assign(target.thread, { pendingApproval: false });
    expect(
      await state.collectCodexShutdownActivity(handoffInput),
    ).toMatchObject({ complete: false });
    const next = { ...handoffInput, handoffToken: "c".repeat(32) };
    state.releaseCodexShutdownHandoff(next.handoffToken);
    expect(await state.collectCodexShutdownActivity(next)).toMatchObject({
      complete: false,
    });
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
    });
  });

  it("expires a lost handoff and preserves it across renderer reinjection", async () => {
    const clock = vi.spyOn(performance, "now").mockReturnValue(100);
    onTestFinished(() => clock.mockRestore());
    const { state, beginMutation, confirmHandoff, reinstallObserver } = harness(
      session("finished", "idle", "completed"),
    );
    expect(
      await state.collectCodexShutdownActivity(handoffInput),
    ).toMatchObject({ complete: true, handoffToken });
    expect(confirmHandoff(handoffToken).confirmed).toBe(true);
    state.runtimeGeneration += 1;
    const current = reinstallObserver();
    expect(confirmHandoff(handoffToken).confirmed).toBe(false);
    const currentFinish = current.beginMutation("turn/start", {});
    const oldFinish = beginMutation("turn/start", {});
    expect(currentFinish).toBeTypeOf("function");
    expect(oldFinish).toBeTypeOf("function");
    currentFinish?.();
    oldFinish?.();
    clock.mockReturnValue(15100);
    const finish = current.beginMutation("turn/start", {});
    expect(finish).toBeTypeOf("function");
    finish?.();
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
    });
  });

  it("proves all loaded threads are terminal when their heads completed", async () => {
    const { state } = harness(
      session("first", "idle", "completed"),
      session("second", "idle", "completed"),
    );

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: false,
      allThreadsTerminal: true,
      pendingWork: false,
      observedThreads: 2,
      terminalFailures: 0,
    });
  });

  it("marks active, pending, and in-progress loaded threads as pending work", async () => {
    const pending = session("pending", "idle", "completed");
    Object.assign(pending.thread, { pendingApproval: true });
    const { state } = harness(session("active"), pending);

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: true,
      allThreadsTerminal: false,
      pendingWork: true,
      observedThreads: 2,
    });
  });

  it("rejects unknown status and pending fields", async () => {
    const unknown = session("unknown", "idle", "completed");
    Object.assign(unknown.thread, { pendingApproval: "unknown" });
    const { state } = harness(unknown);

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
      allThreadsTerminal: false,
      observedThreads: 0,
    });

    const invalidStatus = session("invalid-status", "idle", "completed");
    invalidStatus.thread.status.type = "mystery";
    const invalidState = harness(invalidStatus).state;
    expect(await invalidState.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
      allThreadsTerminal: false,
      observedThreads: 0,
    });
  });

  it("does not treat an empty loaded inventory as terminal proof", async () => {
    const { state } = harness();

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: false,
      allThreadsTerminal: false,
      pendingWork: false,
      observedThreads: 0,
      terminalFailures: 0,
      latestHeads: [],
    });
  });

  it("includes unselected subagents and keeps quiet revisions bound to latest turns", async () => {
    const worker = session("worker");
    worker.thread.source = "subAgentThreadSpawn";
    const interrupted = session("interrupted", "idle", "interrupted");
    const failed = session("failed", "systemError", "failed");
    const { state, request, startTurn } = harness(worker, interrupted, failed);

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: true,
    });
    worker.thread.status.type = "idle";
    worker.turn.status = "completed";
    const quiet = await state.collectCodexShutdownActivity([]);
    expect(quiet).toMatchObject({
      complete: true,
      active: false,
      latestHeads: [
        ["failed", "failed-turn", "failed", false],
        ["interrupted", "interrupted-turn", "interrupted", false],
        ["worker", "worker-turn", "completed", false],
      ],
    });
    expect(await state.collectCodexShutdownActivity([])).toEqual(quiet);
    worker.turn.id = "worker-later";
    const changed = await state.collectCodexShutdownActivity([]);
    expect(changed.complete).toBe(true);
    expect(changed.revision).not.toBe(quiet.revision);
    expect(request).not.toHaveBeenCalledWith("thread/list", expect.anything());
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/read")
        .every(([, params]) => params.includeTurns === false),
    ).toBe(true);
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/turns/list")
        .every(
          ([, params]) =>
            params.limit === 1 && params.itemsView === "notLoaded",
        ),
    ).toBe(true);
    expect(startTurn).not.toHaveBeenCalled();
  });

  it("confirms an error-bearing interrupted head only for a recovery reference", async () => {
    const recovery = session("recovery", "idle", "interrupted");
    const unrelated = session("unrelated", "idle", "interrupted");
    fail(
      recovery,
      { message: "The upstream connection timed out." },
      "interrupted",
    );
    const { state, request } = harness(recovery, unrelated);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (
        method === "thread/turns/list" &&
        params.threadId === unrelated.thread.id
      ) {
        const turn = { ...unrelated.turn };
        Object.defineProperty(turn, "error", {
          get() {
            throw new Error("An unrelated error must stay outside the sample");
          },
        });
        return { data: [turn], nextCursor: null };
      }
      return original(method, params);
    });

    const confirmed = await state.collectCodexShutdownActivity([
      recovery.thread.id,
    ]);
    expect(confirmed).toMatchObject({
      complete: true,
      active: false,
      latestHeads: [
        ["recovery", "recovery-turn", "interrupted", true],
        ["unrelated", "unrelated-turn", "interrupted", false],
      ],
    });
    expect(JSON.stringify(confirmed)).not.toContain("private fixture");
    expect(JSON.stringify(confirmed)).not.toContain("upstream connection");

    recovery.turn.error = null;
    const silent = await state.collectCodexShutdownActivity([
      recovery.thread.id,
    ]);
    expect(silent).toMatchObject({
      complete: true,
      latestHeads: [
        ["recovery", "recovery-turn", "interrupted", false],
        ["unrelated", "unrelated-turn", "interrupted", false],
      ],
    });
    expect(silent.revision).not.toBe(confirmed.revision);
  });

  it.each([
    [
      "explicit cancellation",
      { message: "The turn was cancelled by the user." },
    ],
    ["unknown response", { code: "ccswitch_response_result_unknown" }],
    ["pending response", { code: "ccswitch_response_pending" }],
    ["quota exhaustion", { code: "insufficient_quota" }],
  ] as const)(
    "withholds shutdown evidence for %s",
    async (_scenario, error) => {
      const failed = session("failed");
      const interrupted = session("interrupted");
      fail(failed, error);
      fail(interrupted, error, "interrupted");
      const { state } = harness(failed, interrupted);

      expect(
        await state.collectCodexShutdownActivity([
          failed.thread.id,
          interrupted.thread.id,
        ]),
      ).toMatchObject({
        complete: true,
        active: false,
        latestHeads: [
          ["failed", "failed-turn", "failed", false],
          ["interrupted", "interrupted-turn", "interrupted", false],
        ],
      });
    },
  );

  it("invalidates a quiet sample when a native turn start is acknowledged", async () => {
    const target = session("direct", "idle", "completed");
    const { state, request, rememberAction, captureTurnStart } =
      harness(target);
    const quiet = await state.collectCodexShutdownActivity([]);
    expect(quiet).toMatchObject({ complete: true, active: false });

    const params = { threadId: target.thread.id, model: target.thread.model };
    rememberAction("turn/start", params);
    const acknowledge = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    );
    expect(acknowledge).toBeTypeOf("function");
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, requestParams) => {
      if (method === "thread/turns/list") {
        acknowledge?.({
          turn: { ...target.turn, id: "direct-new", status: "inProgress" },
        });
      }
      return original(method, requestParams);
    });

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
      revision: "",
    });
    request.mockImplementation(original);
    const after = await state.collectCodexShutdownActivity([]);
    expect(after).toMatchObject({
      complete: true,
      latestHeads: quiet.latestHeads,
    });
    expect(after.revision).not.toBe(quiet.revision);
  });

  it("rejects a quiet local sample when a remote client is present", async () => {
    const { state, request, makeClient } = harness(
      session("local", "idle", "completed"),
    );
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: false,
    });
    request.mockClear();
    state.appServerClients.push(makeClient("remote"));

    expect(await state.collectCodexShutdownActivity([])).toEqual({
      complete: false,
      active: false,
      allThreadsTerminal: false,
      pendingWork: false,
      observedThreads: 0,
      terminalFailures: 0,
      latestHeads: [],
      revision: "",
    });
    expect(request).not.toHaveBeenCalled();
  });

  it("blocks idle receipts for a pending approval and for a disappearing client", async () => {
    const target = session("waiting", "idle", "completed");
    Object.assign(target.thread, { pendingApproval: true });
    const { state, request } = harness(target);
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: true,
    });
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/turns/list") state.appServerClients = [];
      return original(method, params);
    });

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
      revision: "",
    });
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
      revision: "",
    });
  });

  it.each([0, 1_024])(
    "reads only loaded and recovery threads with %i saved threads",
    async (savedCount) => {
      const loaded = session("worker", "idle", "completed");
      loaded.thread.source = "subAgentThreadSpawn";
      const recovery = session("recovery", "notLoaded", "failed");
      const history = Array.from({ length: savedCount }, (_, index) =>
        session(`saved-${index}`, "notLoaded", "completed"),
      );
      const { state, request } = harness(loaded, recovery, ...history);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [loaded.thread.id] };
        return original(method, params);
      });

      const poll = () =>
        state.collectCodexShutdownActivity([recovery.thread.id]);
      const receipt = await poll();
      expect(receipt).toMatchObject({
        complete: true,
        active: false,
        latestHeads: [
          ["recovery", "recovery-turn", "failed", true],
          ["worker", "worker-turn", "completed", false],
        ],
      });
      expect(request).not.toHaveBeenCalledWith(
        "thread/list",
        expect.anything(),
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/read"),
      ).toHaveLength(4);
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(2);
      for (let index = 0; index < 3; index += 1) {
        expect(await poll()).toEqual(receipt);
      }
      expect(
        request.mock.calls.filter(([method]) => method === "thread/read"),
      ).toHaveLength(16);
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(8);
      expect(
        request.mock.calls.filter(([method]) => method === "thread/list"),
      ).toHaveLength(0);

      expect(
        await state.collectCodexShutdownActivity(["missing"]),
      ).toMatchObject({
        complete: false,
        latestHeads: [],
      });
    },
  );

  it("samples all pages and accepts a cursorless terminal page", async () => {
    const loaded = session("first", "idle", "completed");
    const worker = session("last");
    worker.thread.source = "subAgentThreadSpawn";
    const { state, request } = harness(loaded, worker);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list") {
        return params.cursor === null
          ? { data: [loaded.thread.id], nextCursor: "next" }
          : { data: [worker.thread.id] };
      }
      return original(method, params);
    });

    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: true,
      active: true,
    });
    expect(
      request.mock.calls.filter(([method]) => method === "thread/loaded/list"),
    ).toEqual([
      ["thread/loaded/list", { cursor: null, limit: 32 }],
      ["thread/loaded/list", { cursor: "next", limit: 32 }],
      ["thread/loaded/list", { cursor: null, limit: 32 }],
      ["thread/loaded/list", { cursor: "next", limit: 32 }],
    ]);
  });

  it("rejects repeated cursors and a loaded thread that appears during sampling", async () => {
    const loaded = session("worker", "idle", "completed");
    const late = session("late");
    const { state, request } = harness(loaded, late);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: "repeated" };
      return original(method, params);
    });
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
    });
    expect(request.mock.calls.map(([method]) => method)).toEqual([
      "thread/loaded/list",
      "thread/loaded/list",
    ]);

    let listings = 0;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return {
          data:
            ++listings === 1
              ? [loaded.thread.id]
              : [loaded.thread.id, late.thread.id],
        };
      return original(method, params);
    });
    expect(await state.collectCodexShutdownActivity([])).toMatchObject({
      complete: false,
    });
  });
});

describe("native Codex usage-limit observation", () => {
  it("does not turn active heads into binding conflicts", async () => {
    const active = session("active-head");
    const { state } = harness(active);

    const scan = await state.collectCodexNativeUsageLimitCandidates();

    expectCompleteScan(scan).toEqual([]);
    expect(scan?.conflictingThreadIds).toBeUndefined();
  });

  it("reports exact loaded peer heads from existing bounded reads", async () => {
    vi.useFakeTimers();
    try {
      const active = session("active-peer-head");
      const completed = session("completed-peer-head", "idle", "completed");
      completed.readState = { firstUnread: null, revision: "read-revision" };
      const passive = session("passive-peer-head", "idle", "completed");
      const { state, request } = harness(active, completed, passive);
      const scan = await state.collectCodexNativeUsageLimitCandidates(
        [],
        "multi-renderer-inventory",
        false,
        true,
      );
      expectCompleteScan(scan).toEqual([]);
      expect(scan?.currentThreadHeads).toEqual(
        expect.arrayContaining(
          [active, completed].map((target) => ({
            threadId: target.thread.id,
            turnId: target.turn.id,
            readAtMs: Date.now(),
            blocksSameTurn: true,
          })),
        ),
      );
      expect(scan?.currentThreadHeads).toHaveLength(2);
      const headReads = request.mock.calls.filter(
        ([method]) => method === "thread/turns/list",
      );
      expect(headReads).toEqual(
        expect.arrayContaining(
          [active, completed].map((target) => [
            "thread/turns/list",
            {
              threadId: target.thread.id,
              cursor: null,
              limit: 1,
              sortDirection: "desc",
              itemsView: "notLoaded",
            },
          ]),
        ),
      );
      expect(headReads).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("verifies the latest running turn and its failure when the turn page omits its cursor", async () => {
    const target = session("cursorless");
    const { state, request } = harness(target);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/turns/list")
        return { data: [structuredClone(target.turn)] };
      return original(method, params);
    });

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(target);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it.each(["vscode", "cli"])(
    "discovers failed main chats persisted as %s sessions",
    async (source) => {
      const target = session(`${source}-main`);
      target.thread.source = source;
      target.readState = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "vscode-main-revision",
      };
      const { state, request } = harness(target);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        if (method === "thread/list") {
          const sourceKinds = Array.isArray(params.sourceKinds)
            ? params.sourceKinds
            : [];
          if (!sourceKinds.includes(source))
            return { data: [], readStates: {}, nextCursor: null };
          return {
            data: [structuredClone(target.thread)],
            readStates: {
              [target.thread.id]: structuredClone(target.readState),
            },
            nextCursor: null,
          };
        }
        return original(method, params);
      });

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
      const persistedListCalls = request.mock.calls.filter(
        ([method]) => method === "thread/list",
      );
      expect(persistedListCalls.length).toBeGreaterThan(0);
      expect(persistedListCalls).toEqual(
        expect.arrayContaining([
          [
            "thread/list",
            expect.objectContaining({
              sourceKinds: ["vscode", "appServer", "cli"],
            }),
          ],
        ]),
      );
    },
  );

  it.each([
    ["settled main chat", true, 1, 1],
    ["no proxy ticket", false, 0, 0],
    ["worker", false, 1, 0],
    ["a different latest turn", false, 1, 1],
    ["unloaded metadata", false, 1, 0],
  ] as const)(
    "checks a persisted-only CLI row for exact proxy recovery: %s",
    async (scenario, recoverable, metadataReads, headReads) => {
      const target = session("persisted-cli-exact-proxy", "idle", "failed");
      target.thread.source = "cli";
      target.turn.error = {
        message: "An error occurred.",
        codexErrorInfo: "other",
        additionalDetails: null,
      };
      const history = session("persisted-cli-history", "idle", "completed");
      history.thread.source = "cli";
      const { state, request } = harness(target, history);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        if (method === "thread/list")
          return {
            data: [target.thread, history.thread],
            readStates: {},
            nextCursor: null,
          };
        if (method === "thread/read" && params.threadId === target.thread.id)
          return {
            thread: {
              ...target.thread,
              ...(scenario === "worker" ? { agentRole: "worker" } : {}),
              ...(scenario === "unloaded metadata"
                ? { status: { type: "notLoaded" } }
                : {}),
            },
          };
        if (
          method === "thread/turns/list" &&
          scenario === "a different latest turn"
        )
          return {
            data: [{ ...target.turn, id: "newer-cli-turn" }],
            nextCursor: null,
          };
        return original(method, params);
      });
      const proxy = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const scan = await state.collectCodexNativeUsageLimitCandidates(
        scenario === "no proxy ticket" ? [] : [proxy],
      );
      expectCompleteScan(scan).toEqual([]);
      expect(scan?.mainChatProxyTurns ?? []).toEqual(
        recoverable
          ? [
              {
                ...proxy,
                model: target.thread.model,
                modelProvider: target.thread.modelProvider,
              },
            ]
          : [],
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/read"),
      ).toEqual(
        Array.from({ length: metadataReads }, () => [
          "thread/read",
          { threadId: target.thread.id, includeTurns: false },
        ]),
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toEqual(
        Array.from({ length: headReads }, () => [
          "thread/turns/list",
          {
            threadId: target.thread.id,
            cursor: null,
            limit: 1,
            sortDirection: "desc",
            itemsView: "notLoaded",
          },
        ]),
      );
    },
  );

  it.each([
    "matching failure",
    "missing model",
    "provider conflict",
    "model conflict",
    "a different head",
    "completed",
    "still running",
    "pending approval",
    "user interrupted",
    "worker",
    "unreadable",
  ])(
    "reconciles a loaded proxy failure with a cold peer: %s",
    async (scenario) => {
      const target = session("shared-failed-head", "idle", "failed");
      target.turn.error = { message: "An error occurred." };
      // No unread receipt or prior running observation: only the exact proxy
      // ticket identifies this already-read failed main chat.
      const { state, request, makeClient } = harness(target);
      const original = request.getMockImplementation()!;
      const coldRequest = vi.fn(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        if (method === "thread/read")
          return {
            thread: {
              ...target.thread,
              status: { type: "notLoaded" },
              ...(scenario === "missing model" ? { model: undefined } : {}),
              ...(scenario === "provider conflict"
                ? { modelProvider: "other-provider" }
                : {}),
              ...(scenario === "worker" ? { agentRole: "worker" } : {}),
              ...(scenario === "pending approval"
                ? { pendingApproval: true }
                : {}),
            },
          };
        if (method === "thread/turns/list") {
          if (scenario === "unreadable")
            throw new Error("Fixture head unavailable");
          return {
            data: [
              {
                ...target.turn,
                ...(scenario === "model conflict"
                  ? { model: "other-model" }
                  : {}),
                ...(scenario === "a different head"
                  ? { id: "replacement-head" }
                  : {}),
                ...(scenario === "completed"
                  ? { status: "completed", error: null }
                  : {}),
                ...(scenario === "still running"
                  ? { status: "inProgress", error: null }
                  : {}),
                ...(scenario === "user interrupted"
                  ? { status: "interrupted", error: null }
                  : {}),
              },
            ],
            nextCursor: null,
          };
        }
        return original(method, params);
      });
      // Check a cold client that sorts before the loaded one, as in Continue.
      state.appServerClients.unshift(makeClient("local", coldRequest));
      const proxy = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };

      const scan = await state.collectCodexNativeUsageLimitCandidates([
        { ...proxy, requestModel: target.thread.model },
      ]);
      expect(scan?.complete).toBe(scenario !== "unreadable");
      expect(scan?.candidates).toEqual([]);
      expect(scan?.mainChatProxyTurns ?? []).toEqual(
        ["matching failure", "missing model"].includes(scenario)
          ? [
              {
                ...proxy,
                model: target.thread.model,
                modelProvider: target.thread.modelProvider,
              },
            ]
          : [],
      );
      expect(scan?.staleProxyTurns).toBeUndefined();
      expect(scan?.completedProxyTurns).toBeUndefined();
      expect(
        coldRequest.mock.calls.filter(
          ([method]) => method === "thread/turns/list",
        ),
      ).toEqual(
        scenario === "worker"
          ? []
          : [
              [
                "thread/turns/list",
                {
                  threadId: target.thread.id,
                  cursor: null,
                  limit: 1,
                  sortDirection: "desc",
                  itemsView: "notLoaded",
                },
              ],
            ],
      );
    },
  );

  it("accepts a terminal loaded-session page when its cursor is omitted", async () => {
    const target = session("loaded-cursorless");
    const { state, request } = harness(target);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list") return { data: [target.thread.id] };
      return original(method, params);
    });

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(target);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it("does not complete persisted discovery when a non-empty page omits its cursor", async () => {
    const target = session("persisted-cursorless", "idle");
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-delivery",
    };
    const earlier = Array.from({ length: 32 }, (_, index) =>
      session(`persisted-earlier-${index}`, "idle"),
    );
    const { state, request } = harness(...earlier, target);
    const original = request.getMockImplementation()!;
    let omitCursor = true;
    request.mockImplementation(async (method, params) => {
      const response = await original(method, params);
      if (method === "thread/list" && params.cursor == null && omitCursor) {
        omitCursor = false;
        const { nextCursor: _nextCursor, ...cursorless } = response as Record<
          string,
          unknown
        >;
        return cursorless;
      }
      return response;
    });

    fail(target);
    const first = await state.collectCodexNativeUsageLimitCandidates();
    expect(first?.complete).toBe(false);

    const retry = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(retry).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it.each([
    { status: "active", turnStatus: "inProgress" },
    { status: "idle", turnStatus: "completed" },
  ])(
    "reconciles proxy turns when the latest turn is $turnStatus using one bounded read",
    async ({ status, turnStatus }) => {
      const replacement = session("replacement", status, turnStatus);
      const unrelated = Array.from({ length: 64 }, (_, index) =>
        session(`idle-${index}`, "idle"),
      );
      const missing = session("unlisted", "idle");
      const { state, request } = harness(...unrelated, replacement);
      const old = {
        threadId: replacement.thread.id,
        turnId: "displaced-turn",
        observedAtMs: Date.now(),
      };
      const same = { ...old, turnId: replacement.turn.id };
      const omitted = { ...old, threadId: missing.thread.id };
      const proxyTurns = [old, same, omitted];
      for (let poll = 0; poll < 2; poll++) {
        request.mockClear();
        expect(
          await state.collectCodexNativeUsageLimitCandidates(proxyTurns),
        ).toEqual({
          candidates: [],
          complete: true,
          staleProxyTurns: [old],
          ...(turnStatus === "completed"
            ? { completedProxyTurns: [same] }
            : {
                blockedProxyTurns: [same],
                unreadyTurns: [
                  {
                    threadId: same.threadId,
                    turnId: same.turnId,
                    readAtMs: expect.any(Number),
                  },
                ],
              }),
          unlistedProxyTurns: [omitted],
        });
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toEqual([
          [
            "thread/turns/list",
            {
              threadId: replacement.thread.id,
              cursor: null,
              limit: 1,
              sortDirection: "desc",
              itemsView: "notLoaded",
            },
          ],
        ]);
      }
    },
  );

  it.each([
    ["typed usage limit", true, 1],
    ["generic Desktop failure", true, 1],
    ["provider transport failure", true, 1],
    ["failed without an error", true, 1],
    ["interrupted without an error", false, 1],
    ["a long-running request", true, 1],
    ["model on the turn only", true, 1],
    ["model omitted from both", false, 1],
    ["attached chat", false, 0],
    ["worker chat", false, 0],
    ["a newer turn", false, 1],
    ["a future proxy epoch", false, 1],
    ["pending approval", false, 1],
    ["pending user input", false, 1],
    ["another client reports a worker", false, 1],
    ["another client reports a different model", false, 2],
  ] as const)(
    "verifies the exact proxy ticket for a settled main chat (%s)",
    async (scenario, recoverable, headReads) => {
      const target = session("proxy-main-chat");
      fail(target);
      const { state, request, makeClient } = harness(target);
      const original = request.getMockImplementation()!;
      const proxy = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs:
          Date.now() +
          (scenario === "a long-running request" ? -300_000 : 0) +
          (scenario === "a future proxy epoch" ? 300_000 : 0),
      };
      const metadata = {
        ...target.thread,
        ...(scenario === "attached chat"
          ? { attachedToThreadId: "parent" }
          : {}),
        ...(scenario === "worker chat" ? { agentRole: "worker" } : {}),
        ...(scenario === "pending approval" ? { pendingApproval: true } : {}),
        ...(scenario === "pending user input"
          ? { waitingOnUserInput: true }
          : {}),
        ...(scenario.startsWith("model ") ? { model: undefined } : {}),
      };
      const turn = {
        ...target.turn,
        ...(scenario === "a newer turn" ? { id: "replacement" } : {}),
        ...(scenario === "model on the turn only"
          ? { model: target.thread.model }
          : {}),
        ...(scenario === "provider transport failure"
          ? { error: { message: "The upstream connection timed out." } }
          : {}),
        ...(scenario === "failed without an error" ? { error: null } : {}),
        ...(scenario === "interrupted without an error"
          ? { error: null, status: "interrupted" }
          : {}),
        ...(scenario === "generic Desktop failure"
          ? {
              error: {
                message: "Something went wrong.",
                codexErrorInfo: "other",
                additionalDetails: null,
              },
            }
          : {}),
      };
      const read = async (method: string, params: Record<string, unknown>) => {
        if (method === "thread/read") return { thread: metadata };
        if (method === "thread/turns/list")
          return { data: [turn], nextCursor: null };
        return original(method, params);
      };
      request.mockImplementation(read);
      const peer = vi.fn(read);
      if (scenario.startsWith("another client")) {
        peer.mockImplementation(async (method, params) => {
          if (method === "thread/read")
            return {
              thread: {
                ...metadata,
                ...(scenario === "another client reports a worker"
                  ? { parentThreadId: "parent" }
                  : { model: "other-model" }),
              },
            };
          return read(method, params);
        });
        state.appServerClients.push(makeClient("local", peer));
      }
      const scan = await state.collectCodexNativeUsageLimitCandidates([proxy]);
      expectCompleteScan(scan).toEqual([]);
      expect(scan?.mainChatProxyTurns ?? []).toEqual(
        recoverable
          ? [
              {
                ...proxy,
                model: target.thread.model,
                modelProvider: target.thread.modelProvider,
              },
            ]
          : [],
      );
      expect(scan?.blockedProxyTurns ?? []).toEqual(
        [
          "interrupted without an error",
          "pending approval",
          "pending user input",
          "another client reports a different model",
        ].includes(scenario)
          ? [proxy]
          : [],
      );
      expect(scan?.conflictingThreadIds ?? []).toEqual(
        scenario === "attached chat" || scenario.includes("worker")
          ? [target.thread.id]
          : [],
      );
      expect(
        [...request.mock.calls, ...peer.mock.calls].filter(
          ([method]) => method === "thread/turns/list",
        ),
      ).toHaveLength(headReads);
    },
  );

  it.each<{
    scenario: string;
    requestModel?: string;
    threadPatch?: { model?: string; modelProvider?: string };
    turnModel?: string;
    peerPatch?: { model?: string; modelProvider?: string };
    recoverable?: boolean;
    blocked?: boolean;
    incomplete?: boolean;
    headReads: number;
  }>([
    {
      scenario: "a matching ticket with no prior running evidence",
      recoverable: true,
      headReads: 1,
    },
    {
      scenario: "two model-less peers on the same provider",
      peerPatch: {},
      recoverable: true,
      headReads: 2,
    },
    {
      scenario: "an invalid proxy model",
      requestModel: "https://example.invalid/model",
      headReads: 1,
    },
    {
      scenario: "an unknown proxy model",
      requestModel: "unknown",
      headReads: 1,
    },
    {
      scenario: "a different native thread model",
      blocked: true,
      threadPatch: { model: "other-model" },
      headReads: 1,
    },
    {
      scenario: "a different native turn model",
      blocked: true,
      turnModel: "other-model",
      headReads: 1,
    },
    {
      scenario: "a missing provider",
      threadPatch: { modelProvider: undefined },
      incomplete: true,
      headReads: 0,
    },
    {
      scenario: "an invalid provider",
      threadPatch: { modelProvider: "invalid provider" },
      incomplete: true,
      headReads: 0,
    },
    {
      scenario: "a peer reporting a different provider",
      blocked: true,
      peerPatch: { modelProvider: "other-provider" },
      headReads: 2,
    },
    {
      scenario: "a peer reporting a different model",
      blocked: true,
      peerPatch: { model: "other-model" },
      headReads: 2,
    },
  ])(
    "reconciles the trusted proxy model for a settled main chat ($scenario)",
    async ({
      requestModel,
      threadPatch,
      turnModel,
      peerPatch,
      recoverable,
      blocked,
      incomplete,
      headReads,
    }) => {
      const target = session("model-less-main-chat");
      fail(target, { message: "The upstream connection timed out." });
      const { state, request, makeClient } = harness(target);
      const original = request.getMockImplementation()!;
      const receipt = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const metadata = { ...target.thread, model: undefined, ...threadPatch };
      const read =
        (thread: { id: string; model?: string; modelProvider?: string }) =>
        async (method: string, params: Record<string, unknown>) => {
          if (method === "thread/read")
            return { thread: structuredClone(thread) };
          if (method === "thread/turns/list")
            return {
              data: [{ ...structuredClone(target.turn), model: turnModel }],
              nextCursor: null,
            };
          return original(method, params);
        };
      request.mockImplementation(read(metadata));
      const peer = vi.fn(read({ ...metadata, ...peerPatch }));
      if (peerPatch) state.appServerClients.push(makeClient("local", peer));
      const scan = await state.collectCodexNativeUsageLimitCandidates([
        { ...receipt, requestModel: requestModel ?? target.thread.model },
      ]);
      expect(scan).toEqual({
        candidates: [],
        complete: !incomplete,
        ...(blocked ? { blockedProxyTurns: [receipt] } : {}),
        ...(recoverable
          ? {
              mainChatProxyTurns: [
                {
                  ...receipt,
                  model: target.thread.model,
                  modelProvider: target.thread.modelProvider,
                },
              ],
            }
          : {}),
      });
      expect(
        [...request.mock.calls, ...peer.mock.calls].filter(
          ([method]) => method === "thread/turns/list",
        ),
      ).toHaveLength(headReads);
    },
  );

  it.each([
    {
      scenario: "user stop",
      error: { message: "Turn cancelled by user" },
      blocked: true,
    },
    {
      scenario: "uncertain response",
      error: { code: "cc_switch_response_pending" },
      blocked: true,
    },
    {
      scenario: "failed request with a missing local model",
      error: { message: "The upstream connection timed out." },
      blocked: false,
    },
  ])(
    "projects exact dissent instead of a local miss ($scenario)",
    async ({ error, blocked }) => {
      const target = session("peer-dissent");
      fail(target, error);
      const { state, request } = harness(target);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) =>
        method === "thread/read"
          ? { thread: { ...target.thread, model: undefined } }
          : original(method, params),
      );
      const receipt = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const scan = await state.collectCodexNativeUsageLimitCandidates([
        receipt,
      ]);
      expect(scan).toEqual({
        complete: true,
        candidates: [],
        ...(blocked ? { blockedProxyTurns: [receipt] } : {}),
      });
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(1);
    },
  );

  it("does not apply exact dissent to a ticket newer than the metadata read or added mid-scan", async () => {
    vi.useFakeTimers();
    try {
      const target = session("dissent-epoch");
      fail(target, { message: "Turn cancelled by user" });
      const { state, request } = harness(target);
      const original = request.getMockImplementation()!;
      let releaseMetadata!: () => void;
      const metadataReady = new Promise<void>((resolve) => {
        releaseMetadata = resolve;
      });
      let sawMetadata!: () => void;
      const readingMetadata = new Promise<void>((resolve) => {
        sawMetadata = resolve;
      });
      request.mockImplementation(async (method, params) => {
        if (method === "thread/read") {
          sawMetadata();
          await metadataReady;
        }
        return original(method, params);
      });
      const receipt = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const newer = { ...receipt, observedAtMs: receipt.observedAtMs + 1 };
      const initial = state.collectCodexNativeUsageLimitCandidates([
        { ...receipt, requestModel: target.thread.model },
        { ...newer, requestModel: target.thread.model },
      ]);
      await readingMetadata;
      await vi.advanceTimersByTimeAsync(1);
      const changedModel = state.collectCodexNativeUsageLimitCandidates([
        { ...receipt, requestModel: "other-model" },
      ]);
      releaseMetadata();
      expect(await initial).toEqual({
        complete: true,
        candidates: [],
        blockedProxyTurns: [receipt],
      });
      expect(await changedModel).toEqual({ complete: true, candidates: [] });
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("drops an exact proxy blocker when the shared scan outlasts its head read", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(1_700_000_000_000);
      const target = session("expiring-proxy-blocker");
      fail(target, { message: "Turn cancelled by user" });
      const slow = session("slow-metadata");
      const { state, request } = harness(target, slow);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (
          params.threadId === slow.thread.id &&
          (method === "thread/read" || method === "thread/turns/list")
        )
          await new Promise((resolve) => setTimeout(resolve, 2_000));
        return original(method, params);
      });
      const receipt = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const poll = () =>
        state.collectCodexNativeUsageLimitCandidates(
          [receipt],
          "expiring-proxy-blocker-scan",
        );
      const initial = poll();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await initial).toEqual({
        ...incompleteScan(),
        scanInProgress: true,
        blockedProxyTurns: [receipt],
      });

      // Age the head read without firing the other thread's RPC deadline.
      vi.setSystemTime(receipt.observedAtMs + 30_001);
      const expired = poll();
      await vi.advanceTimersByTimeAsync(1_000);
      expect(await expired).toEqual({ candidates: [], complete: true });
      expect(
        request.mock.calls.filter(
          ([method, params]) =>
            method === "thread/turns/list" &&
            params.threadId === target.thread.id,
        ),
      ).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("withdraws a prior candidate that belongs to a child chat even during a partial scan", async () => {
    const target = session("ownership-changed");
    const unrelated = session("unrelated-read");
    const { state, request } = harness(target, unrelated);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(target);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([expect.objectContaining({ threadId: target.thread.id })]);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/read") {
        if (params.threadId === unrelated.thread.id) throw new Error("Busy");
        return { thread: { ...target.thread, parentThreadId: "parent" } };
      }
      return original(method, params);
    });
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
      ...incompleteScan(),
      conflictingThreadIds: [target.thread.id],
    });
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();
  });

  it("reports an exact worker exclusion from a peer with no prior candidate or proxy failure", async () => {
    const mainChats = ["main-one", "main-two", "main-three"].map((id) =>
      session(id),
    );
    const childIds = ["worker", "attached-chat"];
    const legacyCopies = childIds.map((id) => session(id));
    const reportingRenderer = harness(...mainChats, ...legacyCopies);
    await reportingRenderer.state.collectCodexNativeUsageLimitCandidates();
    for (const target of [...mainChats, ...legacyCopies]) fail(target);
    const reported =
      await reportingRenderer.state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(reported).toHaveLength(5);

    const worker = session(childIds[0]);
    Object.assign(worker.thread, { parentThreadId: "parent" });
    const attached = session(childIds[1]);
    Object.assign(attached.thread, { attachedToThreadId: "parent" });
    const unknown = session("unknown");
    Object.assign(unknown.thread, { source: "unknown" });
    const unreadable = session("unrelated-unreadable");
    const { state, request } = harness(worker, attached, unknown, unreadable);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/read" && params.threadId === unreadable.thread.id)
        throw new Error("Unrelated thread read failed");
      return original(method, params);
    });

    const peer = await state.collectCodexNativeUsageLimitCandidates();
    expect(peer).toEqual({
      ...incompleteScan(),
      conflictingThreadIds: childIds,
    });
    expect(
      request.mock.calls.some(([method]) => method === "thread/turns/list"),
    ).toBe(false);
  });

  it("keeps worker exclusions while reusing a completed listing without extra thread reads", async () => {
    const worker = session("worker");
    Object.assign(worker.thread, { agentRole: "worker" });
    const { state, request } = harness(worker);
    const scanId = "worker-exclusion-scan";

    for (let poll = 0; poll < 3; poll++) {
      expect(
        await state.collectCodexNativeUsageLimitCandidates([], scanId),
      ).toEqual({
        complete: true,
        candidates: [],
        conflictingThreadIds: [worker.thread.id],
      });
    }
    expect(
      request.mock.calls.filter(([method]) => method === "thread/read"),
    ).toEqual([
      ["thread/read", { threadId: worker.thread.id, includeTurns: false }],
    ]);
  });

  it.each([
    ["native", "active"],
    ["native", "pending approval"],
    ["native", "pending requests"],
    ["native", "malformed pending state"],
    ["proxy", "active"],
    ["proxy", "pending approval"],
    ["proxy", "pending requests"],
    ["proxy", "malformed pending state"],
    ["proxy", "unreadable peer"],
    ["proxy", "pending with unreadable peer"],
    ["proxy", "peer disagrees"],
    ["proxy", "future ticket"],
  ] as const)(
    "reconciles a previously eligible %s main chat during a partial scan (%s)",
    async (kind, transition) => {
      vi.useFakeTimers();
      try {
        const target = session("recovery-head");
        const unrelated = session("unrelated");
        const { state, request, makeClient } = harness(target, unrelated);
        const original = request.getMockImplementation()!;
        const failedProxy = {
          threadId: target.thread.id,
          turnId: target.turn.id,
          observedAtMs: Date.now(),
        };
        const proxy = kind === "proxy" ? [failedProxy] : [];
        if (kind === "native")
          await state.collectCodexNativeUsageLimitCandidates();
        fail(target);
        const expectEligible = (scan: Scan | null) => {
          if (kind === "native")
            expect(scan?.candidates).toEqual([
              expect.objectContaining({
                threadId: target.thread.id,
                turnId: target.turn.id,
              }),
            ]);
          else
            expect(scan?.mainChatProxyTurns).toEqual([
              {
                ...failedProxy,
                model: target.thread.model,
                modelProvider: target.thread.modelProvider,
              },
            ]);
        };
        expectEligible(
          await state.collectCodexNativeUsageLimitCandidates(proxy),
        );

        await vi.advanceTimersByTimeAsync(1);
        const peerDisagrees = transition === "peer disagrees";
        const peerUnreadable =
          transition === "unreadable peer" ||
          transition === "pending with unreadable peer";
        let blocked = true;
        const read = async (
          method: string,
          params: Record<string, unknown>,
          isPeer: boolean,
        ) => {
          if (
            method === "thread/read" &&
            params.threadId === unrelated.thread.id
          )
            throw new Error("Unrelated read made the scan partial");
          if (blocked && params.threadId === target.thread.id) {
            if (isPeer && peerUnreadable)
              throw new Error("Owning peer cannot read this chat");
            if (transition === "unreadable peer")
              return original(method, params);
            if (!isPeer || !peerDisagrees) {
              if (method === "thread/read") {
                const thread = { ...target.thread };
                if (transition === "active")
                  return { thread: { ...thread, status: { type: "active" } } };
                if (transition === "malformed pending state")
                  return { thread: { ...thread, pendingApproval: "unknown" } };
                if (transition === "pending requests")
                  return {
                    thread: { ...thread, pendingRequests: [{ id: "request" }] },
                  };
                return { thread: { ...thread, pendingApproval: true } };
              }
              if (method === "thread/turns/list" && transition === "active")
                return {
                  data: [{ ...target.turn, status: "inProgress" }],
                  nextCursor: null,
                };
            }
          }
          return original(method, params);
        };
        request.mockImplementation((method, params) =>
          read(method, params, false),
        );
        if (peerDisagrees || peerUnreadable)
          state.appServerClients.push(
            makeClient(
              "local",
              vi.fn((method, params) => read(method, params, true)),
            ),
          );
        const currentProxy =
          transition === "future ticket"
            ? [{ ...failedProxy, observedAtMs: Date.now() + 1 }]
            : proxy;
        const expectedUnready =
          transition === "active" ||
          transition === "pending approval" ||
          transition === "pending requests";
        expect(
          await state.collectCodexNativeUsageLimitCandidates(currentProxy),
        ).toEqual({
          ...incompleteScan(),
          ...(kind === "proxy" &&
          !["unreadable peer", "future ticket"].includes(transition)
            ? { blockedProxyTurns: [failedProxy] }
            : {}),
          ...(expectedUnready
            ? {
                unreadyTurns: [
                  {
                    threadId: target.thread.id,
                    turnId: target.turn.id,
                    readAtMs: Date.now(),
                  },
                ],
              }
            : {}),
        });

        blocked = false;
        expectEligible(
          await state.collectCodexNativeUsageLimitCandidates(proxy),
        );
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it.each([
    "completed",
    "failed",
    "inProgress",
    "pending approval",
    "inconsistent model",
    "unreadable",
  ])(
    "displaces a completed exact proxy turn only if its peer confirms it (%s)",
    async (peerStatus) => {
      const target = session("shared-completed", "idle", "completed");
      const { state, makeClient, request } = harness(target);
      const original = request.getMockImplementation()!;
      const peerRequest = vi.fn(async (method, params) => {
        if (method === "thread/read" && peerStatus === "inProgress")
          return {
            thread: { ...target.thread, status: { type: "active" } },
          };
        if (method === "thread/read" && peerStatus === "pending approval")
          return { thread: { ...target.thread, pendingApproval: true } };
        if (method === "thread/turns/list") {
          if (peerStatus === "unreadable") throw new Error("Peer unavailable");
          return {
            data: [
              {
                ...target.turn,
                status: ["failed", "inProgress"].includes(peerStatus)
                  ? peerStatus
                  : "completed",
                error: peerStatus === "failed" ? dailyUsageLimit : null,
                ...(peerStatus === "inconsistent model"
                  ? { model: "other-model" }
                  : {}),
              },
            ],
            nextCursor: null,
          };
        }
        return original(method, params);
      });
      state.appServerClients.push(makeClient("local", peerRequest));
      const proxy = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      expect(
        await state.collectCodexNativeUsageLimitCandidates([proxy]),
      ).toEqual({
        candidates: [],
        complete: peerStatus !== "unreadable",
        ...(peerStatus === "completed"
          ? { completedProxyTurns: [proxy] }
          : { blockedProxyTurns: [proxy] }),
      });
    },
  );

  it("keeps a completed exact proxy turn when an unrelated thread makes the scan incomplete", async () => {
    const target = session("completed", "idle", "completed");
    const unrelated = session("unreadable", "idle", "completed");
    const { state, request } = harness(target, unrelated);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/read" && params.threadId === unrelated.thread.id)
        throw new Error("Fixture thread unavailable");
      return original(method, params);
    });
    const proxy = {
      threadId: target.thread.id,
      turnId: target.turn.id,
      observedAtMs: Date.now(),
    };
    expect(await state.collectCodexNativeUsageLimitCandidates([proxy])).toEqual(
      {
        ...incompleteScan(),
        blockedProxyTurns: [proxy],
      },
    );
    expect(request.mock.calls).toContainEqual([
      "thread/turns/list",
      expect.objectContaining({ threadId: target.thread.id }),
    ]);
  });

  it("requires a strictly newer recorded owner action to displace the same proxy turn", async () => {
    vi.useFakeTimers();
    try {
      const stopped = session("stopped", "idle", "failed");
      fail(stopped);
      const { state, rememberAction } = harness(stopped);
      const proxy = {
        threadId: stopped.thread.id,
        turnId: stopped.turn.id,
        observedAtMs: Date.now(),
      };
      rememberAction("turn/interrupt", { threadId: proxy.threadId });
      expect(
        await state.collectCodexNativeUsageLimitCandidates([proxy]),
      ).toEqual({
        candidates: [],
        complete: true,
        mainChatProxyTurns: [
          {
            ...proxy,
            model: stopped.thread.model,
            modelProvider: stopped.thread.modelProvider,
          },
        ],
      });
      await vi.advanceTimersByTimeAsync(1);
      rememberAction("turn/interrupt", { threadId: proxy.threadId });
      expect(
        await state.collectCodexNativeUsageLimitCandidates([proxy]),
      ).toEqual({ candidates: [], complete: true, staleProxyTurns: [proxy] });
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["active", "notLoaded"])(
    "waits for consistent loaded metadata before replacing proxy evidence when status is %s",
    async (status) => {
      const replacement = session("replacement", status, "completed");
      const { state, request } = harness(replacement);
      const old = {
        threadId: replacement.thread.id,
        turnId: "displaced-turn",
        observedAtMs: Date.now(),
      };
      expect(await state.collectCodexNativeUsageLimitCandidates([old])).toEqual(
        { candidates: [], complete: true },
      );
      if (status === "notLoaded")
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toHaveLength(0);
      replacement.thread.status = { type: "idle" };
      expect(await state.collectCodexNativeUsageLimitCandidates([old])).toEqual(
        { candidates: [], complete: true, staleProxyTurns: [old] },
      );
    },
  );

  it("harvests a proxy-only latest read after returning at the bridge deadline", async () => {
    vi.useFakeTimers();
    try {
      const stalled = Array.from({ length: 16 }, (_, index) =>
        session(`stalled-${index}`, "idle", "completed"),
      );
      const replacement = session("replacement", "idle", "completed");
      const { state, request } = harness(...stalled, replacement);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (
          method === "thread/read" &&
          params.threadId !== replacement.thread.id
        )
          await new Promise((resolve) => setTimeout(resolve, 2_000));
        return original(method, params);
      });
      const old = {
        threadId: replacement.thread.id,
        turnId: "displaced-turn",
        observedAtMs: Date.now(),
      };
      const scan = state.collectCodexNativeUsageLimitCandidates([old]);
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await scan).toEqual(incompleteScan());
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(0);

      const pending = state.collectCodexNativeUsageLimitCandidates([old]);
      await vi.advanceTimersByTimeAsync(1_000);
      expect(await pending).toEqual({
        candidates: [],
        complete: true,
        staleProxyTurns: [old],
      });
      expect(
        request.mock.calls.filter(
          ([method]) => method === "thread/loaded/list",
        ),
      ).toHaveLength(1);
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toEqual([
        [
          "thread/turns/list",
          expect.objectContaining({ threadId: old.threadId }),
        ],
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("uses proxy usage-limit evidence that arrives during a pending scan", async () => {
    vi.useFakeTimers();
    try {
      const head = session("late-proxy", "active", "inProgress");
      const stalled = Array.from({ length: 16 }, (_, index) =>
        session(`stalled-late-proxy-${index}`, "idle", "completed"),
      );
      const { state, request, rememberAction } = harness(
        ...stalled.slice(0, 8),
        head,
        ...stalled.slice(8),
      );
      rememberAction("turn/start", {
        threadId: head.thread.id,
        model: "request-model",
      });
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/read" && params.threadId !== head.thread.id)
          return new Promise(() => {});
        return original(method, params);
      });

      const firstPoll = state.collectCodexNativeUsageLimitCandidates();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await firstPoll).toEqual(incompleteScan());

      fail(head);
      const proxy = {
        threadId: head.thread.id,
        turnId: head.turn.id,
        observedAtMs: Date.now(),
      };
      const pending = state.collectCodexNativeUsageLimitCandidates([proxy]);
      await vi.advanceTimersByTimeAsync(2_000);
      expect(await pending).toEqual(incompleteScan());

      request.mockImplementation(original);
      expect(
        await state.collectCodexNativeUsageLimitCandidates([proxy]),
      ).toEqual({
        candidates: [expect.objectContaining({ threadId: head.thread.id })],
        complete: true,
        mainChatProxyTurns: [
          {
            ...proxy,
            model: head.thread.model,
            modelProvider: head.thread.modelProvider,
          },
        ],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("checks persisted peers before accepting a proxy ticket added after discovery", async () => {
    const target = session("late-proxy-persisted-peer", "idle", "failed");
    target.turn.error = {
      message: "An error occurred.",
      codexErrorInfo: "other",
      additionalDetails: null,
    };
    const stalled = Array.from({ length: 8 }, (_, index) =>
      session(`stalled-before-proxy-peer-${index}`, "idle", "completed"),
    );
    const { state, request, makeClient } = harness(...stalled, target);
    const original = request.getMockImplementation()!;
    let releaseReads!: () => void;
    const gate = new Promise<void>((resolve) => {
      releaseReads = resolve;
    });
    let allWorkersBlocked!: () => void;
    const workersBlocked = new Promise<void>((resolve) => {
      allWorkersBlocked = resolve;
    });
    let blocked = 0;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/read" && params.threadId !== target.thread.id) {
        if (++blocked === stalled.length) allWorkersBlocked();
        await gate;
      }
      return original(method, params);
    });
    let peerAgrees = false;
    const peerRequest = vi.fn(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      if (method === "thread/list")
        return { data: [target.thread], readStates: {}, nextCursor: null };
      if (method === "thread/turns/list" && !peerAgrees)
        return { data: [{ ...target.turn, id: "conflicting-peer-head" }] };
      return original(method, params);
    });
    state.appServerClients.push(makeClient("local", peerRequest));

    const initial = state.collectCodexNativeUsageLimitCandidates();
    await workersBlocked;
    const proxy = {
      threadId: target.thread.id,
      turnId: target.turn.id,
      observedAtMs: Date.now(),
    };
    const joined = state.collectCodexNativeUsageLimitCandidates([proxy]);
    releaseReads();
    expect(await initial).toEqual({ candidates: [], complete: true });
    expect(await joined).toEqual({ candidates: [], complete: true });
    const peerHeadReads = () =>
      peerRequest.mock.calls.filter(
        ([method]) => method === "thread/turns/list",
      );
    expect(peerHeadReads()).toEqual([
      [
        "thread/turns/list",
        expect.objectContaining({ threadId: target.thread.id, limit: 1 }),
      ],
    ]);

    peerAgrees = true;
    expect(await state.collectCodexNativeUsageLimitCandidates([proxy])).toEqual(
      {
        candidates: [],
        complete: true,
        mainChatProxyTurns: [
          {
            ...proxy,
            model: target.thread.model,
            modelProvider: target.thread.modelProvider,
          },
        ],
      },
    );
    expect(peerHeadReads()).toHaveLength(2);
  });

  it("preserves an unrelated eligible chat when a late ticket meets a malformed peer listing", async () => {
    const ready = session("otherwise-verified-native", "idle", "failed");
    fail(ready);
    ready.readState = {
      firstUnread: { type: "turn", turnId: ready.turn.id },
      revision: "exact-delivery",
    };
    const waiting = Array.from({ length: 7 }, (_, index) =>
      session(`wait-before-coalescing-${index}`, "idle", "completed"),
    );
    const late = session("late-ticket-with-malformed-peer", "idle", "failed");
    fail(late);
    const { state, request, makeClient } = harness(ready, ...waiting, late);
    const original = request.getMockImplementation()!;
    let releaseReads!: () => void;
    const gate = new Promise<void>((resolve) => {
      releaseReads = resolve;
    });
    let allWorkersBlocked!: () => void;
    const workersBlocked = new Promise<void>((resolve) => {
      allWorkersBlocked = resolve;
    });
    let blocked = 0;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/read" && params.threadId !== late.thread.id) {
        if (++blocked === waiting.length + 1) allWorkersBlocked();
        await gate;
      }
      return original(method, params);
    });
    const peerRequest = vi.fn(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      if (method === "thread/list") return { data: null };
      return original(method, params);
    });
    state.appServerClients.push(makeClient("local", peerRequest));

    const first = state.collectCodexNativeUsageLimitCandidates();
    await workersBlocked;
    const joined = state.collectCodexNativeUsageLimitCandidates([
      {
        threadId: late.thread.id,
        turnId: late.turn.id,
        observedAtMs: Date.now(),
      },
    ]);
    releaseReads();
    const expected = incompleteScan([
      expect.objectContaining({ threadId: ready.thread.id }),
    ]);
    expect(await first).toEqual(expected);
    expect(await joined).toEqual(expected);
  });

  it.each(["turn ID", "request timestamp"])(
    "rechecks a proxy candidate whose %s changes during a pending scan",
    async (changedField) => {
      vi.useFakeTimers();
      try {
        const head = session("head", "idle", "completed");
        const stalled = Array.from({ length: 16 }, (_, index) =>
          session(`stalled-${index}`, "idle", "completed"),
        );
        const { state, request } = harness(head, ...stalled);
        const original = request.getMockImplementation()!;
        request.mockImplementation(async (method, params) => {
          if (method === "thread/read" && params.threadId !== head.thread.id)
            return new Promise(() => {});
          return original(method, params);
        });
        const observedAtMs = Date.now() - 100;
        const initial = {
          threadId: head.thread.id,
          turnId: "displaced-turn",
          observedAtMs,
        };
        const updated =
          changedField === "turn ID"
            ? { ...initial, turnId: "replacement-turn" }
            : { ...initial, observedAtMs: observedAtMs + 1 };
        const initialScan = state.collectCodexNativeUsageLimitCandidates([
          initial,
        ]);
        await vi.advanceTimersByTimeAsync(3_000);
        expect(await initialScan).toEqual({
          candidates: [],
          complete: false,
          staleProxyTurns: [initial],
        });

        // The error was registered after the head read, but its proxy request
        // began before that read. The timestamp alone cannot fence the scan.
        head.turn.id = updated.turnId;
        fail(head);
        const joinedScan = state.collectCodexNativeUsageLimitCandidates([
          updated,
        ]);
        await vi.advanceTimersByTimeAsync(2_000);
        expect(await joinedScan).toEqual(incompleteScan());
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toHaveLength(1);

        request.mockImplementation(original);
        expect(
          await state.collectCodexNativeUsageLimitCandidates([updated]),
        ).toEqual({
          candidates: [],
          complete: true,
          mainChatProxyTurns: [
            {
              ...updated,
              model: head.thread.model,
              modelProvider: head.thread.modelProvider,
            },
          ],
        });
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toHaveLength(2);
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it.each(["differing heads", "unreadable head", "unreadable enumeration"])(
    "withholds stale proxy evidence when local clients have %s",
    async (ambiguity) => {
      const replacement = session("shared", "idle", "completed");
      const { state, makeClient, request } = harness(replacement);
      const peerRequest = vi.fn(async (method, params) => {
        if (
          (ambiguity === "unreadable enumeration" &&
            method === "thread/loaded/list") ||
          (ambiguity === "unreadable head" && method === "thread/turns/list")
        )
          throw new Error("Fixture peer unavailable");
        if (method === "thread/turns/list")
          return {
            data: [{ ...replacement.turn, id: "other-head" }],
            nextCursor: null,
          };
        return request.getMockImplementation()!(method, params);
      });
      state.appServerClients.push(makeClient("local", peerRequest));
      const scan = await state.collectCodexNativeUsageLimitCandidates([
        {
          threadId: replacement.thread.id,
          turnId: "displaced-turn",
          observedAtMs: Date.now(),
        },
      ]);
      expect(scan).toEqual({
        candidates: [],
        complete: ambiguity === "differing heads",
      });
    },
  );

  it.each([
    {
      name: "an in-progress acknowledgement",
      acknowledgedStatus: "inProgress",
      interrupted: false,
      eligible: true,
      model: "request-model",
    },
    {
      name: "an in-progress acknowledgement without a model",
      acknowledgedStatus: "inProgress",
      interrupted: false,
      eligible: true,
      model: null,
    },
    {
      name: "a terminal acknowledgement",
      acknowledgedStatus: "failed",
      interrupted: false,
      eligible: false,
      model: "request-model",
    },
    {
      name: "an acknowledgement after a newer stop",
      acknowledgedStatus: "inProgress",
      interrupted: true,
      eligible: false,
      model: "request-model",
    },
  ])(
    "uses $name only with current activity evidence",
    async ({ acknowledgedStatus, interrupted, eligible, model }) => {
      const target = session("repeat");
      Object.assign(target.thread, { model });
      const { state, startTurn, rememberAction } = harness(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(target);
      const [first] =
        (await state.collectCodexNativeUsageLimitCandidates())?.candidates ??
        [];
      expect(first.turnId).toBe("repeat-turn");
      expect(first.model).toBe(model);

      startTurn.mockImplementationOnce(async () => {
        target.turn.id = "continued-turn";
        const acknowledgement = {
          threadId: target.thread.id,
          turn: { id: target.turn.id, status: acknowledgedStatus },
        };
        if (interrupted)
          rememberAction("turn/interrupt", { threadId: target.thread.id });
        fail(target);
        return acknowledgement;
      });
      const { started, jobId } = state.startCodexUsageLimitContinuation(
        first.threadId,
        "resume-first-turn",
        first.model,
        first.observedAtMs,
        first.turnId,
        true,
      );
      expect(started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "prepared",
        }),
      );
      expect(state.confirmCodexContinuation(jobId).started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "confirmed",
        }),
      );
      expect(state.commitCodexContinuation(jobId).started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "completed",
          submitted: true,
          turnId: "continued-turn",
        }),
      );
      expect(startTurn).toHaveBeenCalledTimes(1);
      expect(startTurn).toHaveBeenCalledWith({
        threadId: first.threadId,
        input: [{ type: "text", text: "continue" }],
      });
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(
        eligible
          ? [
              {
                ...first,
                turnId: "continued-turn",
                observedAtMs: expect.any(Number),
              },
            ]
          : [],
      );
    },
  );

  it("uses exact verified start acknowledgements for turns that end between scans", async () => {
    const first = session("first");
    const second = session("second");
    const { state, rememberAction, captureTurnStart, request } = harness(
      first,
      second,
    );
    for (const target of [first, second]) {
      const params = { threadId: target.thread.id, model: target.thread.model };
      rememberAction("turn/start", params);
      const observe = captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        params,
      );
      expect(observe).toBeTypeOf("function");
      observe?.({ turn: structuredClone(target.turn) });
      fail(target);
    }
    expect(request).not.toHaveBeenCalled();
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual(
      [first, second].map(({ thread, turn }) => ({
        threadId: thread.id,
        turnId: turn.id,
        model: thread.model,
        modelProvider: thread.modelProvider,
        observedAtMs: expect.any(Number),
      })),
    );
  });

  it.each([false, true])(
    "binds secondary-client activity through commit (client replaced: %s)",
    async (replaceClient) => {
      const target = session("secondary");
      const {
        state,
        request,
        startTurn,
        rememberAction,
        captureTurnStart,
        makeClient,
      } = harness(target);
      const secondaryRequest = vi.fn(request.getMockImplementation()!);
      const secondary = makeClient("local", secondaryRequest);
      const primary = state.appServerClients[0];
      state.appServerClients = [primary, secondary];
      request.mockImplementation(async (method) =>
        method === "thread/list"
          ? { data: [], readStates: {}, nextCursor: null }
          : { data: [], nextCursor: null },
      );

      const params = { threadId: target.thread.id, model: target.thread.model };
      rememberAction("turn/start", params);
      const observe = captureTurnStart(secondary, "turn/start", params);
      expect(observe).toBeTypeOf("function");
      observe?.({ turn: structuredClone(target.turn) });
      fail(target);

      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expectCompleteScan(scan).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
      expect(request.mock.calls.map(([method]) => method)).toEqual([
        "thread/loaded/list",
        "thread/list",
      ]);
      expect(
        secondaryRequest.mock.calls.map(([method, args]) => [
          method,
          args.threadId,
        ]),
      ).toEqual([
        ["thread/loaded/list", undefined],
        ["thread/list", undefined],
        ["thread/read", target.thread.id],
        ["thread/turns/list", target.thread.id],
      ]);

      const [candidate] = scan?.candidates ?? [];
      const { started, jobId } = state.startCodexUsageLimitContinuation(
        candidate.threadId,
        "continue-secondary",
        candidate.model,
        candidate.observedAtMs,
        candidate.turnId,
        true,
      );
      expect(started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "prepared",
        }),
      );
      expect(state.confirmCodexContinuation(jobId).started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "confirmed",
        }),
      );

      if (replaceClient) {
        state.appServerClients = [
          primary,
          makeClient("local", secondaryRequest),
        ];
        expect(
          state.getCodexNativeUsageLimitCandidate(
            candidate.threadId,
            candidate.turnId,
          ),
        ).toBeNull();
      }
      startTurn.mockResolvedValue({
        turn: { id: "continued", status: "inProgress" },
      });
      expect(state.commitCodexContinuation(jobId).started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "completed",
          submitted: !replaceClient,
          mutationAttempted: !replaceClient,
        }),
      );
      expect(startTurn).toHaveBeenCalledTimes(replaceClient ? 0 : 1);
      if (!replaceClient)
        expect(startTurn).toHaveBeenCalledWith({
          threadId: target.thread.id,
          input: [{ type: "text", text: "continue" }],
        });
      expect(request).toHaveBeenCalledTimes(2);
    },
  );

  it.each([1, 64])(
    "discovers active turns on both clients with %i overlapping thread IDs",
    async (sharedCount) => {
      const primary = session("primary");
      const secondary = session("secondary");
      const shared = Array.from({ length: sharedCount }, (_, index) =>
        session(`shared-${index}`, index === 0 ? "active" : "idle"),
      );
      const { state, request, makeClient } = harness(
        primary,
        secondary,
        ...shared,
      );
      const original = request.getMockImplementation()!;
      let secondaryLoaded = true;
      const listThreads = (
        sessions: Session[],
        params: Record<string, unknown>,
      ) => {
        const start = Number(params.cursor ?? 0);
        const end = start + Number(params.limit);
        return {
          data: sessions.slice(start, end).map(({ thread }) => thread.id),
          nextCursor: end < sessions.length ? String(end) : null,
        };
      };
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return listThreads([primary, ...shared], params);
        if (method === "thread/read" && params.threadId === shared[0].thread.id)
          return { thread: { ...shared[0].thread, status: { type: "idle" } } };
        return original(method, params);
      });
      const secondaryRequest = vi.fn(
        async (method: string, params: Record<string, unknown>) =>
          method === "thread/loaded/list"
            ? listThreads(
                secondaryLoaded
                  ? [primary, secondary, ...shared]
                  : [primary, ...shared],
                params,
              )
            : original(method, params),
      );
      state.appServerClients.push(makeClient("local", secondaryRequest));

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(primary);
      fail(secondary);
      fail(shared[0]);
      for (const loaded of [true, true, false]) {
        secondaryLoaded = loaded;
        request.mockClear();
        secondaryRequest.mockClear();
        const candidates = loaded
          ? [primary, shared[0], secondary]
          : [primary, shared[0]];
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual(
          candidates.map(({ thread, turn }) =>
            expect.objectContaining({ threadId: thread.id, turnId: turn.id }),
          ),
        );
        const expectReads = (
          calls: typeof request.mock.calls,
          method: string,
          sessions: Session[],
        ) => {
          const reads = calls.filter(([name]) => name === method);
          expect(reads.map(([, params]) => params.threadId).sort()).toEqual(
            sessions.map(({ thread }) => thread.id).sort(),
          );
          expect(
            reads.every(([, params]) =>
              method === "thread/read"
                ? params.includeTurns === false
                : params.limit === 1 && params.itemsView === "notLoaded",
            ),
          ).toBe(true);
        };
        const secondaryOnly = loaded ? [secondary] : [];
        expectReads(request.mock.calls, "thread/read", [primary, ...shared]);
        expectReads(secondaryRequest.mock.calls, "thread/read", [
          primary,
          ...shared,
          ...secondaryOnly,
        ]);
        expectReads(request.mock.calls, "thread/turns/list", [
          primary,
          shared[0],
        ]);
        expectReads(secondaryRequest.mock.calls, "thread/turns/list", [
          primary,
          shared[0],
          ...secondaryOnly,
        ]);
        expect(
          state.getCodexNativeUsageLimitCandidate(
            shared[0].thread.id,
            shared[0].turn.id,
            state.appServerClients[0],
          ),
        ).toBeNull();
        expect(
          state.getCodexNativeUsageLimitCandidate(
            shared[0].thread.id,
            shared[0].turn.id,
            state.appServerClients[1],
          ),
        ).toEqual(expect.objectContaining({ threadId: shared[0].thread.id }));
      }
    },
  );

  it.each([
    ["cold", "matching head"],
    ["cold", "different head"],
    ["cold", "completed head"],
    ["cold", "user-stopped head"],
    ["cold", "pending work"],
    ["cold", "pending work with an unread receipt"],
    ["cold", "no loaded owner"],
    ["persisted", "matching head"],
    ["persisted", "completed head"],
    ["loaded", "matching head"],
    ["loaded", "pending work"],
    ["loaded", "pending work with an unread receipt"],
  ] as const)(
    "reconciles a native-only failure with a %s peer: %s",
    async (peerKind, scenario) => {
      const primary = session("native-peer");
      const peer = session(primary.thread.id);
      fail(peer);
      if (peerKind !== "loaded") peer.thread.status.type = "notLoaded";
      if (scenario === "different head") peer.turn.id = "replacement-turn";
      if (scenario === "completed head") peer.turn.status = "completed";
      if (scenario === "user-stopped head") {
        peer.turn.status = "interrupted";
        peer.turn.error = { message: "Stopped by user" };
      }
      if (scenario.startsWith("pending work"))
        Object.assign(peer.thread, { pendingApproval: true });
      if (scenario === "pending work with an unread receipt")
        peer.readState = {
          firstUnread: { type: "turn", turnId: peer.turn.id },
          revision: "pending-peer-unread",
        };
      const { state, request, makeClient } = harness(primary);
      const readPeer = vi.fn(async (method, params) => {
        if (peerKind === "persisted" && method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        if (peerKind === "persisted" && method === "thread/list")
          return { data: [peer.thread], readStates: {}, nextCursor: null };
        if (method === "thread/read")
          return { thread: peer.thread, readState: peer.readState };
        if (method === "thread/turns/list")
          return { data: [peer.turn], nextCursor: null };
        return request(method, params);
      });
      const ownerClient = state.appServerClients[0];
      const peerClient = makeClient("local", readPeer);
      state.appServerClients.unshift(peerClient);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(primary);
      if (scenario === "no loaded owner")
        primary.thread.status.type = "notLoaded";
      readPeer.mockClear();
      const scan = await state.collectCodexNativeUsageLimitCandidates();
      const wanted = expect.objectContaining({
        threadId: primary.thread.id,
        turnId: primary.turn.id,
      });
      expectCompleteScan(scan).toEqual(
        scenario === "matching head" ? [wanted] : [],
      );
      const lookup = (client: typeof ownerClient) =>
        state.getCodexNativeUsageLimitCandidate(
          primary.thread.id,
          primary.turn.id,
          client,
        );
      expect(lookup(ownerClient)).toEqual(
        scenario === "matching head" ? wanted : null,
      );
      expect(lookup(peerClient)).toBeNull();
      expect(
        readPeer.mock.calls.filter(
          ([method]) => method === "thread/turns/list",
        ),
      ).toEqual(
        scenario === "no loaded owner"
          ? []
          : [
              [
                "thread/turns/list",
                {
                  threadId: primary.thread.id,
                  cursor: null,
                  limit: 1,
                  sortDirection: "desc",
                  itemsView: "notLoaded",
                },
              ],
            ],
      );
      if (scenario.startsWith("pending work")) {
        Object.assign(peer.thread, { pendingApproval: false });
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual([wanted]);
      }
    },
  );

  it("withholds a shared thread with a conflicting latest turn on another client", async () => {
    const primary = session("shared");
    const secondary = session("shared");
    secondary.turn.id = "other-turn";
    const { state, request, makeClient } = harness(primary);
    state.appServerClients.push(
      makeClient(
        "local",
        vi.fn(async (method, params) => {
          if (method === "thread/read") return { thread: secondary.thread };
          if (method === "thread/turns/list")
            return { data: [secondary.turn], nextCursor: null };
          return request(method, params);
        }),
      ),
    );
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);

    fail(primary);
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
      complete: true,
      candidates: [],
      conflictingThreadIds: [primary.thread.id],
    });
    fail(secondary);
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
      complete: true,
      candidates: [],
      conflictingThreadIds: [primary.thread.id],
    });
    expect(
      state.getCodexNativeUsageLimitCandidate(
        primary.thread.id,
        primary.turn.id,
      ),
    ).toBeNull();

    state.appServerClients.pop();
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([expect.objectContaining({ turnId: primary.turn.id })]);
  });

  it.each([
    { phase: "preparation", peerResult: "matching" },
    { phase: "confirmation", peerResult: "matching" },
    { phase: "preparation", peerResult: "conflicting" },
    { phase: "confirmation", peerResult: "conflicting" },
    { phase: "preparation", peerResult: "timed out" },
    { phase: "confirmation", peerResult: "timed out" },
  ])(
    "waits for shared-thread verification during $phase when the peer is $peerResult",
    async ({ phase, peerResult }) => {
      vi.useFakeTimers();
      try {
        const shared = session("shared-recovery");
        const alternate = session(shared.thread.id);
        const { state, startTurn, makeClient } = harness(shared);
        const timedOut = peerResult === "timed out";
        let releasePeer = () => {};
        const peerReleased = new Promise<void>((resolve) => {
          releasePeer = resolve;
        });
        let holdPeer = false;
        const readPeerThread = vi.fn(async () => {
          // The metadata and turn reads each have a shorter RPC deadline.
          // Stagger them so the overall verification can hit its own limit.
          if (holdPeer && timedOut)
            await new Promise((resolve) => setTimeout(resolve, 1_000));
          return { thread: structuredClone(alternate.thread) };
        });
        const readPeerTurn = vi.fn(async () => {
          if (holdPeer) await peerReleased;
          return { data: [structuredClone(alternate.turn)], nextCursor: null };
        });
        state.appServerClients.push(
          makeClient(
            "local",
            vi.fn(async (method) => {
              if (method === "thread/loaded/list")
                return { data: [shared.thread.id], nextCursor: null };
              if (method === "thread/read") return readPeerThread();
              if (method === "thread/turns/list") return readPeerTurn();
              throw new Error("Unexpected peer RPC");
            }),
          ),
        );
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual([]);
        fail(shared);
        fail(alternate);
        const initial = await state.collectCodexNativeUsageLimitCandidates();
        expectCompleteScan(initial).toHaveLength(1);
        const [candidate] = initial!.candidates;
        const start = () => {
          const { started, jobId } = state.startCodexUsageLimitContinuation(
            candidate.threadId,
            "continue-shared",
            candidate.model,
            candidate.observedAtMs,
            candidate.turnId,
            true,
          );
          expect(started).toBe(true);
          return jobId;
        };
        const preparedJobId = phase === "confirmation" ? start() : null;
        if (preparedJobId) {
          await vi.advanceTimersByTimeAsync(0);
          expect(state.readCodexContinuationJob(preparedJobId)).toMatchObject({
            status: "prepared",
          });
        }

        if (peerResult === "conflicting") {
          alternate.turn.id = "newer-peer-turn";
          alternate.turn.status = "inProgress";
          alternate.turn.error = null;
          alternate.thread.status.type = "active";
        }
        holdPeer = true;
        readPeerThread.mockClear();
        readPeerTurn.mockClear();
        const scan = state.collectCodexNativeUsageLimitCandidates();
        await vi.advanceTimersByTimeAsync(0);
        expect(readPeerThread).toHaveBeenCalledTimes(1);
        expect(
          state.getCodexNativeUsageLimitCandidate(
            candidate.threadId,
            candidate.turnId,
          ),
        ).toBeNull();

        const jobId = preparedJobId ?? start();
        if (preparedJobId)
          expect(state.confirmCodexContinuation(jobId).started).toBe(true);
        const job = () => state.readCodexContinuationJob(jobId);
        await vi.advanceTimersByTimeAsync(timedOut ? 2_999 : 100);
        expect(readPeerTurn).toHaveBeenCalledTimes(1);
        expect(job()).toMatchObject({
          status: phase === "preparation" ? "pending" : "confirming",
        });
        expect(startTurn).not.toHaveBeenCalled();

        if (timedOut) {
          await vi.advanceTimersByTimeAsync(1);
          expect(await scan).toEqual(incompleteScan());
        } else {
          releasePeer();
          await vi.advanceTimersByTimeAsync(0);
          expect((await scan)?.complete).toBe(true);
        }
        if (peerResult !== "matching") {
          expect(job()).toMatchObject({
            status: "completed",
            submitted: false,
            mutationAttempted: false,
            usageLimitDeferred: true,
          });
          expect(state.commitCodexContinuation(jobId).started).toBe(false);
          expect(startTurn).not.toHaveBeenCalled();
          releasePeer();
          await vi.advanceTimersByTimeAsync(0);
          expect(startTurn).not.toHaveBeenCalled();
          return;
        }

        if (phase === "preparation") {
          expect(job()).toMatchObject({ status: "prepared" });
          expect(state.confirmCodexContinuation(jobId).started).toBe(true);
          await vi.advanceTimersByTimeAsync(0);
        }
        expect(job()).toMatchObject({ status: "confirmed" });
        expect(startTurn).not.toHaveBeenCalled();
        startTurn.mockResolvedValue({
          turn: { id: "continued", status: "inProgress" },
        });
        expect(state.commitCodexContinuation(jobId).started).toBe(true);
        await vi.advanceTimersByTimeAsync(0);
        expect(job()).toMatchObject({
          status: "completed",
          submitted: true,
          turnId: "continued",
        });
        expect(startTurn).toHaveBeenCalledTimes(1);
        expect(startTurn).toHaveBeenCalledWith({
          threadId: shared.thread.id,
          input: [{ type: "text", text: "continue" }],
        });
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it.each(["active", "idle"])(
    "reports a verified replacement in a partial scan when the overlapping client was %s",
    async (initialStatus) => {
      const shared = session("shared");
      const peer = session("peer");
      const unreadable = session("unreadable");
      const { state, request, makeClient } = harness(shared, peer, unreadable);
      const alternate = session("shared", initialStatus);
      const alternateRequest = vi.fn(async (method: string) => {
        if (method === "thread/loaded/list")
          return { data: [shared.thread.id], nextCursor: null };
        if (method === "thread/list")
          return {
            data: [alternate.thread],
            readStates: {},
            nextCursor: null,
          };
        if (method === "thread/read") return { thread: alternate.thread };
        return { data: [alternate.turn], nextCursor: null };
      });
      state.appServerClients.push(makeClient("local", alternateRequest));
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(shared);
      fail(alternate);
      if (initialStatus === "idle") alternate.thread.status.type = "idle";
      fail(peer);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([
        expect.objectContaining({ threadId: shared.thread.id }),
        expect.objectContaining({ threadId: peer.thread.id }),
      ]);

      alternate.turn.id = "already-completed";
      alternate.turn.status = "completed";
      alternate.turn.error = null;
      alternate.thread.status = { type: "idle" };
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (params.threadId === unreadable.thread.id)
          throw new Error("Unrelated unreadable session");
        return original(method, params);
      });
      for (let poll = 0; poll < 2; poll++) {
        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
          complete: false,
          candidates: [expect.objectContaining({ threadId: peer.thread.id })],
          conflictingThreadIds: [shared.thread.id],
        });
        expect(
          state.getCodexNativeUsageLimitCandidate(
            shared.thread.id,
            shared.turn.id,
          ),
        ).toBeNull();
      }
    },
  );

  it.each(["the previous turn", "idle thread metadata"])(
    "keeps start acknowledgements when the first scan sees %s",
    async (snapshot) => {
      const target = session("thread");
      const { state, rememberAction, captureTurnStart } = harness(target);
      const params = { threadId: target.thread.id, model: target.thread.model };
      rememberAction("turn/start", params);
      const observe = captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        params,
      );
      expect(observe).toBeTypeOf("function");
      observe?.({ turn: structuredClone(target.turn) });
      const acknowledgedTurnId = target.turn.id;

      if (snapshot === "the previous turn") {
        target.turn.id = "previous-turn";
        fail(target);
      } else {
        target.thread.status.type = "idle";
      }
      expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
        snapshot === "the previous turn"
          ? incompleteScan()
          : { candidates: [], complete: true },
      );

      target.turn.id = acknowledgedTurnId;
      fail(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: acknowledgedTurnId,
        }),
      ]);
    },
  );

  it("bounds latest-turn reads for an acknowledgement that never becomes visible", async () => {
    vi.useFakeTimers();
    try {
      const target = session("thread");
      const { state, request, rememberAction, captureTurnStart } =
        harness(target);
      const params = { threadId: target.thread.id, model: target.thread.model };
      rememberAction("turn/start", params);
      captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        params,
      )?.({
        turn: structuredClone(target.turn),
      });
      target.turn.id = "previous-turn";
      fail(target);

      for (let poll = 0; poll < 6; poll++) {
        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
          candidates: [],
          complete: poll >= 4,
        });
        await vi.advanceTimersByTimeAsync(9_000);
      }
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(4);
    } finally {
      vi.useRealTimers();
    }
  });

  it("discards start acknowledgements after a newer action or inconsistent binding", async () => {
    const stopped = session("stopped");
    const wrongModel = session("wrong-model");
    const mismatched = session("mismatched");
    const failed = session("failed");
    const { state, rememberAction, captureTurnStart, request } = harness(
      stopped,
      wrongModel,
      mismatched,
      failed,
    );
    for (const target of [stopped, wrongModel, mismatched, failed]) {
      const params = {
        threadId: target.thread.id,
        model: target === wrongModel ? "another-model" : target.thread.model,
      };
      const wrapped = {
        hostId: "local",
        method: "turn/start",
        params,
      };
      rememberAction("send-cli-request-for-host", wrapped);
      const observe = captureTurnStart(
        state.appServerClients[0],
        "send-cli-request-for-host",
        wrapped,
      );
      expect(observe).toBeTypeOf("function");
      if (target === stopped) rememberAction("turn/interrupt", params);
      if (target === failed) fail(target);
      observe?.({
        threadId: target === mismatched ? "different-thread" : params.threadId,
        turn: structuredClone(target.turn),
      });
      fail(target);
    }
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    request.mockClear();
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    expect(
      request.mock.calls.some(([method]) => method === "thread/turns/list"),
    ).toBe(false);
  });

  it("keeps a local wrapped acknowledgement received during an in-flight scan", async () => {
    const local = session("local-thread");
    const remote = session("remote-thread");
    const { state, rememberAction, captureTurnStart, request } = harness(
      local,
      remote,
    );
    let settleLoaded: () => void = () => {};
    request.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          settleLoaded = () => resolve({ data: [], nextCursor: null });
        }),
    );
    const scan = state.collectCodexNativeUsageLimitCandidates();

    const method = "send-cli-request-for-host";
    for (const [target, hostId] of [
      [local, "local"],
      [remote, "remote"],
    ] as const) {
      const envelope = {
        method: "turn/start",
        params: { threadId: target.thread.id, hostId },
      };
      rememberAction(method, envelope);
      const observe = captureTurnStart(
        state.appServerClients[0],
        method,
        envelope,
      );
      if (hostId === "local") {
        expect(observe).toBeTypeOf("function");
        observe?.({ turn: structuredClone(target.turn) });
      } else {
        expect(observe).toBeUndefined();
      }
      fail(target);
    }
    settleLoaded();
    expect(await scan).toEqual(incompleteScan());
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: local.thread.id,
        turnId: local.turn.id,
      }),
    ]);
  });

  it.each([
    ["failed", { message: "The upstream connection timed out." }, true],
    [
      "failed",
      {
        code: "policy_violation",
        message: "The selected model does not support cancellation.",
        additionalDetails: "Select a model with the cancel endpoint enabled.",
      },
      true,
    ],
    [
      "failed",
      {
        code: "context_length_exceeded",
        message: "Context limit exceeded.",
        codexErrorInfo: "other",
      },
      true,
    ],
    ["failed", { message: "Recursion limit reached." }, true],
    ["failed", { message: "Rate limit reached." }, false],
    ["failed", { message: "Daily limit was exceeded." }, false],
    ["failed", null, true],
    ["interrupted", { message: "The response stream disconnected." }, true],
    [
      "interrupted",
      { message: "The gateway aborted the upstream request after a timeout." },
      true,
    ],
    ["interrupted", { message: "This operation was aborted" }, false],
    ["interrupted", null, false],
    ["failed", { message: "The user canceled the turn." }, false],
    [
      "failed",
      { code: "request_cancelled", message: "An error occurred." },
      false,
    ],
    ["failed", { message: "The request was canceled by the client." }, false],
    ["failed", { message: "The upstream response was cancelled." }, false],
    ["failed", { code: "ERR_CANCELED", message: "The request failed." }, false],
    [
      "failed",
      {
        message:
          'unexpected status 503 Service Unavailable: {"status":"cancelled","error":{"code":"server_error"}}',
      },
      false,
    ],
    [
      "failed",
      {
        code: "cc_switch_response_pending",
        message: "The upstream operation may still be running.",
      },
      false,
    ],
    [
      "failed",
      {
        code: "cc_switch_response_result_unknown",
        message: "The result is uncertain.",
      },
      false,
    ],
    [
      "failed",
      {
        message: "The result is uncertain.",
        error: { code: "cc_switch_response_result_unknown" },
      },
      false,
    ],
    [
      "failed",
      {
        message:
          'unexpected status 424 Failed Dependency: {"error":{"code":"cc_switch_response_result_unknown","message":"Uncertain result"}}, url: http://localhost/responses',
      },
      false,
    ],
    [
      "failed",
      { message: "The response failed.", error: { code: "cancelled" } },
      false,
    ],
    [
      "failed",
      { message: "The response failed.", error: { code: "user_cancelled" } },
      false,
    ],
    [
      "failed",
      {
        message: "The result is uncertain.",
        response: { error: { code: "CC-Switch-Response-Result-Unknown" } },
      },
      false,
    ],
    [
      "failed",
      {
        message:
          'unexpected status 424 Failed Dependency: {"error":{"code":"cc.switch.response.result.unknown","message":"Uncertain result"}}, url: http://localhost/responses',
      },
      false,
    ],
  ] as const)(
    "only reports settled blocking main-chat heads: %s %j",
    async (status, error, eligible) => {
      const target = session("unclassified-main");
      Reflect.deleteProperty(target.thread, "source");
      Object.assign(target.thread, { threadSource: "" });
      const { state, request } = harness(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      target.turn.error = error;
      target.turn.status = status;
      // The separate thread snapshot still sees the turn running.
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      target.thread.status = { type: "systemError" };
      for (let poll = 0; poll < 2; poll++) {
        request.mockClear();
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual(
          eligible
            ? [
                expect.objectContaining({
                  threadId: target.thread.id,
                  turnId: target.turn.id,
                }),
              ]
            : [],
        );
        expect(
          request.mock.calls
            .filter(([method]) => method === "thread/turns/list")
            .every(([, params]) => params.limit === 1),
        ).toBe(true);
      }
    },
  );

  it("returns only the exact previously running turns that hit the usage limit", async () => {
    const first = session("first");
    const second = session("second");
    const historical = session("historical", "idle", "completed");
    fail(historical);
    const stillRunning = session("still-running");
    const { state, request } = harness(first, second, historical, stillRunning);

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    expect(request).not.toHaveBeenCalledWith(
      "thread/turns/list",
      expect.objectContaining({ threadId: "historical" }),
    );
    fail(first);
    fail(second, planUsageLimit, "interrupted");
    const scan = await state.collectCodexNativeUsageLimitCandidates();
    expect(scan?.complete).toBe(true);
    const candidates = scan?.candidates;
    expect(candidates).toEqual(
      [first, second].map(({ thread, turn }) => ({
        threadId: thread.id,
        turnId: turn.id,
        model: "request-model",
        modelProvider: "openai",
        observedAtMs: expect.any(Number),
      })),
    );
    const snapshot = state.getCodexNativeUsageLimitCandidate(
      first.thread.id,
      first.turn.id,
    );
    expect(snapshot).toEqual(candidates?.[0]);
    expect(snapshot).not.toBe(candidates?.[0]);
    expect(
      state.getCodexNativeUsageLimitCandidate(first.thread.id, second.turn.id),
    ).toBeNull();
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual(candidates);
    expect(
      request.mock.calls.every(([method]) => method.startsWith("thread/")),
    ).toBe(true);
  });

  it("detects a usage-limit terminal turn on the first scan", async () => {
    const initial = session("first-scan");
    const target = {
      ...initial,
      turn: { ...initial.turn, startedAt: Math.floor(Date.now() / 1_000) },
    };
    const { state, rememberAction, request, captureTurnStart } =
      harness(target);
    const params = {
      threadId: target.thread.id,
      model: target.thread.model,
    };
    rememberAction("turn/start", params);
    const acknowledge = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    );
    expect(acknowledge).toBeTypeOf("function");
    acknowledge?.({ turn: structuredClone(target.turn) });
    fail(target);
    expect(request).not.toHaveBeenCalled();

    const scan = await state.collectCodexNativeUsageLimitCandidates();

    expectCompleteScan(scan).toEqual([
      {
        threadId: target.thread.id,
        turnId: target.turn.id,
        model: target.thread.model,
        modelProvider: target.thread.modelProvider,
        observedAtMs: expect.any(Number),
      },
    ]);
    expect(request.mock.calls.map(([method]) => method)).toEqual([
      "thread/loaded/list",
      "thread/list",
      "thread/read",
      "thread/turns/list",
    ]);
  });

  it("counts the exact acknowledged turn that hits a daily usage limit before the first scan", async () => {
    const target = session("daily-limit");
    const historical = session("historical-daily-limit");
    const { state, request, rememberAction, captureTurnStart } = harness(
      target,
      historical,
    );
    const params = { threadId: target.thread.id, model: target.thread.model };
    rememberAction("turn/start", params);
    const acknowledge = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    );
    expect(acknowledge).toBeTypeOf("function");
    acknowledge?.({ turn: structuredClone(target.turn) });
    fail(target, dailyUsageLimit);
    fail(historical, dailyUsageLimit);

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
        model: target.thread.model,
        modelProvider: target.thread.modelProvider,
      }),
    ]);
    expect(request).not.toHaveBeenCalledWith(
      "thread/turns/list",
      expect.objectContaining({ threadId: historical.thread.id }),
    );
  });

  it.each([
    {
      ...dailyUsageLimit,
      message: "The upstream provider's weekly usage limit was exceeded.",
    },
    {
      ...dailyUsageLimit,
      message: "The upstream provider's monthly usage limit was exceeded.",
    },
    {
      codexErrorInfo: "other",
      message: `unexpected status 429 Too Many Requests: ${JSON.stringify({ error: dailyUsageLimit })}, url: http://localhost/responses`,
    },
  ])(
    "counts an observed running turn that hits a typed usage limit: %j",
    async (error) => {
      const target = session("running-limit");
      const { state } = harness(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);

      fail(target, error);

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
    },
  );

  it.each([
    `unexpected status 429 Too Many Requests: ${JSON.stringify({
      error: {
        message:
          "Daily usage limit exceeded. The upstream provider's daily Codex allowance is exhausted.",
      },
    })}, url: http://localhost/responses`,
    "exceeded retry limit, last status: 429 Too Many Requests",
    "exceeded retry limit, last status: 429 Too Many Requests. Try again at 2026-12-17 13:52:42 UTC.",
  ])(
    "corroborates a wrapped usage limit only with the proxy's exact observation: %s",
    async (message) => {
      // Codex Desktop wraps a provider's HTTP limit inside its transport
      // message without a typed usage-limit code. On its own the scan must
      // keep withholding it; once the proxy observed this exact turn fail,
      // the scan must count it instead of rejecting the proxy's evidence.
      for (const withProxy of [false, true]) {
        const target = session(withProxy ? "corroborated" : "uncorroborated");
        const { state, rememberAction, captureTurnStart } = harness(target);
        const params = {
          threadId: target.thread.id,
          model: target.thread.model,
        };
        rememberAction("turn/start", params);
        captureTurnStart(
          state.appServerClients[0],
          "turn/start",
          params,
        )?.({
          turn: structuredClone(target.turn),
        });
        fail(target, { codexErrorInfo: "other", message });
        const proxy = [
          {
            threadId: target.thread.id,
            turnId: target.turn.id,
            observedAtMs: Date.now(),
          },
        ];

        const scan = await state.collectCodexNativeUsageLimitCandidates(
          withProxy ? proxy : [],
        );

        expect(scan?.complete).toBe(true);
        expect(scan?.candidates).toEqual([]);
        expect(scan?.mainChatProxyTurns ?? []).toEqual(
          withProxy
            ? [
                {
                  ...proxy[0],
                  model: target.thread.model,
                  modelProvider: target.thread.modelProvider,
                },
              ]
            : [],
        );
      }
    },
  );

  it("rejects an untyped period limit when proxy evidence names another turn on the same thread", async () => {
    const target = session("mismatched-proxy-turn");
    const { state, rememberAction, captureTurnStart } = harness(target);
    const params = {
      threadId: target.thread.id,
      model: target.thread.model,
    };
    rememberAction("turn/start", params);
    captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    )?.({
      turn: structuredClone(target.turn),
    });
    fail(target, {
      codexErrorInfo: "other",
      message: "exceeded retry limit, last status: 429 Too Many Requests",
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates([
      {
        threadId: target.thread.id,
        turnId: "different-turn-on-the-same-thread",
        observedAtMs: Date.now(),
      },
    ]);

    expectCompleteScan(scan).toEqual([]);
  });

  it("rejects stale proxy corroboration even when the proxy names the exact failed turn", async () => {
    const target = session("stale-proxy-turn");
    const { state, rememberAction, captureTurnStart } = harness(target);
    const params = {
      threadId: target.thread.id,
      model: target.thread.model,
    };
    rememberAction("turn/start", params);
    captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    )?.({
      turn: structuredClone(target.turn),
    });
    fail(target, {
      codexErrorInfo: "other",
      message: "exceeded retry limit, last status: 429 Too Many Requests",
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates([
      {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now() - 30_001,
      },
    ]);

    expectCompleteScan(scan).toEqual([]);
  });

  it.each([
    { message: dailyUsageLimit.message },
    {
      codexErrorInfo: "other",
      message: `unexpected status 403 Forbidden: ${dailyUsageLimit.message}, url: http://localhost/responses`,
    },
    { ...dailyUsageLimit, retryable: false },
    { ...dailyUsageLimit, message: "Daily usage limit. Do not retry." },
  ])(
    "withholds an observed turn when its usage-limit error is %j",
    async (error) => {
      const target = session("ineligible-limit");
      const { state } = harness(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(target, error);

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
    },
  );

  it("accepts a terminal usage-limit turn that predates the first active scan", async () => {
    const initial = session("late");
    const late = {
      ...initial,
      turn: { ...initial.turn, startedAt: Math.floor(Date.now() / 1_000) },
    };
    const { state, rememberAction, captureTurnStart, request } = harness(late);
    const params = {
      threadId: late.thread.id,
      model: late.thread.model,
    };
    rememberAction("turn/start", params);
    const acknowledge = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    );
    expect(acknowledge).toBeTypeOf("function");
    acknowledge?.({ turn: structuredClone(late.turn) });
    fail(late);
    expect(request).not.toHaveBeenCalled();

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: late.thread.id,
        turnId: late.turn.id,
        model: "request-model",
        modelProvider: "openai",
        observedAtMs: expect.any(Number),
      }),
    ]);
  });

  it("recovers exact unread blocking turns on the first scan using only bounded latest-turn reads", async () => {
    const failed = session("unread-failed");
    const idle = session("unread-idle");
    const stale = session("stale-unread");
    const manuallyUnread = session("manually-unread");
    const archived = session("archived-unread");
    const unloaded = session("unloaded-unread");
    const capacity = session("unread-capacity");
    const history = Array.from({ length: 64 }, (_, index) =>
      session(`historical-${index}`),
    );
    const unread = [failed, idle, stale, archived, unloaded, capacity];
    for (const target of [...unread, manuallyUnread, ...history]) fail(target);
    for (const target of unread)
      target.readState = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "delivery-revision",
      };
    idle.thread.status.type = "idle";
    stale.turn.id = "later-turn";
    manuallyUnread.readState = {
      firstUnread: { type: "threadStart" },
      revision: "manual-revision",
    };
    Object.assign(archived.thread, { archived: true });
    unloaded.thread.status.type = "notLoaded";
    fail(capacity, {
      code: "service_unavailable_error",
      message: "Provider capacity exhausted",
    });
    const { state, request } = harness(...unread, manuallyUnread, ...history);

    for (let poll = 1; poll <= 2; poll++) {
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(
        [failed, idle, capacity].map((target) =>
          expect.objectContaining({
            threadId: target.thread.id,
            turnId: target.turn.id,
          }),
        ),
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(4 * poll);
      expect(request).not.toHaveBeenCalledWith(
        "thread/read",
        expect.objectContaining({ includeTurns: true }),
      );
    }
  });

  it.each([
    { latestTurn: "unchanged", submitted: true },
    { latestTurn: "replaced", submitted: false },
    { latestTurn: "stopped", submitted: false },
  ])(
    "discovers an already-read temporary usage limit on the first scan and rechecks the $latestTurn turn",
    async ({ latestTurn, submitted }) => {
      const target = session("read-plan-limit");
      const hardQuota = session("read-hard-quota");
      const completed = session("read-completed");
      const pending = session("read-pending-approval");
      const worker = session("read-worker");
      for (const chat of [target, hardQuota, completed, pending, worker]) {
        fail(chat, planUsageLimit);
        chat.readState = null;
      }
      fail(hardQuota, {
        ...usageLimit,
        message: "Insufficient credits. Update your billing information.",
      });
      completed.thread.status.type = "idle";
      completed.turn.status = "completed";
      Object.assign(pending.thread, { pendingApprovals: [{}] });
      worker.thread.source = "subagent";
      const { state, startTurn, rememberAction } = harness(
        target,
        hardQuota,
        completed,
        pending,
        worker,
      );
      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expectCompleteScan(scan).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
          model: target.thread.model,
          modelProvider: target.thread.modelProvider,
          observedAtMs: expect.any(Number),
        }),
      ]);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
      const [candidate] = scan!.candidates;
      startTurn.mockResolvedValue({
        turn: { id: "continued-read-plan-limit", status: "inProgress" },
      });
      const { started, jobId } = state.startCodexUsageLimitContinuation(
        candidate.threadId,
        "resume-read-plan-limit",
        candidate.model,
        candidate.observedAtMs,
        candidate.turnId,
        true,
      );
      expect(started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "prepared",
        }),
      );
      if (latestTurn === "replaced") target.turn.id = "new-failed-turn";
      if (latestTurn === "stopped")
        rememberAction("turn/interrupt", { threadId: target.thread.id });
      expect(state.confirmCodexContinuation(jobId).started).toBe(true);
      if (submitted) {
        await vi.waitFor(() =>
          expect(state.readCodexContinuationJob(jobId)).toMatchObject({
            status: "confirmed",
          }),
        );
        expect(state.commitCodexContinuation(jobId).started).toBe(true);
      }
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "completed",
          submitted,
        }),
      );
      expect(startTurn.mock.calls).toEqual(
        submitted
          ? [
              [
                {
                  threadId: target.thread.id,
                  input: [{ type: "text", text: "continue" }],
                },
              ],
            ]
          : [],
      );
    },
  );

  it("accepts an explicitly cleared read receipt for a temporary usage limit", async () => {
    const target = session("read-plan-limit-receipt");
    target.readState = { firstUnread: null, revision: "read-revision" };
    fail(target, planUsageLimit);
    const { state } = harness(target);

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it.each([
    planUsageLimit,
    dailyUsageLimit,
    { message: "The upstream connection timed out." },
  ])(
    "rediscovers an explicitly read typed usage-limit failure: %j",
    async (error) => {
      const target = session("read-typed-limit");
      target.readState = null;
      fail(target, error);
      const { state } = harness(target);

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
    },
  );

  it.each([
    "explicitly read",
    "unread",
    "updated",
    "observed running",
    "stopped by the user",
    "updated system error",
  ])(
    "reports an %s interrupted chat without submitting Continue",
    async (evidence) => {
      const target = session("stopped-chat", "idle", "interrupted");
      const { state, rememberAction, startTurn } = harness(target);
      if (evidence === "explicitly read") target.readState = null;
      if (evidence === "unread") {
        target.readState = {
          firstUnread: { type: "turn", turnId: target.turn.id },
          revision: "stopped-revision",
        };
      }
      if (evidence === "updated")
        Object.assign(target.thread, { updatedAt: 1 });
      if (evidence === "stopped by the user")
        rememberAction("turn/interrupt", { threadId: target.thread.id });
      if (evidence === "updated system error") {
        target.thread.status.type = "systemError";
        Object.assign(target.thread, { updatedAt: 1 });
      }
      if (evidence === "observed running") {
        target.thread.status = { type: "active", activeFlags: [] };
        target.turn.status = "inProgress";
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual([]);
        target.thread.status = { type: "idle" };
        target.turn.status = "interrupted";
      }

      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expectCompleteScan(scan).toEqual([]);
      expect(scan?.interruptedTurns).toEqual([
        {
          threadId: target.thread.id,
          turnId: target.turn.id,
          readAtMs: expect.any(Number),
        },
      ]);
      expect(
        state.getCodexNativeUsageLimitCandidate(
          target.thread.id,
          target.turn.id,
        ),
      ).toBeNull();
      expect(startTurn).not.toHaveBeenCalled();
    },
  );

  it("withdraws the stopped turn when Codex acknowledges a native restart", async () => {
    const target = session("native-play-chat", "idle", "interrupted");
    target.readState = null;
    const { state, rememberAction, captureTurnStart, startTurn } =
      harness(target);
    const threadId = target.thread.id;
    const scan = await state.collectCodexNativeUsageLimitCandidates();
    expect(scan?.interruptedTurns).toHaveLength(1);

    // This is a turn start from Codex's client, observed by the bridge.
    const action = { threadId, model: target.thread.model };
    rememberAction("turn/start", action);
    const acknowledge = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      action,
    );
    expect(acknowledge).toBeTypeOf("function");
    const replacement = {
      ...target.turn,
      id: "native-restart",
      status: "inProgress",
    };
    acknowledge?.({ turn: replacement });
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
      candidates: [],
      complete: false,
      conflictingThreadIds: [threadId],
    });

    target.thread.status = { type: "active", activeFlags: [] };
    target.turn = replacement;
    const nextScan = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(nextScan).toEqual([]);
    expect(nextScan?.interruptedTurns).toBeUndefined();
    expect(startTurn).not.toHaveBeenCalled();
  });

  it("withdraws a cached loadable chat when a newer acknowledgement arrives during a scan", async () => {
    vi.useFakeTimers();
    try {
      const stopped = session("saved-acknowledged", "notLoaded", "interrupted");
      const slow = session("slow-thread");
      const { state, request, rememberAction, captureTurnStart } = harness(
        stopped,
        slow,
      );
      const threadId = stopped.thread.id;
      const action = { threadId, model: stopped.thread.model };
      rememberAction("turn/start", action);
      const acknowledge = captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        action,
      );
      expect(acknowledge).toBeTypeOf("function");
      await vi.advanceTimersByTimeAsync(1);
      const scan = () =>
        state.collectCodexNativeUsageLimitCandidates([], null, true);
      expect((await scan())?.loadableInterruptedTurns).toHaveLength(1);

      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/read" && params.threadId === slow.thread.id)
          await new Promise((resolve) => setTimeout(resolve, 4_000));
        return original(method, params);
      });
      const pending = scan();
      await vi.advanceTimersByTimeAsync(0);
      acknowledge?.({
        turn: { ...stopped.turn, id: "replacement", status: "inProgress" },
      });
      await vi.advanceTimersByTimeAsync(3_000);
      const snapshot = await pending;
      expect(snapshot?.loadableInterruptedTurns).toBeUndefined();
      expect(snapshot?.conflictingThreadIds).toContain(threadId);
      await vi.advanceTimersByTimeAsync(1_000);
    } finally {
      vi.useRealTimers();
    }
  });

  it("timestamps interrupted and failed saved heads on a standalone scan", async () => {
    const scanStartedAtMs = 1_700_000_000_000;
    const headReadAtMs = scanStartedAtMs + 250;
    const clock = vi.spyOn(Date, "now").mockReturnValue(scanStartedAtMs);
    onTestFinished(() => clock.mockRestore());
    const stopped = session("saved-stopped", "notLoaded", "interrupted");
    const failed = session("saved-failed", "notLoaded", "failed");
    failed.turn.error = usageLimit;
    const { state, request, startTurn } = harness(stopped, failed);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      const response = await original(method, params);
      if (method === "thread/turns/list") clock.mockReturnValue(headReadAtMs);
      return response;
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(scan).toEqual([]);
    const observedHead = ({ thread, turn }: Session) => ({
      threadId: thread.id,
      turnId: turn.id,
      readAtMs: headReadAtMs,
    });
    expect(scan?.interruptedTurns).toEqual([observedHead(stopped)]);
    expect(scan?.unloadedFailureTurns).toEqual([observedHead(failed)]);
    expect(startTurn).not.toHaveBeenCalled();
  });

  it("finds saved interruptions and failures on a fresh renderer and verifies Continue only after loading", async () => {
    const stopped = session("saved-interruption", "notLoaded", "interrupted");
    const limited = session("saved-usage-limit");
    fail(limited);
    limited.thread.status.type = "notLoaded";
    const disconnected = session("saved-transport-error");
    fail(disconnected, { message: "The upstream connection timed out." });
    disconnected.thread.status.type = "notLoaded";
    const pending = session("saved-pending", "notLoaded", "interrupted");
    Object.assign(pending.thread, { pendingApproval: true });
    const finished = session("saved-completed", "notLoaded", "completed");
    const worker = session("saved-worker", "notLoaded", "interrupted");
    Object.assign(worker.thread, { parentThreadId: "parent" });
    const billing = session("saved-billing");
    fail(billing, { code: "billing_error", message: "Payment required" });
    billing.thread.status.type = "notLoaded";
    const unknownOutcome = session("saved-response-pending");
    fail(unknownOutcome, { code: "cc_switch_response_pending" });
    unknownOutcome.thread.status.type = "notLoaded";
    const generic = session("saved-generic-failure");
    fail(generic, {
      codexErrorInfo: "other",
      message: "Something went wrong.",
    });
    generic.thread.status.type = "notLoaded";
    const saved = [
      stopped,
      limited,
      disconnected,
      pending,
      finished,
      worker,
      billing,
      unknownOutcome,
      generic,
    ];
    const { state, request, startTurn } = harness(...saved);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return {
          data: [stopped, limited]
            .filter(({ thread }) => thread.status.type !== "notLoaded")
            .map(({ thread }) => thread.id),
          nextCursor: null,
        };
      if (method === "thread/list")
        return {
          data: saved.map(({ thread }) => structuredClone(thread)),
          nextCursor: null,
        };
      return original(method, params);
    });

    const read = (target: Session) => ({
      threadId: target.thread.id,
      turnId: target.turn.id,
      readAtMs: expect.any(Number),
    });
    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      null,
      true,
    );
    expectCompleteScan(scan).toEqual([]);
    expect(scan?.interruptedTurns).toEqual([read(stopped)]);
    expect(scan?.unloadedFailureTurns).toEqual([
      read(limited),
      read(disconnected),
    ]);
    expect(scan?.loadableInterruptedTurns).toEqual([
      {
        ...read(stopped),
        verifiedAtMs: expect.any(Number),
        model: stopped.thread.model,
      },
    ]);
    expect(scan?.loadableUsageLimitTurns).toEqual([
      {
        ...read(limited),
        verifiedAtMs: expect.any(Number),
        model: limited.thread.model,
      },
    ]);
    const [client] = state.appServerClients;
    const stoppedHead = scan!.loadableInterruptedTurns![0];
    const limitedHead = scan!.loadableUsageLimitTurns![0];
    const receipt = (
      { threadId, turnId, readAtMs }: TurnRead,
      kind: "interrupted" | "usageLimit",
    ) =>
      state.getCodexNativeLoadableRecoveryReceipt(
        threadId,
        turnId,
        readAtMs,
        kind,
        client,
      );
    expect(receipt(stoppedHead, "interrupted")).toMatchObject(read(stopped));
    expect(receipt(limitedHead, "usageLimit")).toMatchObject({
      ...read(limited),
      model: limited.thread.model,
      modelProvider: limited.thread.modelProvider,
    });
    expect(receipt(limitedHead, "interrupted")).toBeNull();
    for (const target of [stopped, limited, disconnected]) {
      expect(
        state.getCodexNativeUsageLimitCandidate(
          target.thread.id,
          target.turn.id,
        ),
      ).toBeNull();
    }
    expect(new Set(request.mock.calls.map(([method]) => method))).toEqual(
      new Set([
        "thread/loaded/list",
        "thread/list",
        "thread/read",
        "thread/turns/list",
      ]),
    );
    expect(startTurn).not.toHaveBeenCalled();

    stopped.thread.status.type = "idle";
    limited.thread.status.type = "systemError";
    const reopened = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(reopened).toEqual([
      expect.objectContaining({
        threadId: limited.thread.id,
        turnId: limited.turn.id,
      }),
    ]);
    expect(reopened?.unloadedFailureTurns).toEqual([read(disconnected)]);
    expect(reopened?.readyInterruptedTurns).toEqual([
      { ...read(stopped), model: stopped.thread.model },
    ]);
    expect(reopened?.loadableInterruptedTurns).toBeUndefined();
    expect(reopened?.loadableUsageLimitTurns).toBeUndefined();
    expect(receipt(stoppedHead, "interrupted")?.readAtMs).toBe(
      stoppedHead.readAtMs,
    );
    expect(receipt(limitedHead, "usageLimit")?.readAtMs).toBe(
      limitedHead.readAtMs,
    );
  });

  it("renews a continuously verified cold receipt without moving the original action cutoff", async () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      vi.useRealTimers();
    });
    const stopped = session(
      "saved-renewed-receipt",
      "notLoaded",
      "interrupted",
    );
    const { state, rememberAction } = harness(stopped);
    const scan = async () => {
      const result = await state.collectCodexNativeUsageLimitCandidates(
        [],
        null,
        true,
      );
      return result!.loadableInterruptedTurns![0];
    };
    const clicked = await scan();
    const receipt = (head: TurnRead) =>
      state.getCodexNativeLoadableRecoveryReceipt(
        head.threadId,
        head.turnId,
        head.readAtMs,
        "interrupted",
      );
    expect(receipt(clicked)?.readAtMs).toBe(clicked.readAtMs);
    for (const elapsed of [25_000, 50_000, 75_000]) {
      vi.setSystemTime(clicked.readAtMs + elapsed);
      expect(await scan()).toEqual({
        ...clicked,
        verifiedAtMs: clicked.readAtMs + elapsed,
      });
      expect(receipt(clicked)?.readAtMs).toBe(clicked.readAtMs);
    }

    rememberAction("turn/interrupt", { threadId: clicked.threadId });
    expect(receipt(clicked)).toBeNull();
    vi.setSystemTime(clicked.readAtMs + 75_001);
    const rebound = await scan();
    expect(rebound.readAtMs).toBeGreaterThan(clicked.readAtMs);
    expect(receipt(rebound)?.readAtMs).toBe(rebound.readAtMs);
    expect(receipt(clicked)).toBeNull();
    vi.setSystemTime(rebound.verifiedAtMs + 31_000);
    expect(receipt(rebound)).toBeNull();
  });

  it("sends one Continue per verified saved chat after the original receipts age past 30 seconds", async () => {
    vi.useFakeTimers();
    try {
      const targets = Array.from({ length: 11 }, (_, index) => {
        const target = session(
          `saved-chat-${index}`,
          "notLoaded",
          "interrupted",
        );
        if (index % 2) {
          fail(target);
          target.thread.status.type = "notLoaded";
        }
        return target;
      });
      const { state, request, startTurn } = harness(...targets);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method !== "thread/resume") return original(method, params);
        const target = targets.find(
          ({ thread }) => thread.id === params.threadId,
        )!;
        target.thread.status.type = "idle";
        return { thread: structuredClone(target.thread) };
      });
      startTurn.mockImplementation(async ({ threadId }) => ({
        turn: { id: `${threadId}-continued`, status: "inProgress" },
      }));
      const scan = () =>
        state.collectCodexNativeUsageLimitCandidates([], null, true);
      const first = await scan();
      const operations = [
        ...first!.loadableInterruptedTurns!.map((head) => ({
          head,
          kind: "interrupted" as const,
        })),
        ...first!.loadableUsageLimitTurns!.map((head) => ({
          head,
          kind: "usageLimit" as const,
        })),
      ];
      expect(operations).toHaveLength(11);
      for (const elapsed of [25_000, 25_000, 10_000]) {
        await vi.advanceTimersByTimeAsync(elapsed);
        expect((await scan())?.complete).toBe(true);
      }

      for (const { head, kind } of operations) {
        expect(
          state.startCodexLoadableContinuation(
            head.threadId,
            head.threadId,
            head.readAtMs,
            head.turnId,
            kind,
          ).started,
        ).toBe(true);
        await vi.advanceTimersByTimeAsync(0);
        expect(state.loadCodexContinuation(head.threadId).started).toBe(true);
        await vi.advanceTimersByTimeAsync(0);
        expect(state.confirmCodexContinuation(head.threadId).started).toBe(
          true,
        );
        await vi.advanceTimersByTimeAsync(0);
        expect(state.commitCodexContinuation(head.threadId).started).toBe(true);
        await vi.advanceTimersByTimeAsync(0);
        expect(state.commitCodexContinuation(head.threadId).started).toBe(true);
        expect(state.readCodexContinuationJob(head.threadId)).toMatchObject({
          status: "completed",
          submitted: true,
        });
      }
      expect(
        request.mock.calls.filter(([method]) => method === "thread/resume"),
      ).toHaveLength(11);
      expect(startTurn.mock.calls.map(([params]) => params)).toEqual(
        operations.map(({ head }) => ({
          threadId: head.threadId,
          input: [{ type: "text", text: "continue" }],
        })),
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it("invalidates a loadable receipt on new user activity, client replacement or a durable marker", async () => {
    const stopped = session("saved-receipt-guard", "notLoaded", "interrupted");
    const { state, rememberAction, makeClient, storage } = harness(stopped);
    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      null,
      true,
    );
    const head = scan!.loadableInterruptedTurns![0];
    const [client] = state.appServerClients;
    const receipt = (owner = client, readAtMs = head.readAtMs) =>
      state.getCodexNativeLoadableRecoveryReceipt(
        head.threadId,
        head.turnId,
        readAtMs,
        "interrupted",
        owner,
      );
    expect(receipt()?.readAtMs).toBe(head.readAtMs);
    expect(receipt(makeClient())).toBeNull();
    expect(receipt(client, head.readAtMs - 1)).toBeNull();

    storage.set(
      continuationMarkerKey,
      JSON.stringify({
        [`${head.threadId}:${head.turnId}`]: { writtenAt: Date.now() },
      }),
    );
    expect(receipt()).toBeNull();
    storage.delete(continuationMarkerKey);
    expect(receipt()?.readAtMs).toBe(head.readAtMs);

    state.appServerClients = [makeClient()];
    expect(receipt()).toBeNull();
    state.appServerClients = [client];
    expect(receipt()?.readAtMs).toBe(head.readAtMs);

    rememberAction("turn/interrupt", { threadId: head.threadId });
    expect(receipt()).toBeNull();
  });

  it.each(["pending approval", "different failure kind"])(
    "withholds loadable usage limits when another client reports %s",
    async (peerState) => {
      const limited = session("saved-peer-receipt");
      fail(limited);
      limited.thread.status.type = "notLoaded";
      const { state, request, makeClient } = harness(limited);
      const scan = await state.collectCodexNativeUsageLimitCandidates(
        [],
        null,
        true,
      );
      const head = scan!.loadableUsageLimitTurns![0];
      const [client] = state.appServerClients;
      const receipt = () =>
        state.getCodexNativeLoadableRecoveryReceipt(
          head.threadId,
          head.turnId,
          head.readAtMs,
          "usageLimit",
          client,
        );
      expect(receipt()).toMatchObject({
        threadId: head.threadId,
        turnId: head.turnId,
        readAtMs: head.readAtMs,
      });

      const original = request.getMockImplementation()!;
      const peer = vi.fn<typeof original>(async (method, params) => {
        if (method === "thread/read" && peerState === "pending approval")
          return { thread: { ...limited.thread, pendingApproval: true } };
        if (
          method === "thread/turns/list" &&
          peerState === "different failure kind"
        )
          return {
            data: [
              {
                ...limited.turn,
                error: { message: "The upstream connection timed out." },
              },
            ],
            nextCursor: null,
          };
        return original(method, params);
      });
      state.appServerClients.push(makeClient("local", peer));
      expect(receipt()).toBeNull();
      const withPeer = await state.collectCodexNativeUsageLimitCandidates(
        [],
        null,
        true,
      );
      expect(withPeer?.loadableUsageLimitTurns).toBeUndefined();
      expect(receipt()).toBeNull();
    },
  );

  it.each([
    { phase: "preparation", peerResult: "matching" },
    { phase: "preparation", peerResult: "conflicting" },
    { phase: "load confirmation", peerResult: "matching" },
    { phase: "load confirmation", peerResult: "conflicting" },
  ])(
    "waits for the $peerResult peer head during cold $phase",
    async ({ phase, peerResult }) => {
      vi.useFakeTimers();
      try {
        const target = session("cold-shared-head");
        fail(target);
        target.thread.status.type = "notLoaded";
        const { state, request, makeClient, startTurn } = harness(target);
        const original = request.getMockImplementation()!;
        let releasePeer!: () => void;
        const peerReleased = new Promise<void>((resolve) => {
          releasePeer = resolve;
        });
        let releaseResume!: () => void;
        const resumeReleased = new Promise<void>((resolve) => {
          releaseResume = resolve;
        });
        let holdPeer = false;
        const resume = vi.fn(async () => {
          if (phase === "load confirmation") await resumeReleased;
          target.thread.status.type = "systemError";
          return { thread: structuredClone(target.thread) };
        });
        const read = vi.fn<typeof original>((method, params) => {
          if (method === "thread/resume") return resume();
          if (
            method === "thread/loaded/list" &&
            target.thread.status.type === "notLoaded"
          )
            return Promise.resolve({ data: [], nextCursor: null });
          return original(method, params);
        });
        request.mockImplementation(read);
        const readPendingHead = vi.fn(async () => {
          await peerReleased;
          const turn = structuredClone(target.turn);
          if (peerResult === "conflicting") turn.id = "different-peer-head";
          return { data: [turn], nextCursor: null };
        });
        const peer = vi.fn<typeof original>((method, params) =>
          method === "thread/turns/list" && holdPeer
            ? readPendingHead()
            : read(method, params),
        );
        state.appServerClients.push(makeClient("local", peer));
        const discover = (scanId: string) =>
          state.collectCodexNativeUsageLimitCandidates([], scanId, true);
        const initial = await discover("before-load");
        expectCompleteScan(initial).toEqual([]);
        expect(initial?.loadableUsageLimitTurns).toHaveLength(1);
        const [head] = initial!.loadableUsageLimitTurns!;
        const receipt = () =>
          state.getCodexNativeLoadableRecoveryReceipt(
            head.threadId,
            head.turnId,
            head.readAtMs,
            "usageLimit",
          );
        expect(receipt()).toMatchObject({
          threadId: head.threadId,
          turnId: head.turnId,
          readAtMs: head.readAtMs,
        });

        const start = () => {
          const started = state.startCodexLoadableContinuation(
            head.threadId,
            "cold-shared-continue",
            head.readAtMs,
            head.turnId,
            "usageLimit",
          );
          expect(started.started).toBe(true);
          return started.jobId;
        };
        const loading = phase === "load confirmation";
        const loadingJob = loading ? start() : null;
        if (loadingJob) {
          await vi.advanceTimersByTimeAsync(0);
          expect(state.readCodexContinuationJob(loadingJob)).toMatchObject({
            status: "awaitingLoad",
          });
          expect(state.loadCodexContinuation(loadingJob).started).toBe(true);
          await vi.advanceTimersByTimeAsync(0);
          expect(resume).toHaveBeenCalledTimes(1);
        }

        holdPeer = true;
        const scan = discover("during-load");
        await vi.advanceTimersByTimeAsync(1);
        expect(readPendingHead).toHaveBeenCalledTimes(1);
        expect(receipt()).toBeNull();
        const jobId = loadingJob ?? start();
        const job = () => state.readCodexContinuationJob(jobId);
        if (loading) releaseResume();
        await vi.advanceTimersByTimeAsync(100);
        expect(job()).toMatchObject({ status: "pending" });
        expect(startTurn).not.toHaveBeenCalled();

        releasePeer();
        await vi.advanceTimersByTimeAsync(0);
        expect((await scan)?.complete).toBe(true);
        if (peerResult === "conflicting") {
          expect(job()).toMatchObject({
            status: "completed",
            mutationAttempted: false,
            submitted: false,
          });
          expect(resume).toHaveBeenCalledTimes(loading ? 1 : 0);
          expect(startTurn).not.toHaveBeenCalled();
          return;
        }
        if (!loading) {
          expect(job()).toMatchObject({ status: "awaitingLoad" });
          expect(state.loadCodexContinuation(jobId).started).toBe(true);
          await vi.advanceTimersByTimeAsync(0);
        }
        expect(job()).toMatchObject({ status: "prepared" });
        expect(resume).toHaveBeenCalledTimes(1);
        expect(startTurn).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("finds already-failed provider usage limits in main and forked chats without a read receipt", async () => {
    const main = session("settled-native-limit");
    const fork = session("settled-fork-limit");
    const billing = session("settled-billing-failure");
    const pending = session("settled-pending-limit");
    fail(main, {
      code: "usage_limit_reached",
      type: "usage_limit_reached",
      message: "You've hit your usage limit again later.",
    });
    fail(fork, {
      message:
        'unexpected status 403 Forbidden: {"error":{"message":"daily usage limit exceeded","type":"billing_error"}}',
    });
    fail(billing, {
      message:
        'unexpected status 403 Forbidden: {"error":{"message":"Insufficient balance","type":"billing_error"}}',
    });
    fail(pending, dailyUsageLimit);
    Object.assign(fork.thread, {
      threadSource: "user",
      forkedFromId: main.thread.id,
    });
    Object.assign(pending.thread, { pendingApprovals: [{}] });
    for (const target of [main, fork, billing, pending]) {
      Object.assign(target.thread, { updatedAt: 1 });
    }
    const { state, request, startTurn } = harness(main, fork, billing, pending);
    const ready = [main, fork].map(({ thread, turn }) =>
      expect.objectContaining({ threadId: thread.id, turnId: turn.id }),
    );
    for (let poll = 0; poll < 2; poll++) {
      request.mockClear();
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(ready);
      const headReads = request.mock.calls.filter(
        ([method]) => method === "thread/turns/list",
      );
      expect(headReads).toHaveLength(poll === 0 ? 4 : 2);
      expect(
        headReads.every(
          ([, params]) =>
            params.limit === 1 && params.itemsView === "notLoaded",
        ),
      ).toBe(true);
    }
    expect(startTurn).not.toHaveBeenCalled();
  });

  it("checks settled main chats missing from the loaded list without replaying saved history", async () => {
    const failed = session("saved-settled-limit");
    const idle = session("saved-idle-limit");
    const completed = session("saved-completed", "idle", "completed");
    fail(failed);
    fail(idle);
    idle.thread.status.type = "idle";
    for (const target of [failed, idle, completed])
      Object.assign(target.thread, { updatedAt: 1 });
    const { state, request, startTurn } = harness(failed, idle, completed);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );

    for (const expectedReads of [3, 2]) {
      request.mockClear();
      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expectCompleteScan(scan).toEqual(
        [failed, idle].map(({ thread, turn }) =>
          expect.objectContaining({ threadId: thread.id, turnId: turn.id }),
        ),
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(expectedReads);
    }
    expect(startTurn).not.toHaveBeenCalled();
  });

  it.each(["appServer", "cli", "vscode", undefined])(
    "rechecks exact saved stops and limits without timestamps or unread receipts (source: %s)",
    async (source) => {
      const stopped = session("saved-stop", "idle", "interrupted");
      const limited = session("saved-limit");
      fail(limited);
      const completed = session("saved-completed", "idle", "completed");
      const worker = session("saved-worker", "systemError", "interrupted");
      for (const target of [stopped, limited, completed, worker])
        Object.assign(target.thread, { source });
      Object.assign(worker.thread, { parentThreadId: stopped.thread.id });
      const { state, request, startTurn } = harness(
        stopped,
        limited,
        completed,
        worker,
      );
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) =>
        method === "thread/loaded/list"
          ? { data: [], nextCursor: null }
          : original(method, params),
      );

      for (const scanId of ["cold", "recheck", "again"]) {
        request.mockClear();
        const scan = await state.collectCodexNativeUsageLimitCandidates(
          [],
          scanId,
          true,
        );
        expectCompleteScan(scan).toEqual([
          expect.objectContaining({
            threadId: limited.thread.id,
            turnId: limited.turn.id,
          }),
        ]);
        expect(scan?.interruptedTurns).toEqual([
          {
            threadId: stopped.thread.id,
            turnId: stopped.turn.id,
            readAtMs: expect.any(Number),
          },
        ]);
        const expected =
          scanId === "cold"
            ? [stopped, limited, completed]
            : [stopped, limited];
        for (const method of ["thread/read", "thread/turns/list"]) {
          expect(
            request.mock.calls
              .filter(([name]) => name === method)
              .map(([, params]) => params.threadId),
          ).toEqual(expected.map(({ thread }) => thread.id));
        }
      }
      expect(startTurn).not.toHaveBeenCalled();
    },
  );

  it("rechecks explicitly read saved interruptions when the read revision changes", async () => {
    const stopped = session("read-stop", "idle", "interrupted");
    stopped.readState = null;
    const changed = session("read-changed", "systemError", "completed");
    changed.readState = { firstUnread: null, revision: "read-1" };
    const { state, request } = harness(stopped, changed);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );

    for (const scanId of ["initial", "unchanged", "changed", "recheck"]) {
      if (scanId === "changed") {
        changed.readState = { firstUnread: null, revision: "read-2" };
        changed.turn.status = "interrupted";
      }
      request.mockClear();
      const scan = await state.collectCodexNativeUsageLimitCandidates(
        [],
        scanId,
        true,
      );
      expectCompleteScan(scan).toEqual([]);
      const interrupted =
        changed.turn.status === "interrupted" ? [stopped, changed] : [stopped];
      expect(scan?.interruptedTurns).toEqual(
        interrupted.map(({ thread, turn }) => ({
          threadId: thread.id,
          turnId: turn.id,
          readAtMs: expect.any(Number),
        })),
      );
      const reads = scanId === "unchanged" ? [stopped] : [stopped, changed];
      for (const method of ["thread/read", "thread/turns/list"]) {
        expect(
          request.mock.calls
            .filter(([name]) => name === method)
            .map(([, params]) => params.threadId),
        ).toEqual(reads.map(({ thread }) => thread.id));
      }
    }
  });

  it("reports a saved interruption without enabling Continue when the loaded list is stale", async () => {
    const stopped = session("evicted-stop", "notLoaded", "interrupted");
    const { state, startTurn } = harness(stopped);
    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "evicted",
      true,
    );
    expectCompleteScan(scan).toEqual([]);
    expect(scan?.interruptedTurns).toEqual([
      {
        threadId: stopped.thread.id,
        turnId: stopped.turn.id,
        readAtMs: expect.any(Number),
      },
    ]);
    expect(scan?.readyInterruptedTurns).toBeUndefined();
    expect(startTurn).not.toHaveBeenCalled();
  });

  it("uses the persisted unread receipt when thread/read omits readState", async () => {
    const target = session("unread-without-thread-read-state");
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-revision",
    };
    fail(target);
    const { state, request } = harness(target);
    const original = request.getMockImplementation();
    request.mockImplementation(async (method, params) => {
      const response = await original?.(method, params);
      if (method !== "thread/read" || params.includeTurns !== false)
        return response;
      const withoutReadState = { ...(response as Record<string, unknown>) };
      delete withoutReadState.readState;
      return withoutReadState;
    });

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([expect.objectContaining({ threadId: target.thread.id })]);
  });

  it("uses the persisted unread receipt through continuation when thread/read omits readState", async () => {
    const target = session("resume-without-thread-read-state");
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-revision",
    };
    fail(target);
    const { state, request, startTurn } = harness(target);
    const original = request.getMockImplementation();
    request.mockImplementation(async (method, params) => {
      const response = await original?.(method, params);
      if (method !== "thread/read" || params.includeTurns !== false)
        return response;
      const withoutReadState = { ...(response as Record<string, unknown>) };
      delete withoutReadState.readState;
      return withoutReadState;
    });
    startTurn.mockResolvedValue({
      turn: { id: "continued-turn", status: "inProgress" },
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(scan).toHaveLength(1);
    const candidate = scan!.candidates[0];
    const { started, jobId } = state.startCodexUsageLimitContinuation(
      candidate.threadId,
      "resume-without-thread-read-state",
      candidate.model,
      candidate.observedAtMs,
      candidate.turnId,
      true,
    );
    expect(started).toBe(true);
    await vi.waitFor(() =>
      expect(state.readCodexContinuationJob(jobId)).toMatchObject({
        status: "prepared",
      }),
    );
    expect(state.confirmCodexContinuation(jobId).started).toBe(true);
    await vi.waitFor(() =>
      expect(state.readCodexContinuationJob(jobId)).toMatchObject({
        status: "confirmed",
      }),
    );
    expect(state.commitCodexContinuation(jobId).started).toBe(true);
    await vi.waitFor(() =>
      expect(state.readCodexContinuationJob(jobId)).toMatchObject({
        status: "completed",
        submitted: true,
      }),
    );
    expect(startTurn).toHaveBeenCalledWith(
      expect.objectContaining({
        threadId: candidate.threadId,
        input: [{ type: "text", text: "continue" }],
      }),
    );
  });

  it("drops a usage-limit candidate when thread/read marks it read", async () => {
    const target = session("unread-then-marked-read");
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-revision",
    };
    fail(target);
    const { state } = harness(target);

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([expect.objectContaining({ threadId: target.thread.id })]);

    target.readState = null;
    const secondScan = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(secondScan).toEqual([]);
    expect(secondScan).toEqual(
      expect.objectContaining({
        conflictingThreadIds: [target.thread.id],
      }),
    );
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();

    for (const sharedScanId of ["later-poll", "second-later-poll"]) {
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates([], sharedScanId),
      ).toEqual([]);
    }
    target.turn.id = "separate-failed-turn";
    Object.assign(target.thread, { updatedAt: 2 });
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates([], "new-head"),
    ).toEqual([expect.objectContaining({ turnId: "separate-failed-turn" })]);
  });

  it("drops a running-proof candidate when a later scan clears its read receipt", async () => {
    const target = session("running-proof-marked-read");
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-revision",
    };
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`running-proof-row-${index}`),
    );
    const { state, request, rememberAction, captureTurnStart } = harness(
      target,
      ...history,
    );
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [target.thread.id], nextCursor: null };
      return original(method, params);
    });
    const action = {
      threadId: target.thread.id,
      model: target.thread.model,
    };
    rememberAction("turn/start", action);
    captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      action,
    )?.({
      turn: structuredClone(target.turn),
    });
    fail(target, dailyUsageLimit);
    const proxy = [
      {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      },
    ];

    expect(await state.collectCodexNativeUsageLimitCandidates(proxy)).toEqual(
      incompleteScan([expect.objectContaining({ threadId: target.thread.id })]),
    );
    target.readState = null;
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();
  });

  it("drops a running-proof candidate when a later complete scan omits its read receipt", async () => {
    const target = session("running-proof-omitted-read");
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-revision",
    };
    fail(target, dailyUsageLimit);
    const { state, request, rememberAction, captureTurnStart } =
      harness(target);
    const action = {
      threadId: target.thread.id,
      model: target.thread.model,
    };
    rememberAction("turn/start", action);
    captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      action,
    )?.({
      turn: {
        ...structuredClone(target.turn),
        status: "inProgress",
        error: null,
      },
    });
    const proxy = [
      {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      },
    ];

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(proxy),
    ).toEqual([expect.objectContaining({ threadId: target.thread.id })]);

    target.readState = undefined;
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      const response = await original(method, params);
      if (method !== "thread/read" || params.includeTurns !== false)
        return response;
      const withoutReadState = { ...(response as Record<string, unknown>) };
      delete withoutReadState.readState;
      return withoutReadState;
    });

    const secondScan =
      await state.collectCodexNativeUsageLimitCandidates(proxy);
    expectCompleteScan(secondScan).toEqual([]);
    expect(secondScan).toEqual(
      expect.objectContaining({
        conflictingThreadIds: [target.thread.id],
      }),
    );
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();
  });

  it.each([
    { interruption: "page limit", pageReads: 8, eligible: true },
    { interruption: "later read failure", pageReads: 2, eligible: true },
    { interruption: "duplicate binding", pageReads: 2, eligible: false },
  ])(
    "checks independently validated persisted rows after $interruption",
    async ({ interruption, pageReads, eligible }) => {
      const confirmed = [
        session("persisted-first"),
        session("persisted-second"),
      ];
      const stale = session("persisted-stale");
      for (const target of [...confirmed, stale]) {
        fail(target);
        target.readState = {
          firstUnread: { type: "turn", turnId: target.turn.id },
          revision: "persisted-delivery",
        };
      }
      stale.turn.id = "replaced-turn";
      const history = Array.from({ length: 254 }, (_, index) =>
        session(`older-${index}`),
      );
      const { state, request, makeClient } = harness(
        ...confirmed,
        stale,
        ...history,
      );
      state.appServerClients = [
        makeClient("local", request, { usePersistedFixtureOnError: false }),
      ];
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        if (method === "thread/read") {
          const response = (await original(method, params)) as {
            thread: Session["thread"];
          };
          return { thread: response.thread };
        }
        if (method === "thread/list" && params.cursor !== null) {
          if (interruption === "later read failure")
            throw new Error("Fixture persisted list unavailable");
          if (interruption === "duplicate binding")
            return {
              data: [confirmed[0].thread],
              readStates: {},
              nextCursor: null,
            };
        }
        return original(method, params);
      });

      expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
        incompleteScan(
          eligible
            ? confirmed.map((target) =>
                expect.objectContaining({
                  threadId: target.thread.id,
                  turnId: target.turn.id,
                }),
              )
            : [],
        ),
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/list"),
      ).toHaveLength(pageReads);
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(eligible ? 3 : 0);
    },
  );

  it("retains verified cold interruptions when a later saved page fails", async () => {
    const stopped = session("first-page-stop", "idle", "interrupted");
    const { state, request, makeClient } = harness(stopped);
    state.appServerClients = [
      makeClient("local", request, { usePersistedFixtureOnError: false }),
    ];
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      if (method === "thread/list") {
        if (params.cursor !== null) throw new Error("Unavailable saved page");
        return { data: [stopped.thread], readStates: {}, nextCursor: "next" };
      }
      return original(method, params);
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "partial",
      true,
    );
    const head = {
      threadId: stopped.thread.id,
      turnId: stopped.turn.id,
      readAtMs: expect.any(Number),
    };
    expect(scan).toEqual({
      ...incompleteScan([]),
      interruptedTurns: [head],
      readyInterruptedTurns: [{ ...head, model: stopped.thread.model }],
    });
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(1);
  });

  it("preserves a verified loaded candidate when the first persisted page fails", async () => {
    const target = session("loaded-with-persisted-list-error");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "loaded-delivery",
    };
    const { state, request, makeClient } = harness(target);
    state.appServerClients = [
      makeClient("local", request, { usePersistedFixtureOnError: false }),
    ];
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/list")
        throw new Error("Fixture persisted list unavailable");
      return original(method, params);
    });

    const candidate = expect.objectContaining({
      threadId: target.thread.id,
      turnId: target.turn.id,
    });
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan([candidate]),
    );

    request.mockImplementation(original);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([candidate]);
  });

  it("resumes bounded persisted pagination and finds an unread row beyond the first window", async () => {
    const target = session("persisted-beyond-window");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-delivery",
    };
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`window-row-${index}`),
    );
    const { state, request } = harness(...history, target);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      return original(method, params);
    });

    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/list")
        .map(([, params]) => params.cursor),
    ).toEqual([null, "32", "64", "96", "128", "160", "192", "224"]);

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([expect.objectContaining({ threadId: target.thread.id })]);
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/list")
        .map(([, params]) => params.cursor),
    ).toEqual([null, "32", "64", "96", "128", "160", "192", "224", "256"]);
  });

  it.each([256, 257, 273, 513, 1025])(
    "keeps a saved usage limit through repeated sweeps of %i chats",
    async (count) => {
      const target = session("saved-limit");
      fail(target);
      target.thread.status.type = "notLoaded";
      const older = Array.from({ length: count - 1 }, (_, index) =>
        session(`older-${index}`, "notLoaded", "completed"),
      );
      const { state, request } = harness(target, ...older);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) =>
        method === "thread/loaded/list"
          ? { data: [], nextCursor: null }
          : original(method, params),
      );
      for (const scanId of ["first", "second"]) {
        let scan: Scan | null = null;
        for (let index = 0; index <= Math.ceil(count / 32); index++) {
          request.mockClear();
          scan = await state.collectCodexNativeUsageLimitCandidates(
            [],
            scanId,
            true,
            true,
          );
          expect(scan?.conflictingThreadIds).toBeUndefined();
          const heads = request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          );
          expect(heads.length).toBeLessThanOrEqual(33);
          expect(
            heads.filter(([, args]) => args.threadId === target.thread.id),
          ).toHaveLength(1);
          if (scan?.complete) break;
          expect(scan?.scanInProgress).toBe(true);
        }
        expectCompleteScan(scan).toEqual([]);
        expect(scan?.loadableUsageLimitTurns).toEqual([
          expect.objectContaining({
            threadId: target.thread.id,
            turnId: target.turn.id,
            model: target.thread.model,
          }),
        ]);
      }
    },
  );

  it("rechecks a silent change with unchanged saved metadata and a bounded budget", async () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      vi.useRealTimers();
    });
    const saved = Array.from({ length: 32 }, (_, index) =>
      session(`quiet-${index}`, "notLoaded", "completed"),
    );
    const { state, request } = harness(...saved);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );
    const poll = (id: string, hints: SavedProbe[] = []) =>
      state.collectCodexNativeUsageLimitCandidates([], id, true, true, hints);
    expectCompleteScan(await poll("first")).toEqual([]);
    saved[0].turn.status = "interrupted";
    await vi.advanceTimersByTimeAsync(2000);
    request.mockClear();
    const changed = await poll("changed");
    expect(changed?.loadableInterruptedTurns).toEqual([
      expect.objectContaining({ threadId: saved[0].thread.id }),
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list")
        .length,
    ).toBeLessThanOrEqual(4);
    const hinted = saved.at(-1)!;
    fail(hinted);
    hinted.thread.status.type = "notLoaded";
    request.mockClear();
    const next = await poll("hinted", [
      savedProbe(hinted),
      savedProbe(hinted),
      { threadId: "absent", turnId: "absent-turn" },
    ]);
    expect(next?.loadableUsageLimitTurns).toEqual([
      expect.objectContaining({ threadId: hinted.thread.id }),
    ]);
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/turns/list")
        .map(([, params]) => params.threadId)
        .sort(),
    ).toEqual([saved[0].thread.id, hinted.thread.id].sort());
  });

  it("reads a saved failure by ID when Codex omits it from both listings", async () => {
    const target = session("saved-probe-only", "notLoaded", "completed");
    fail(target);
    target.thread.status.type = "notLoaded";
    const visible = session("visible-chat", "notLoaded", "completed");
    const { state, request } = harness(target, visible);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list" || method === "thread/list") {
        const response = (await original(method, params)) as {
          data: Array<string | { id?: string }>;
          nextCursor?: string | null;
        };
        return {
          ...response,
          data: response.data.filter((id: string | object) =>
            typeof id === "string"
              ? id !== target.thread.id
              : (id as { id?: string }).id !== target.thread.id,
          ),
        };
      }
      return original(method, params);
    });
    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "saved-probe-only",
      true,
      true,
      [savedProbe(target)],
    );
    expectCompleteScan(scan).toEqual([]);
    expect(scan?.loadableUsageLimitTurns).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
        model: target.thread.model,
      }),
    ]);
    expect(
      request.mock.calls.some(
        ([method, params]) =>
          method === "thread/turns/list" &&
          params.threadId === target.thread.id,
      ),
    ).toBe(true);
  });

  it("rotates omitted saved probes and sends one Continue to all 22 verified chats", async () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      vi.useRealTimers();
    });
    const targets = Array.from({ length: 22 }, (_, index) => {
      const target = session(
        `unlisted-saved-${index}`,
        "notLoaded",
        "interrupted",
      );
      target.thread.source = "vscode";
      if (index % 2) {
        fail(target);
        target.thread.status.type = "notLoaded";
      }
      return target;
    });
    const { state, request, startTurn } = harness(...targets);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list" || method === "thread/list")
        return { data: [], nextCursor: null };
      if (method === "thread/resume") {
        const target = targets.find(
          ({ thread }) => thread.id === params.threadId,
        )!;
        target.thread.status.type = "idle";
        return { thread: structuredClone(target.thread) };
      }
      return original(method, params);
    });
    startTurn.mockImplementation(async ({ threadId }) => ({
      turn: { id: `${threadId}-continued`, status: "inProgress" },
    }));
    const poll = (hints: SavedProbe[]) =>
      state.collectCodexNativeUsageLimitCandidates(
        [],
        "saved-inventory",
        true,
        true,
        hints,
      );
    expectCompleteScan(await poll([])).toEqual([]);
    request.mockClear();
    const first = await poll(targets.slice(0, 16).map(savedProbe));
    expectCompleteScan(first).toEqual([]);
    expect(
      (first?.loadableInterruptedTurns?.length ?? 0) +
        (first?.loadableUsageLimitTurns?.length ?? 0),
    ).toBe(16);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(16);
    request.mockClear();
    const next = await poll(targets.slice(16).map(savedProbe));
    expectCompleteScan(next).toEqual([]);
    const operations = [
      ...next!.loadableInterruptedTurns!.map((head) => ({
        head,
        kind: "interrupted" as const,
      })),
      ...next!.loadableUsageLimitTurns!.map((head) => ({
        head,
        kind: "usageLimit" as const,
      })),
    ];
    expect(operations).toHaveLength(22);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/read"),
    ).toHaveLength(22);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(22);
    for (const { head, kind } of operations) {
      expect(
        state.startCodexLoadableContinuation(
          head.threadId,
          head.threadId,
          head.readAtMs,
          head.turnId,
          kind,
        ).started,
      ).toBe(true);
      await vi.advanceTimersByTimeAsync(0);
      expect(state.loadCodexContinuation(head.threadId).started).toBe(true);
      await vi.advanceTimersByTimeAsync(0);
      expect(state.confirmCodexContinuation(head.threadId).started).toBe(true);
      await vi.advanceTimersByTimeAsync(0);
      expect(state.commitCodexContinuation(head.threadId).started).toBe(true);
      await vi.advanceTimersByTimeAsync(0);
      expect(state.commitCodexContinuation(head.threadId).started).toBe(true);
      expect(state.readCodexContinuationJob(head.threadId)).toMatchObject({
        status: "completed",
        submitted: true,
      });
    }
    expect(startTurn).toHaveBeenCalledTimes(22);
    expect(
      new Set(startTurn.mock.calls.map(([params]) => params.threadId)).size,
    ).toBe(22);
    expect(
      startTurn.mock.calls.every(
        ([params]) =>
          JSON.stringify(params.input) ===
          JSON.stringify([{ type: "text", text: "continue" }]),
      ),
    ).toBe(true);
  });

  it.each(["worker", "active", "pending", "completed", "unreadable"] as const)(
    "rejects an omitted saved hint whose live head is %s",
    async (condition) => {
      const target = session("unsafe-saved-hint", "notLoaded", "interrupted");
      const { state, request } = harness(target);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list" || method === "thread/list")
          return { data: [], nextCursor: null };
        if (method === "thread/read") {
          if (condition === "unreadable")
            throw new Error("history unavailable");
          return {
            thread: {
              ...target.thread,
              ...(condition === "worker" ? { agentRole: "worker" } : {}),
              ...(condition === "active"
                ? { status: { type: "active", activeFlags: [] } }
                : {}),
              ...(condition === "pending" ? { pendingApproval: true } : {}),
            },
          };
        }
        return original(method, params);
      });
      if (condition === "completed") target.turn.status = "completed";
      const result = await state.collectCodexNativeUsageLimitCandidates(
        [],
        "unsafe-saved",
        true,
        true,
        [savedProbe(target)],
      );
      expect(result?.loadableInterruptedTurns).toBeUndefined();
      expect(result?.loadableUsageLimitTurns).toBeUndefined();
      expect(result?.candidates).toEqual([]);
      expect(
        state.getCodexNativeLoadableRecoveryReceipt(
          target.thread.id,
          target.turn.id,
          Date.now(),
          "interrupted",
        ),
      ).toBeNull();
    },
  );

  it("revalidates a receipt-free saved limit across a persisted cursor", async () => {
    const target = session("early-cold-limit");
    target.thread.source = "vscode";
    fail(target);
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`older-active-${index}`),
    );
    const { state, request } = harness(target, ...history);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );

    for (const changed of [false, true]) {
      const scanId = changed ? "changed-head" : "same-head";
      const poll = () =>
        state.collectCodexNativeUsageLimitCandidates([], scanId, true);
      const first = await poll();
      expect(first?.scanInProgress).toBe(true);
      expect(first?.candidates).toEqual([
        expect.objectContaining({ turnId: target.turn.id }),
      ]);
      if (changed) target.turn.id = "replacement";
      request.mockClear();
      expectCompleteScan(await poll()).toEqual(
        changed ? [] : first!.candidates,
      );
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toEqual([
        [
          "thread/turns/list",
          expect.objectContaining({ threadId: target.thread.id, limit: 1 }),
        ],
      ]);
    }
  });

  it.each([
    { readState: "unchanged", ready: true },
    { readState: "cleared", ready: false },
    { readState: "omitted", ready: false },
  ])(
    "rechecks a persisted-only candidate from an earlier page when readState is $readState",
    async ({ readState, ready }) => {
      const target = session("persisted-only-early-candidate");
      fail(target);
      target.readState = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "persisted-delivery",
      };
      const history = Array.from({ length: 512 }, (_, index) =>
        session(`persisted-only-history-${index}`, "idle", "completed"),
      );
      const { state, request } = harness(target, ...history);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        return original(method, params);
      });

      const scanId = "persisted-only-pagination";
      const first = await state.collectCodexNativeUsageLimitCandidates(
        [],
        scanId,
      );
      expect(first).toEqual({
        ...incompleteScan([
          expect.objectContaining({
            threadId: target.thread.id,
            turnId: target.turn.id,
          }),
        ]),
        scanInProgress: true,
      });
      if (readState === "cleared") target.readState = null;
      if (readState === "omitted") target.readState = undefined;
      request.mockClear();

      const candidates = ready ? first!.candidates : [];
      const resumed = await state.collectCodexNativeUsageLimitCandidates(
        [],
        scanId,
      );
      expect(resumed).toEqual({
        ...incompleteScan(candidates),
        scanInProgress: true,
        ...(!ready ? { conflictingThreadIds: [target.thread.id] } : {}),
      });
      expect(
        request.mock.calls
          .filter(
            ([method]) =>
              method === "thread/read" || method === "thread/turns/list",
          )
          .map(([method, params]) => [method, params.threadId]),
      ).toEqual([
        ["thread/read", target.thread.id],
        ["thread/turns/list", target.thread.id],
      ]);

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates([], scanId),
      ).toEqual(candidates);
      expect(
        request.mock.calls
          .filter(([method]) => method === "thread/list")
          .map(([, params]) => params.cursor),
      ).toEqual([
        "256",
        "288",
        "320",
        "352",
        "384",
        "416",
        "448",
        "480",
        "512",
      ]);
    },
  );

  it("invalidates an early candidate when a capped scan cannot reread its receipt", async () => {
    const target = session("persisted-early-candidate");
    fail(target, dailyUsageLimit);
    const receipt = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-delivery",
    };
    target.readState = receipt;
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`persisted-early-row-${index}`),
    );
    const { state, request } = harness(target, ...history);
    const original = request.getMockImplementation()!;
    const loadedSessions = [...history, target];
    request.mockImplementation(async (method, params) => {
      if (method !== "thread/loaded/list") return original(method, params);
      const start = Number(params.cursor ?? 0);
      const end = start + Number(params.limit);
      return {
        data: loadedSessions.slice(start, end).map(({ thread }) => thread.id),
        nextCursor: end < loadedSessions.length ? String(end) : null,
      };
    });

    const first = await state.collectCodexNativeUsageLimitCandidates();
    expect(first).toEqual(
      incompleteScan([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]),
    );

    target.readState = { ...receipt, revision: "revised-delivery" };
    const resumedOriginal = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      const response = await resumedOriginal(method, params);
      if (method !== "thread/read" || params.includeTurns !== false)
        return response;
      const withoutReadState = { ...(response as Record<string, unknown>) };
      delete withoutReadState.readState;
      return withoutReadState;
    });

    const resumed = await state.collectCodexNativeUsageLimitCandidates();
    expectCompleteScan(resumed).toEqual([]);
    expect(resumed).toEqual(
      expect.objectContaining({
        conflictingThreadIds: [target.thread.id],
      }),
    );
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();
  });

  it("invalidates a carried running-proof candidate when its read receipt is omitted", async () => {
    const target = session("persisted-early-running-proof");
    const receipt = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-delivery",
    };
    target.readState = receipt;
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`persisted-running-proof-row-${index}`),
    );
    const { state, request, rememberAction, captureTurnStart } = harness(
      target,
      ...history,
    );
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [target.thread.id], nextCursor: null };
      return original(method, params);
    });
    const action = {
      threadId: target.thread.id,
      model: target.thread.model,
    };
    rememberAction("turn/start", action);
    captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      action,
    )?.({
      turn: structuredClone(target.turn),
    });
    fail(target, dailyUsageLimit);
    const proxy = [
      {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      },
    ];

    expect(await state.collectCodexNativeUsageLimitCandidates(proxy)).toEqual(
      incompleteScan([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]),
    );

    target.readState = null;
    const resumedOriginal = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      const response = await resumedOriginal(method, params);
      if (method !== "thread/read" || params.includeTurns !== false)
        return response;
      const withoutReadState = { ...(response as Record<string, unknown>) };
      delete withoutReadState.readState;
      return withoutReadState;
    });

    const resumed = await state.collectCodexNativeUsageLimitCandidates(proxy);
    expectCompleteScan(resumed).toEqual([]);
    expect(resumed).toEqual(
      expect.objectContaining({
        conflictingThreadIds: [target.thread.id],
      }),
    );
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();
  });

  it("resets persisted pagination when the guarded source is replaced", async () => {
    const target = session("persisted-source-replaced");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "persisted-delivery",
    };
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`source-row-${index}`),
    );
    const { state, request, makeClient } = harness(...history, target);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      return original(method, params);
    });

    await state.collectCodexNativeUsageLimitCandidates();
    const replacement = makeClient();
    state.appServerClients = [replacement];
    await state.collectCodexNativeUsageLimitCandidates();
    const threadListCalls = request.mock.calls.filter(
      ([method]) => method === "thread/list",
    );
    expect(threadListCalls.at(-8)?.[1].cursor).toBeNull();
  });

  it("bounds loaded-session pagination at the discovery page limit", async () => {
    const loaded = Array.from({ length: 8 }, (_, index) =>
      session(`loaded-page-${index}`),
    );
    const { state, request } = harness(...loaded);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list") {
        const page = Number(params.cursor ?? 0);
        return {
          data: [loaded[page]?.thread.id ?? `unbound-${page}`],
          nextCursor: String(page + 1),
        };
      }
      return original(method, params);
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates();
    expect(scan?.complete).toBe(false);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/loaded/list"),
    ).toHaveLength(8);
  });

  it.each([false, true])(
    "preserves running proof through capped loaded pages unless absence was confirmed (%s)",
    async (confirmedAbsent) => {
      vi.useFakeTimers();
      try {
        const target = session("running-on-first-page");
        const pages = [
          target,
          ...Array.from({ length: 16 }, (_, index) =>
            session(`loaded-scan-page-${index}`, "idle", "completed"),
          ),
        ];
        const { state, request } = harness(...pages);
        const original = request.getMockImplementation()!;
        let omitTarget = false;
        let singlePage = confirmedAbsent;
        request.mockImplementation(async (method, params) => {
          if (method === "thread/loaded/list") {
            if (omitTarget) return { data: [], nextCursor: null };
            if (singlePage)
              return { data: [target.thread.id], nextCursor: null };
            const page = Number(params.cursor ?? 0);
            return {
              data: [pages[page].thread.id],
              nextCursor: page + 1 < pages.length ? String(page + 1) : null,
            };
          }
          return original(method, params);
        });

        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
          confirmedAbsent
            ? { candidates: [], complete: true }
            : incompleteScan(),
        );
        fail(target);
        omitTarget = confirmedAbsent;
        singlePage = false;
        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
          confirmedAbsent
            ? { candidates: [], complete: true }
            : incompleteScan(),
        );
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toHaveLength(1);

        await vi.advanceTimersByTimeAsync(31_000);
        omitTarget = false;
        if (confirmedAbsent) {
          expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
            incompleteScan(),
          );
          expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
            incompleteScan(),
          );
        }
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual(
          confirmedAbsent
            ? []
            : [
                expect.objectContaining({
                  threadId: target.thread.id,
                  turnId: target.turn.id,
                }),
              ],
        );
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toHaveLength(confirmedAbsent ? 1 : 2);
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("accepts a terminal loaded-session page with exactly the page size and no cursor", async () => {
    const loaded = Array.from({ length: 32 }, (_, index) =>
      session(`loaded-cursorless-full-${index}`),
    );
    const target = loaded.at(-1)!;
    const { state, request } = harness(...loaded);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return {
          data: loaded.map(({ thread }) => thread.id),
        };
      return original(method, params);
    });

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(target);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/loaded/list"),
    ).toHaveLength(2);
  });

  it("resumes loaded-session pagination and finds a row beyond the first window", async () => {
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`loaded-window-row-${index}`),
    );
    const target = session("loaded-beyond-window");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "loaded-delivery",
    };
    const { state, request } = harness(...history, target);

    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/loaded/list")
        .map(([, params]) => params.cursor),
    ).toEqual([null, "32", "64", "96", "128", "160", "192", "224"]);

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/loaded/list")
        .map(([, params]) => params.cursor),
    ).toEqual([null, "32", "64", "96", "128", "160", "192", "224", "256"]);
  });

  it.each([
    {
      scenario: "the persisted listing has more pages",
      persistedCount: 513,
      failFirstPersistedRead: false,
      persistedReads: [8, 8, 1],
    },
    {
      scenario: "the first persisted read fails",
      persistedCount: 257,
      failFirstPersistedRead: true,
      persistedReads: [1, 8, 1],
    },
  ])(
    "completes without replaying the loaded listing when $scenario",
    async ({ persistedCount, failFirstPersistedRead, persistedReads }) => {
      const sessions = Array.from({ length: persistedCount }, (_, index) =>
        session(`independent-pagination-${index}`, "idle", "completed"),
      );
      const { state, request, makeClient } = harness(...sessions);
      const original = request.getMockImplementation()!;
      let rejectPersistedRead = failFirstPersistedRead;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list") {
          const start = Number(params.cursor ?? 0);
          const end = Math.min(start + Number(params.limit), 257);
          return {
            data: sessions.slice(start, end).map(({ thread }) => thread.id),
            nextCursor: end < 257 ? String(end) : null,
          };
        }
        if (method === "thread/list" && rejectPersistedRead) {
          rejectPersistedRead = false;
          throw new Error("Transient persisted listing failure");
        }
        return original(method, params);
      });
      state.appServerClients = [
        makeClient("local", request, { usePersistedFixtureOnError: false }),
      ];

      const unlisted = {
        threadId: "outside-resumed-listings",
        turnId: "unlisted-turn",
        observedAtMs: Date.now(),
      };
      for (const [index, loadedReads] of [8, 1, 0].entries()) {
        request.mockClear();
        expect(
          await state.collectCodexNativeUsageLimitCandidates([unlisted]),
        ).toEqual({
          candidates: [],
          complete: index === 2,
        });
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/loaded/list",
          ),
        ).toHaveLength(loadedReads);
        expect(
          request.mock.calls.filter(([method]) => method === "thread/list"),
        ).toHaveLength(persistedReads[index]);
      }
    },
  );

  it.each(["completed", "pending approval", "active"])(
    "reports only a temporary blocker for a %s turn when cached peer listings cannot rule out conflict",
    async (outcome) => {
      const clock = vi.spyOn(Date, "now").mockReturnValue(1_700_000_000_000);
      onTestFinished(() => clock.mockRestore());
      const target = session("shared-proxy-target");
      fail(target);
      const history = Array.from({ length: 512 }, (_, index) =>
        session(`paginated-client-${index}`, "idle", "completed"),
      );
      const { state, request, makeClient } = harness(...history, target);
      const original = request.getMockImplementation()!;
      let paginating = false;
      let pendingApproval = false;
      request.mockImplementation(async (method, params) => {
        if (!paginating) {
          if (method === "thread/loaded/list")
            return { data: [target.thread.id] };
          if (method === "thread/list")
            return { data: [target.thread], readStates: {}, nextCursor: null };
        }
        if (
          pendingApproval &&
          method === "thread/read" &&
          params.threadId === target.thread.id
        )
          return { thread: { ...target.thread, pendingApproval: true } };
        return original(method, params);
      });
      const proxy = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const eligible = await state.collectCodexNativeUsageLimitCandidates([
        proxy,
      ]);
      expect(eligible?.mainChatProxyTurns).toEqual([
        {
          ...proxy,
          model: target.thread.model,
          modelProvider: target.thread.modelProvider,
        },
      ]);
      paginating = true;
      const peerHistory = Array.from({ length: 257 }, (_, index) =>
        session(`paginated-peer-${index}`, "idle", "completed"),
      );
      let peerLoadedTarget = false;
      const peerRequest = vi.fn(
        async (method: string, params: Record<string, unknown>) => {
          if (method === "thread/loaded/list" || method === "thread/list") {
            const sessions = peerLoadedTarget
              ? [target, ...peerHistory]
              : peerHistory;
            const start = Number(params.cursor ?? 0);
            const end = start + Number(params.limit);
            const page = sessions.slice(start, end);
            return {
              data: page.map(({ thread }) =>
                method === "thread/loaded/list" ? thread.id : thread,
              ),
              readStates: {},
              nextCursor: end < sessions.length ? String(end) : null,
            };
          }
          if (peerLoadedTarget && params.threadId === target.thread.id) {
            if (method === "thread/read")
              return {
                thread: {
                  ...target.thread,
                  status: { type: "active", activeFlags: [] },
                },
              };
            if (method === "thread/turns/list")
              return {
                data: [
                  {
                    ...target.turn,
                    id: "peer-turn",
                    status: "inProgress",
                    error: null,
                  },
                ],
              };
          }
          if (method === "thread/read")
            return {
              thread: peerHistory.find(
                ({ thread }) => thread.id === params.threadId,
              )?.thread,
            };
          throw new Error("Unexpected peer request");
        },
      );
      state.appServerClients.push(
        makeClient("local", peerRequest, { usePersistedFixtureOnError: false }),
      );
      const unlisted = { ...proxy, threadId: "outside-cached-listings" };
      const scanId = "16477cd8-57da-49cd-9b7d-0d6a7a4c406a";
      const poll = () =>
        state.collectCodexNativeUsageLimitCandidates([proxy, unlisted], scanId);
      expect(await poll()).toEqual({
        ...incompleteScan(),
        scanInProgress: true,
      });
      peerRequest.mockClear();
      expect(await poll()).toEqual({
        ...incompleteScan(),
        scanInProgress: true,
      });
      for (const method of ["thread/loaded/list", "thread/list"])
        expect(
          peerRequest.mock.calls.filter(([name]) => name === method),
        ).toEqual([[method, expect.objectContaining({ cursor: "256" })]]);

      clock.mockReturnValue(proxy.observedAtMs + 1);
      peerLoadedTarget = true;
      if (outcome === "pending approval") pendingApproval = true;
      else {
        target.thread.status =
          outcome === "active"
            ? { type: "active", activeFlags: [] }
            : { type: "idle" };
        target.turn.status = outcome === "active" ? "inProgress" : "completed";
        target.turn.error = null;
      }
      peerRequest.mockClear();
      request.mockClear();
      expect(await poll()).toEqual({
        candidates: [],
        complete: true,
        blockedProxyTurns: [proxy],
      });
      expect(request.mock.calls).toContainEqual([
        "thread/turns/list",
        expect.objectContaining({ threadId: target.thread.id, limit: 1 }),
      ]);
      expect(
        peerRequest.mock.calls.filter(([method]) =>
          ["thread/loaded/list", "thread/list"].includes(method),
        ),
      ).toHaveLength(0);
    },
  );

  it("keeps renderer listings complete until the guardian starts a new scan", async () => {
    const target = session("first-renderer-failure");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "first-renderer-delivery",
    };
    const first = harness(
      ...Array.from({ length: 256 }, (_, index) =>
        session(`first-renderer-${index}`, "idle", "completed"),
      ),
      target,
    );
    const second = harness(
      ...Array.from({ length: 513 }, (_, index) =>
        session(`second-renderer-${index}`, "idle", "completed"),
      ),
    );
    const original = first.request.getMockImplementation()!;
    first.request.mockImplementation(async (method, params) => {
      if (method === "thread/read" && params.threadId === target.thread.id)
        return { thread: structuredClone(target.thread) };
      return original(method, params);
    });
    const scanId = "16477cd8-57da-49cd-9b7d-0d6a7a4c406a";
    const poll = () =>
      Promise.all([
        first.state.collectCodexNativeUsageLimitCandidates([], scanId),
        second.state.collectCodexNativeUsageLimitCandidates([], scanId),
      ]);

    const opening = await poll();
    for (const scan of opening)
      expect(scan).toMatchObject({ complete: false, scanInProgress: true });
    const [firstComplete, secondPartial] = await poll();
    expectCompleteScan(firstComplete).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
    expect(firstComplete?.scanInProgress).not.toBe(true);
    expect(secondPartial).toMatchObject({
      complete: false,
      scanInProgress: true,
    });

    target.readState = null;
    first.request.mockClear();
    const [firstStillComplete, secondComplete] = await poll();
    expectCompleteScan(firstStillComplete).toEqual([]);
    expectCompleteScan(secondComplete).toEqual([]);
    expect(firstStillComplete?.scanInProgress).not.toBe(true);
    expect(first.request.mock.calls).toContainEqual([
      "thread/turns/list",
      expect.objectContaining({ threadId: target.thread.id, limit: 1 }),
    ]);
    expect(
      first.request.mock.calls.filter(([method]) =>
        ["thread/loaded/list", "thread/list"].includes(method),
      ),
    ).toHaveLength(0);

    first.request.mockClear();
    const newScan = await first.state.collectCodexNativeUsageLimitCandidates(
      [],
      "a2cf73c9-1d0b-43ab-b0a7-942dbb854a78",
    );
    expect(newScan).toMatchObject({ complete: false, scanInProgress: true });
    for (const method of ["thread/loaded/list", "thread/list"])
      expect(
        first.request.mock.calls.find(([name]) => name === method),
      ).toEqual([method, expect.objectContaining({ cursor: null })]);
  });

  it("does not starve later renderer sources behind a slow listing source", async () => {
    const target = session("later-source-after-slow-listing");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "later-source-unread",
    };
    const { state, request, makeClient } = harness(target);
    const emptyRequest = vi.fn(
      async (method: string, params: Record<string, unknown>) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        if (method === "thread/list")
          return { data: [], readStates: {}, nextCursor: null };
        return request(method, params);
      },
    );
    let releaseSlowListing!: () => void;
    const slowListing = new Promise<void>((resolve) => {
      releaseSlowListing = resolve;
    });
    const slowRequest = vi.fn(
      async (method: string, params: Record<string, unknown>) => {
        await slowListing;
        return emptyRequest(method, params);
      },
    );
    const laterRequest = vi.fn(request);
    state.appServerClients = [
      makeClient("local", slowRequest),
      ...Array.from({ length: 7 }, () => makeClient("local", emptyRequest)),
      makeClient("local", laterRequest),
    ];

    vi.useFakeTimers();
    try {
      const scan = state.collectCodexNativeUsageLimitCandidates(
        [],
        "later-source-fairness",
      );
      await vi.advanceTimersByTimeAsync(0);
      expect(slowRequest).toHaveBeenCalledWith(
        "thread/list",
        expect.any(Object),
      );
      expect(laterRequest).toHaveBeenCalledWith(
        "thread/list",
        expect.any(Object),
      );
      releaseSlowListing();
      expectCompleteScan(await scan).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
    } finally {
      releaseSlowListing();
      vi.useRealTimers();
    }
  });

  it("keeps completed renderer evidence while another renderer finishes the same guardian scan", async () => {
    vi.useFakeTimers();
    try {
      const target = session("staggered-proxy-turn", "idle", "completed");
      const renderer = (idleCount: number) => {
        const idle = Array.from({ length: idleCount }, (_, index) =>
          session(`staggered-idle-${index}`, "idle", "completed"),
        );
        const view = harness(...idle, target);
        const original = view.request.getMockImplementation()!;
        view.request.mockImplementation(async (method, params) => {
          if (method === "thread/read" && params.threadId !== target.thread.id)
            await new Promise((resolve) => setTimeout(resolve, 2_000));
          return original(method, params);
        });
        return view;
      };
      const first = renderer(16);
      const second = renderer(32);
      const proxy = {
        threadId: target.thread.id,
        turnId: target.turn.id,
        observedAtMs: Date.now(),
      };
      const scanId = "16477cd8-57da-49cd-9b7d-0d6a7a4c406a";
      const poll = () =>
        Promise.all([
          first.state.collectCodexNativeUsageLimitCandidates([proxy], scanId),
          second.state.collectCodexNativeUsageLimitCandidates([proxy], scanId),
        ]);
      const progressing = { ...incompleteScan(), scanInProgress: true };
      const complete = {
        candidates: [],
        complete: true,
        completedProxyTurns: [proxy],
      };

      const opening = poll();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await opening).toEqual([progressing, progressing]);

      await vi.advanceTimersByTimeAsync(1_000);
      const staggered = poll();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await staggered).toEqual([complete, progressing]);

      await vi.advanceTimersByTimeAsync(1_000);
      first.request.mockClear();
      second.request.mockClear();
      const settled = poll();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await settled).toEqual([complete, complete]);
      expect(first.request).not.toHaveBeenCalled();
      expect(second.request).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["action", "proxy ticket"] as const)(
    "converges with staggered candidate head reads and rechecks a changed %s",
    async (changedEvidence) => {
      vi.useFakeTimers();
      try {
        const renderer = (id: string, idleCount: number) => {
          const target = session(id);
          fail(target);
          target.readState = {
            firstUnread: { type: "turn", turnId: target.turn.id },
            revision: `${id}-unread`,
          };
          const idle = Array.from({ length: idleCount }, (_, index) =>
            session(`${id}-idle-${index}`, "idle", "completed"),
          );
          const view = harness(...idle, target);
          const original = view.request.getMockImplementation()!;
          view.request.mockImplementation(async (method, params) => {
            if (method === "thread/read" || method === "thread/turns/list")
              await new Promise((resolve) => setTimeout(resolve, 2_000));
            return original(method, params);
          });
          return { ...view, target };
        };
        const first = renderer("first-slow-candidate", 0);
        const second = renderer("second-slow-candidate", 24);
        const scanId = "16477cd8-57da-49cd-9b7d-0d6a7a4c406a";
        let now = Date.now();
        const poll = async () => {
          await vi.advanceTimersByTimeAsync(Math.max(0, now - Date.now()));
          now += 6_000;
          const scans = Promise.all([
            first.state.collectCodexNativeUsageLimitCandidates([], scanId),
            second.state.collectCodexNativeUsageLimitCandidates([], scanId),
          ]);
          await vi.advanceTimersByTimeAsync(3_000);
          return scans;
        };
        const candidate = (target: Session) =>
          expect.objectContaining({
            threadId: target.thread.id,
            turnId: target.turn.id,
          });
        const progressing = expect.objectContaining({
          complete: false,
          scanInProgress: true,
        });
        const firstComplete = expect.objectContaining({
          complete: true,
          candidates: [candidate(first.target)],
        });
        const secondComplete = expect.objectContaining({
          complete: true,
          candidates: [candidate(second.target)],
        });

        expect(await poll()).toEqual([progressing, progressing]);
        expect(await poll()).toEqual([firstComplete, progressing]);
        expect(await poll()).toEqual([progressing, secondComplete]);
        expect(await poll()).toEqual([firstComplete, progressing]);
        first.request.mockClear();
        expect(await poll()).toEqual([firstComplete, secondComplete]);
        expect(first.request).not.toHaveBeenCalled();

        const ticket = {
          threadId: first.target.thread.id,
          turnId: first.target.turn.id,
          observedAtMs: Date.now(),
        };
        if (changedEvidence === "action")
          first.rememberAction("turn/interrupt", { threadId: ticket.threadId });
        const changed = first.state.collectCodexNativeUsageLimitCandidates(
          changedEvidence === "proxy ticket" ? [ticket] : [],
          scanId,
        );
        await vi.advanceTimersByTimeAsync(3_000);
        expect(await changed).toEqual(progressing);
        expect(first.request).toHaveBeenCalledWith("thread/read", {
          threadId: ticket.threadId,
          includeTurns: false,
        });
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("reads a newer proxy observation after completing the same guardian scan", async () => {
    const target = session("changed-proxy-observation", "idle", "completed");
    const { state, request } = harness(target);
    const scanId = "16477cd8-57da-49cd-9b7d-0d6a7a4c406a";
    const initial = {
      threadId: target.thread.id,
      turnId: target.turn.id,
      observedAtMs: Date.now() - 100,
    };
    // Both observations predate the first head read, but only one was sampled.
    const updated = { ...initial, observedAtMs: initial.observedAtMs + 1 };
    expect(
      await state.collectCodexNativeUsageLimitCandidates([initial], scanId),
    ).toEqual({
      candidates: [],
      complete: true,
      completedProxyTurns: [initial],
    });

    fail(target);
    request.mockClear();
    expect(
      await state.collectCodexNativeUsageLimitCandidates([updated], scanId),
    ).toEqual({
      candidates: [],
      complete: true,
      mainChatProxyTurns: [
        {
          ...updated,
          model: target.thread.model,
          modelProvider: target.thread.modelProvider,
        },
      ],
    });
    expect(request.mock.calls).toContainEqual([
      "thread/turns/list",
      expect.objectContaining({ threadId: target.thread.id, limit: 1 }),
    ]);
  });

  it("checks one exact latest turn per saved probe in a single renderer", async () => {
    const completed = session("completed", "notLoaded", "completed");
    const interrupted = session("interrupted", "notLoaded", "interrupted");
    const replaced = session("replaced", "notLoaded", "interrupted");
    const racing = session("racing", "active", "completed");
    const missing = session("missing", "notLoaded", "interrupted");
    const targets = [completed, interrupted, replaced, racing, missing];
    const probes = targets.map(savedProbe);
    replaced.turn.id = "newer-interruption";
    const { state, request } = harness(...targets);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list" || method === "thread/list")
        return { data: [], nextCursor: null };
      if (
        method === "thread/turns/list" &&
        params.threadId === missing.thread.id
      )
        return { data: [], nextCursor: null };
      return original(method, params);
    });

    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "exact-saved-probes",
      true,
      false,
      probes,
    );

    expectCompleteScan(scan).toEqual([]);
    expect(scan?.displacedSavedInterruptions).toEqual(
      expect.arrayContaining(
        [probes[0], probes[2]].map((probe) => ({
          ...probe,
          readAtMs: expect.any(Number),
        })),
      ),
    );
    expect(scan?.displacedSavedInterruptions).toHaveLength(2);
    expect(
      scan?.loadableInterruptedTurns?.map(({ turnId }) => turnId).sort(),
    ).toEqual([interrupted.turn.id, replaced.turn.id].sort());
    const headReads = request.mock.calls.filter(
      ([method]) => method === "thread/turns/list",
    );
    expect(headReads).toHaveLength(targets.length);
    for (const { threadId } of probes) {
      expect(
        headReads.filter(([, params]) => params.threadId === threadId),
      ).toEqual([
        [
          "thread/turns/list",
          {
            threadId,
            cursor: null,
            limit: 1,
            sortDirection: "desc",
            itemsView: "notLoaded",
          },
        ],
      ]);
    }
  });

  it("does not report a saved probe superseded during a shared scan", async () => {
    const target = session("rebound-saved", "notLoaded", "completed");
    const { state, request } = harness(target);
    const original = request.getMockImplementation()!;
    const saved = savedProbe(target);
    const replacement = { ...saved, turnId: "another-saved-turn" };
    let releaseHead = () => {};
    const headGate = new Promise<void>((resolve) => {
      releaseHead = resolve;
    });
    let startHead = () => {};
    const readingHead = new Promise<void>((resolve) => {
      startHead = resolve;
    });
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list" || method === "thread/list")
        return { data: [], nextCursor: null };
      if (method === "thread/turns/list") {
        startHead();
        await headGate;
      }
      return original(method, params);
    });
    const poll = (probe: SavedProbe) =>
      state.collectCodexNativeUsageLimitCandidates(
        [],
        "shared-probe",
        true,
        false,
        [probe],
      );

    const first = poll(saved);
    await readingHead;
    const overlapping = poll(replacement);
    releaseHead();
    for (const result of await Promise.all([first, overlapping])) {
      expect(result?.displacedSavedInterruptions).toBeUndefined();
    }
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(1);

    const retried = await poll(replacement);
    expect(retried?.displacedSavedInterruptions).toEqual([
      { ...replacement, readAtMs: expect.any(Number) },
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(2);
  });

  it("keeps saved displacement reads within the rotating probe window", async () => {
    const targets = Array.from({ length: 17 }, (_, index) =>
      session(`displaced-${index}`, "notLoaded", "completed"),
    );
    const probes = targets.map(savedProbe);
    const { state, request } = harness(...targets);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list" || method === "thread/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );
    const poll = (scanId: string, hints: SavedProbe[]) =>
      state.collectCodexNativeUsageLimitCandidates(
        [],
        scanId,
        true,
        false,
        hints,
      );

    const first = await poll("first-displacement-window", probes);
    expect(
      first?.displacedSavedInterruptions
        ?.map(({ threadId }) => threadId)
        .sort(),
    ).toEqual(
      probes
        .slice(0, 16)
        .map(({ threadId }) => threadId)
        .sort(),
    );
    const second = await poll("second-displacement-window", probes.slice(16));
    expect(second?.displacedSavedInterruptions).toEqual([
      { ...probes[16], readAtMs: expect.any(Number) },
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(17);
  });

  it.each([
    { listing: "thread/loaded/list", latePage: "resolves" },
    { listing: "thread/loaded/list", latePage: "rejects" },
    { listing: "thread/list", latePage: "resolves" },
    { listing: "thread/list", latePage: "rejects" },
  ])(
    "keeps the new $listing prefix when a superseded request $latePage",
    async ({ listing, latePage }) => {
      const target = session("replacement-scan-candidate");
      fail(target);
      target.readState = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "replacement-scan-delivery",
      };
      const { state, request, makeClient } = harness(target);
      const terminalPage = { data: [], readStates: {}, nextCursor: null };
      let releaseSuperseded!: () => void;
      let releaseTail!: () => void;
      const supersededPage = new Promise<void>((resolve) => {
        releaseSuperseded = resolve;
      });
      const tailPage = new Promise<void>((resolve) => {
        releaseTail = resolve;
      });
      let listingReads = 0;
      let tailRequested = false;
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === listing) {
          listingReads += 1;
          if (listingReads === 1) {
            await supersededPage;
            if (latePage === "rejects") throw new Error("Old read failed");
            return terminalPage;
          }
          if (params.cursor === "tail") {
            tailRequested = true;
            await tailPage;
            return terminalPage;
          }
          return {
            data: [
              listing === "thread/list" ? target.thread : target.thread.id,
            ],
            readStates: { [target.thread.id]: target.readState },
            nextCursor: "tail",
          };
        }
        if (method === "thread/list" || method === "thread/loaded/list")
          return terminalPage;
        return original(method, params);
      });
      const client = makeClient("local", request, {
        usePersistedFixtureOnError: false,
      });
      const peer = makeClient(
        "local",
        vi.fn(async () => terminalPage),
      );
      state.appServerClients = [client, peer];

      const superseded = state.collectCodexNativeUsageLimitCandidates();
      expect(listingReads).toBe(1);
      state.appServerClients = [client];
      expect(await state.collectCodexNativeUsageLimitCandidates()).toBeNull();

      const replacement = state.collectCodexNativeUsageLimitCandidates();
      try {
        await vi.waitFor(() => expect(tailRequested).toBe(true));
        releaseSuperseded();
        expect(await superseded).toBeNull();
      } finally {
        releaseSuperseded();
        releaseTail();
      }
      expectCompleteScan(await replacement).toEqual([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]);
      expect(listingReads).toBe(3);
    },
  );

  it.each(["thread/loaded/list", "thread/list"])(
    "restarts %s after a malformed resumed page",
    async (listing) => {
      const sessions = Array.from({ length: 8 }, (_, index) =>
        session(`invalidated-prefix-${index}`),
      );
      const { state, request } = harness(...sessions);
      const original = request.getMockImplementation()!;
      const emptyPage = { data: [], readStates: {}, nextCursor: null };
      let cursorInvalidated = false;
      request.mockImplementation(async (method, params) => {
        if (method !== listing) {
          if (method === "thread/list" || method === "thread/loaded/list")
            return emptyPage;
          return original(method, params);
        }
        const cursor = params.cursor as string | null;
        if (cursor === "8") {
          cursorInvalidated = true;
          return { ...emptyPage, nextCursor: false };
        }
        if (cursor === null && cursorInvalidated) return emptyPage;
        const index = Number(cursor);
        const { thread } = sessions[index];
        return {
          ...emptyPage,
          data: [listing === "thread/list" ? thread : thread.id],
          nextCursor: String(index + 1),
        };
      });

      const id = "705cf654-b70e-426c-a3d9-e64862c86dd7";
      expect(
        await state.collectCodexNativeUsageLimitCandidates([], id),
      ).toEqual({ ...incompleteScan(), scanInProgress: true });
      expect(
        await state.collectCodexNativeUsageLimitCandidates([], id),
      ).toEqual(incompleteScan());

      request.mockClear();
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates([], id),
      ).toEqual([]);
      expect(
        request.mock.calls.filter(([method]) => method === listing),
      ).toEqual([[listing, expect.objectContaining({ cursor: null })]]);
    },
  );

  it("does not confuse a loaded cursor token with a previously seen thread ID", async () => {
    const cursorThread = session("loaded-cursor-token");
    const prefix = Array.from({ length: 7 }, (_, index) =>
      session(`loaded-cursor-prefix-${index}`),
    );
    const resumed = session("loaded-cursor-resumed");
    const terminal = session("loaded-cursor-terminal");
    const sessions = [cursorThread, ...prefix, resumed, terminal];
    const { state, request } = harness(...sessions);
    const loadedPages = new Map<
      string | null,
      {
        data: string[];
        nextCursor: string | null;
      }
    >([
      [null, { data: [cursorThread.thread.id], nextCursor: "prefix-1" }],
      ...prefix.map(
        (
          target,
          index,
        ): [string, { data: string[]; nextCursor: string | null }] => [
          `prefix-${index + 1}`,
          {
            data: [target.thread.id],
            nextCursor: `prefix-${index + 2}`,
          },
        ],
      ),
      [
        "prefix-8",
        { data: [resumed.thread.id], nextCursor: cursorThread.thread.id },
      ],
      [
        cursorThread.thread.id,
        { data: [terminal.thread.id], nextCursor: null },
      ],
    ]);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return loadedPages.get((params.cursor as string | null) ?? null);
      if (method === "thread/list")
        return { data: [], readStates: {}, nextCursor: null };
      return original(method, params);
    });

    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    expect(
      request.mock.calls
        .filter(([method]) => method === "thread/loaded/list")
        .map(([, params]) => params.cursor),
    ).toEqual([
      null,
      "prefix-1",
      "prefix-2",
      "prefix-3",
      "prefix-4",
      "prefix-5",
      "prefix-6",
      "prefix-7",
      "prefix-8",
      cursorThread.thread.id,
    ]);
  });

  it("retains a loaded candidate discovered in an early prefix after resuming", async () => {
    const target = session("loaded-early-prefix");
    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "loaded-delivery",
    };
    const history = Array.from({ length: 256 }, (_, index) =>
      session(`loaded-prefix-row-${index}`),
    );
    const { state } = harness(target, ...history);

    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan([
        expect.objectContaining({
          threadId: target.thread.id,
          turnId: target.turn.id,
        }),
      ]),
    );

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it.each([
    { method: "turn/start", actionOffsetMs: 400, counted: true },
    { method: "turn/start", actionOffsetMs: 600, counted: false },
    { method: "turn/interrupt", actionOffsetMs: 400, counted: true },
    { method: "turn/interrupt", actionOffsetMs: 500, counted: false },
    { method: "turn/interrupt", actionOffsetMs: 600, counted: false },
    {
      method: "turn/interrupt",
      actionOffsetMs: 400,
      opaqueId: true,
      counted: false,
    },
    { method: "thread/rollback", actionOffsetMs: 400, counted: false },
    { method: "thread/revert", actionOffsetMs: 400, counted: false },
    { method: "thread/archive", actionOffsetMs: 400, counted: false },
  ])(
    "checks $method at $actionOffsetMs against the exact unread turn: $counted",
    async ({ method, actionOffsetMs, opaqueId, counted }) => {
      const target = session("unread-after-action");
      const startedAt = Math.floor(Date.now() / 1000) - 1;
      if (!opaqueId) {
        const timestamp = (startedAt * 1000 + 500)
          .toString(16)
          .padStart(12, "0");
        target.turn.id = `${timestamp.slice(0, 8)}-${timestamp.slice(8)}-7000-8000-000000000000`;
      }
      Object.assign(target.turn, { startedAt });
      target.readState = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "delivery-revision",
      };
      fail(target);
      const { state, rememberAction } = harness(target);
      const clock = vi
        .spyOn(Date, "now")
        .mockReturnValueOnce(startedAt * 1000 + actionOffsetMs);
      try {
        rememberAction(method, { threadId: target.thread.id });
      } finally {
        clock.mockRestore();
      }

      for (let poll = 0; poll < 2; poll++)
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toHaveLength(counted ? 1 : 0);
    },
  );

  it.each(["unchanged", "marked read", "revised", "stopped"])(
    "rechecks an unread usage-limit turn before continuation when its evidence is %s",
    async (change) => {
      const target = session("unread-resume");
      fail(target, dailyUsageLimit);
      const receipt = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "original-revision",
      };
      target.readState = receipt;
      const { state, startTurn, rememberAction } = harness(target);
      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expectCompleteScan(scan).toHaveLength(1);
      const candidate = scan!.candidates[0];
      startTurn.mockResolvedValue({
        turn: { id: "continued-turn", status: "inProgress" },
      });

      const { started, jobId } = state.startCodexUsageLimitContinuation(
        candidate.threadId,
        "resume-unread-turn",
        candidate.model,
        candidate.observedAtMs,
        candidate.turnId,
        true,
      );
      expect(started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "prepared",
        }),
      );
      if (change === "marked read")
        target.readState = { ...receipt, firstUnread: null };
      if (change === "revised")
        target.readState = { ...receipt, revision: "new-revision" };
      if (change === "stopped")
        rememberAction("turn/interrupt", { threadId: candidate.threadId });
      expect(state.confirmCodexContinuation(jobId).started).toBe(true);
      if (change === "unchanged") {
        await vi.waitFor(() =>
          expect(state.readCodexContinuationJob(jobId)).toMatchObject({
            status: "confirmed",
          }),
        );
        expect(state.commitCodexContinuation(jobId).started).toBe(true);
      }
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "completed",
          submitted: change === "unchanged",
        }),
      );
      expect(startTurn).toHaveBeenCalledTimes(change === "unchanged" ? 1 : 0);
      if (change === "unchanged")
        expect(startTurn).toHaveBeenCalledWith(
          expect.objectContaining({
            threadId: candidate.threadId,
            input: [{ type: "text", text: "continue" }],
          }),
        );
      expect(
        state.getCodexNativeUsageLimitCandidate(
          candidate.threadId,
          candidate.turnId,
        ),
      ).toBeNull();
    },
  );

  it.each(["start intent", "terminal acknowledgement"])(
    "does not turn %s and a seconds timestamp into exact running-turn proof",
    async (proof) => {
      const initial = session("unproved-terminal");
      const target = {
        ...initial,
        turn: { ...initial.turn, startedAt: Math.floor(Date.now() / 1_000) },
      };
      const { state, rememberAction, captureTurnStart } = harness(target);
      const params = {
        threadId: target.thread.id,
        model: target.thread.model,
      };
      rememberAction("turn/start", params);
      const acknowledge = captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        params,
      );
      expect(acknowledge).toBeTypeOf("function");
      fail(target);
      if (proof === "terminal acknowledgement")
        acknowledge?.({ turn: structuredClone(target.turn) });
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      // Separate metadata reads can lag behind the already-terminal turn.
      // That mismatch must not manufacture an earlier running observation.
      target.thread.status.type = "active";
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      target.thread.status.type = "systemError";
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      target.turn.id = "another-unproved-terminal";
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
    },
  );

  it("rejects successful completions, cancellations, retry denials, and changed turn IDs", async () => {
    const completed = session("completed");
    const cancelled = session("cancelled");
    const denied = session("denied");
    const newer = session("newer");
    const { state } = harness(completed, cancelled, denied, newer);
    await state.collectCodexNativeUsageLimitCandidates();

    fail(completed, usageLimit, "completed");
    fail(
      cancelled,
      { ...usageLimit, message: "Turn cancelled by user" },
      "interrupted",
    );
    fail(denied, {
      ...usageLimit,
      message: "Usage limit reached. Do not retry.",
    });
    fail(newer);
    newer.turn.id = "unobserved-turn";
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
  });

  it("retains running proof but waits for a usage-limited chat to load before counting it", async () => {
    const target = session("unloaded-after-failure");
    const { state } = harness(target);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);

    fail(target);
    target.thread.status.type = "notLoaded";
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);

    target.thread.status.type = "systemError";
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it("does not count an unloaded failure even with running proof and an exact unread receipt", async () => {
    const target = session("unloaded-unread-after-running");
    const { state } = harness(target);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);

    fail(target);
    target.readState = {
      firstUnread: { type: "turn", turnId: target.turn.id },
      revision: "delivery-revision",
    };
    target.thread.status.type = "notLoaded";
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    expect(
      state.getCodexNativeUsageLimitCandidate(target.thread.id, target.turn.id),
    ).toBeNull();

    target.thread.status.type = "systemError";
    target.readState = undefined;
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      }),
    ]);
  });

  it.each([true, false])(
    "withdraws only the unloaded candidate during a partial scan (still listed: %s)",
    async (stillListed) => {
      const target = session("evicted-after-counting");
      const other = session("other-verified-candidate");
      const unreadable = session("unrelated-incomplete-read");
      const { state, request } = harness(target, other, unreadable);
      await state.collectCodexNativeUsageLimitCandidates();
      fail(target);
      fail(other);
      target.readState = {
        firstUnread: { type: "turn", turnId: target.turn.id },
        revision: "delivery-revision",
      };
      const targetCandidate = expect.objectContaining({
        threadId: target.thread.id,
        turnId: target.turn.id,
      });
      const otherCandidate = expect.objectContaining({
        threadId: other.thread.id,
        turnId: other.turn.id,
      });
      const bothCandidates = expect.arrayContaining([
        targetCandidate,
        otherCandidate,
      ]);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(bothCandidates);

      target.thread.status.type = "notLoaded";
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (
          method === "thread/read" &&
          params.threadId === unreadable.thread.id
        )
          throw new Error("Fixture unrelated thread unavailable");
        if (method === "thread/loaded/list" && !stillListed)
          return {
            data: [other.thread.id, unreadable.thread.id],
            nextCursor: null,
          };
        return original(method, params);
      });
      expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
        candidates: [otherCandidate],
        complete: false,
        ...(stillListed
          ? { conflictingThreadIds: [target.thread.id] }
          : {
              unloadedFailureTurns: [
                {
                  threadId: target.thread.id,
                  turnId: target.turn.id,
                  readAtMs: expect.any(Number),
                },
              ],
            }),
      });

      request.mockImplementation(original);
      target.thread.status.type = "systemError";
      target.readState = undefined;
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(bothCandidates);
    },
  );

  it.each([
    { transition: "the same turn returns", expected: true },
    { transition: "a later stop", expected: false },
    { transition: "a different turn", expected: false },
    { transition: "the omission window expires", expected: false },
  ])(
    "rechecks a briefly unlisted chat when $transition",
    async ({ transition, expected }) => {
      vi.useFakeTimers();
      try {
        const target = session("briefly-unlisted");
        const { state, request, rememberAction } = harness(target);
        const original = request.getMockImplementation()!;
        let listed = true;
        request.mockImplementation(async (method, params) => {
          if (method === "thread/loaded/list" && !listed)
            return { data: [], nextCursor: null };
          return original(method, params);
        });

        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual([]);

        const originalTurnId = target.turn.id;
        listed = false;
        fail(target);
        for (let poll = 0; poll < 2; poll++) {
          request.mockClear();
          expectCompleteScan(
            await state.collectCodexNativeUsageLimitCandidates(),
          ).toEqual([]);
          expect(request.mock.calls.map(([method]) => method)).toEqual([
            "thread/loaded/list",
            "thread/list",
          ]);
          expect(
            state.getCodexNativeUsageLimitCandidate(
              target.thread.id,
              originalTurnId,
            ),
          ).toBeNull();
          await vi.advanceTimersByTimeAsync(1_000);
        }

        if (transition === "a later stop")
          rememberAction("turn/interrupt", { threadId: target.thread.id });
        if (transition === "a different turn") target.turn.id = "replacement";
        if (transition === "the omission window expires")
          await vi.advanceTimersByTimeAsync(30_000);

        listed = true;
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual(
          expected
            ? [
                expect.objectContaining({
                  threadId: target.thread.id,
                  turnId: originalTurnId,
                }),
              ]
            : [],
        );
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("excludes sub-agents and turns only observed waiting on approval", async () => {
    const child = session("child");
    Object.assign(child.thread, { source: { subAgent: "review" } });
    const waiting = session("waiting");
    Object.assign(waiting.thread.status, {
      activeFlags: ["waitingOnApproval"],
    });
    const { state } = harness(child, waiting);
    await state.collectCodexNativeUsageLimitCandidates();

    fail(child);
    fail(waiting);
    waiting.thread.status = { type: "systemError" };
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
  });

  it.each(["absent", "passive", "changed", "active", "stop", "attempted"])(
    "projects a read-only interrupted renderer miss only for a verified peer: %s",
    async (kind) => {
      const target = session("stopped", "notLoaded", "interrupted");
      if (kind === "active") target.thread.status.type = "active";
      if (kind === "changed") target.turn.id = "new-turn";
      const listed = ["passive", "changed", "active"].includes(kind);
      const { state, startTurn, request, rememberAction, storage } = harness(
        ...(listed ? [target] : []),
      );
      if (listed && kind !== "active") {
        const original = request.getMockImplementation()!;
        request.mockImplementation(async (method, params) =>
          method === "thread/loaded/list"
            ? { data: [], nextCursor: null }
            : original(method, params),
        );
      }
      if (kind === "attempted")
        storage.set(
          continuationMarkerKey,
          JSON.stringify({ "stopped:stopped-turn": { status: "attempted" } }),
        );
      const { jobId } = state.startCodexInterruptedContinuation(
        "stopped",
        "resume-peer",
        Date.now() - 500,
        "stopped-turn",
      );
      if (kind === "stop")
        rememberAction("turn/interrupt", { threadId: "stopped" });
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "completed",
          intent: "InterruptedResume",
          submitted: false,
          mutationAttempted: false,
        }),
      );
      const job = state.readCodexContinuationJob(jobId);
      if (kind === "absent" || kind === "passive")
        expect(job).toMatchObject({ interruptedRendererMiss: true });
      else expect(job).not.toHaveProperty("interruptedRendererMiss");
      expect(startTurn).not.toHaveBeenCalled();
    },
  );

  it("observes a new usage limit between scans after an interrupted Continue", async () => {
    const target = session("interrupted-repeat", "idle", "interrupted");
    const { state, startTurn } = harness(target);
    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "first",
      true,
    );
    const head = scan!.readyInterruptedTurns![0];
    startTurn.mockImplementationOnce(async () => {
      target.turn.id = "resumed-and-limited";
      fail(target);
      return { turn: { id: target.turn.id, status: "inProgress" } };
    });
    const { jobId } = state.startCodexInterruptedContinuation(
      head.threadId,
      "resume-stopped",
      head.readAtMs,
      head.turnId,
    );
    const waitFor = (status: string) =>
      vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({ status }),
      );
    await waitFor("prepared");
    expect(state.confirmCodexContinuation(jobId).started).toBe(true);
    await waitFor("confirmed");
    expect(state.commitCodexContinuation(jobId).started).toBe(true);
    await waitFor("completed");
    expect(startTurn).toHaveBeenCalledTimes(1);
    const next = await state.collectCodexNativeUsageLimitCandidates([], "next");
    expect(next?.candidates).toEqual([
      expect.objectContaining({
        threadId: head.threadId,
        turnId: "resumed-and-limited",
      }),
    ]);
  });

  it("continues all six current interrupted heads exactly once alongside usage-limited chats", async () => {
    const interrupted = Array.from({ length: 6 }, (_, i) =>
      session(`stopped-${i}`, "idle", "interrupted"),
    );
    const limited = [session("limited-1"), session("limited-2")];
    for (const target of [...interrupted, ...limited])
      Object.assign(target.thread, { updatedAt: 1 });
    for (const target of limited) fail(target);
    const saved = session("saved-only", "notLoaded", "interrupted");
    const { state, startTurn, request } = harness(
      ...interrupted,
      ...limited,
      saved,
    );
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? {
            data: [...interrupted, ...limited].map(({ thread }) => thread.id),
            nextCursor: null,
          }
        : original(method, params),
    );
    startTurn.mockImplementation(async ({ threadId }) => ({
      turn: { id: `${threadId}-continued`, status: "inProgress" },
    }));
    const scan = await state.collectCodexNativeUsageLimitCandidates();
    expect(scan?.interruptedTurns).toHaveLength(7);
    expect(scan?.readyInterruptedTurns).toHaveLength(6);
    expect(scan?.candidates).toHaveLength(2);
    const jobs = [
      ...scan!.readyInterruptedTurns!.map(({ threadId, turnId, readAtMs }) =>
        state.startCodexInterruptedContinuation(
          threadId,
          `resume-${threadId}`,
          readAtMs,
          turnId,
        ),
      ),
      ...scan!.candidates.map(({ threadId, turnId, model, observedAtMs }) =>
        state.startCodexUsageLimitContinuation(
          threadId,
          `resume-${threadId}`,
          model,
          observedAtMs,
          turnId,
          true,
        ),
      ),
    ];
    const waitForJobs = (status: string) =>
      vi.waitFor(() => {
        for (const { jobId } of jobs)
          expect(state.readCodexContinuationJob(jobId)).toMatchObject({
            status,
          });
      });
    expect(jobs.every(({ started }) => started)).toBe(true);
    await waitForJobs("prepared");
    for (const { jobId } of jobs)
      expect(state.confirmCodexContinuation(jobId).started).toBe(true);
    await waitForJobs("confirmed");
    expect(startTurn).not.toHaveBeenCalled();
    for (const { jobId } of jobs)
      expect(state.commitCodexContinuation(jobId).started).toBe(true);
    await vi.waitFor(() => {
      for (const { jobId } of jobs)
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          submitted: true,
        });
    });
    for (const { jobId } of jobs) state.commitCodexContinuation(jobId);
    expect(startTurn).toHaveBeenCalledTimes(8);
    for (const { thread } of [...interrupted, ...limited])
      expect(startTurn).toHaveBeenCalledWith({
        threadId: thread.id,
        input: [{ type: "text", text: "continue" }],
      });
    expect(
      request.mock.calls.filter(([method]) => method === "thread/list"),
    ).toHaveLength(1);
    const next = await state.collectCodexNativeUsageLimitCandidates();
    expect(next?.readyInterruptedTurns ?? []).toEqual([]);
    expect(next?.candidates).toEqual([]);
  });

  it("counts and continues only three main chats among five interrupted loaded threads", async () => {
    const main = session("main");
    const fork = session("main-fork");
    const classified = session("classified-main");
    const worker = session("worker");
    const taggedWorker = session("tagged-worker");
    Object.assign(main.thread, { source: "appServer", isSubagent: false });
    Object.assign(fork.thread, {
      source: "appServer",
      forkedFromId: main.thread.id,
    });
    Object.assign(classified.thread, {
      source: undefined,
      threadSource: "user",
    });
    Object.assign(worker.thread, {
      source: "subagent",
      threadSource: "user",
    });
    Object.assign(taggedWorker.thread, {
      source: "subAgentThreadSpawn",
      threadSource: "user",
    });
    const sessions = [main, fork, classified, worker, taggedWorker];
    const { state, startTurn } = harness(...sessions);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);

    for (const target of sessions) fail(target);
    const scan = await state.collectCodexNativeUsageLimitCandidates();
    const mainChats = [main, fork, classified].map(({ thread }) => thread.id);
    expect(scan?.complete).toBe(true);
    expect(scan?.candidates.map(({ threadId }) => threadId)).toEqual(mainChats);
    expect(scan?.conflictingThreadIds).toEqual([
      worker.thread.id,
      taggedWorker.thread.id,
    ]);

    startTurn.mockImplementation(async ({ threadId }) => ({
      turn: { id: `${threadId}-continued`, status: "inProgress" },
    }));
    for (const candidate of scan!.candidates) {
      const { started, jobId } = state.startCodexUsageLimitContinuation(
        candidate.threadId,
        `recover-${candidate.threadId}`,
        candidate.model,
        candidate.observedAtMs,
        candidate.turnId,
        true,
      );
      expect(started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "prepared",
        }),
      );
      expect(state.confirmCodexContinuation(jobId).started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "confirmed",
        }),
      );
      expect(state.commitCodexContinuation(jobId).started).toBe(true);
      await vi.waitFor(() =>
        expect(state.readCodexContinuationJob(jobId)).toMatchObject({
          status: "completed",
          submitted: true,
        }),
      );
    }
    expect(startTurn.mock.calls).toEqual(
      mainChats.map((threadId) => [
        { threadId, input: [{ type: "text", text: "continue" }] },
      ]),
    );
  });

  it("treats a paused main thread with an interrupted latest turn as recoverable", async () => {
    const paused = session("paused-main", "paused", "interrupted");
    paused.turn.error = null;
    const { state } = harness(paused);

    const scan = await state.collectCodexNativeUsageLimitCandidates();

    expect(scan?.complete).toBe(true);
    expect(scan?.readyInterruptedTurns).toEqual([
      expect.objectContaining({
        threadId: paused.thread.id,
        turnId: paused.turn.id,
      }),
    ]);
    expect(scan?.candidates).toEqual([]);
  });

  it.each([
    "subAgentReview",
    "subAgentCompact",
    "subAgentThreadSpawn",
    "subagent_review",
    "subagent_compact",
    "subagent_thread_spawn_main-thread_d1",
  ])(
    "excludes the App Server %s source from usage-limit candidates",
    async (source) => {
      const target = session(`worker-${source}`);
      Object.assign(target.thread, { source, threadSource: "user" });
      const { state } = harness(target);
      fail(target);

      const scan = await state.collectCodexNativeUsageLimitCandidates();

      expect(scan?.complete).toBe(true);
      expect(scan?.candidates).toEqual([]);
      expect(scan?.conflictingThreadIds).toEqual([target.thread.id]);
    },
  );

  it.each(["archived", "ephemeral"])(
    "does not count a failed chat with malformed %s metadata",
    async (flag) => {
      const target = session("malformed-ownership-chat");
      const { state } = harness(target);
      await state.collectCodexNativeUsageLimitCandidates();
      fail(target);
      Object.assign(target.thread, { [flag]: "true" });

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
    },
  );

  it("invalidates prior evidence immediately on user action or a durable attempt", async () => {
    const stopped = session("stopped");
    const submitted = session("submitted");
    const { state, rememberAction, storage } = harness(stopped, submitted);
    await state.collectCodexNativeUsageLimitCandidates();
    fail(stopped);
    fail(submitted);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toHaveLength(2);

    rememberAction("turn/interrupt", { threadId: "stopped" });
    storage.set(
      "ccswitch-codex-continuations-v1",
      JSON.stringify({ "submitted:submitted-turn": { status: "attempted" } }),
    );
    expect(
      state.getCodexNativeUsageLimitCandidate("stopped", "stopped-turn"),
    ).toBeNull();
    expect(
      state.getCodexNativeUsageLimitCandidate("submitted", "submitted-turn"),
    ).toBeNull();
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
  });

  it.each([
    { threadCount: 2, markerCount: 4 },
    { threadCount: 12, markerCount: 2_048 },
  ])(
    "reads $markerCount continuation markers once per collection for $threadCount eligible threads",
    async ({ threadCount, markerCount }) => {
      const sessions = Array.from({ length: threadCount }, (_, index) =>
        session(`candidate-${index}`),
      );
      const { state, storage, readContinuationMarkers } = harness(...sessions);
      const markers = Object.fromEntries(
        Array.from({ length: markerCount }, (_, index) => [
          `previous-${index}:previous-${index}-turn`,
          { status: "attempted" },
        ]),
      );
      storage.set(continuationMarkerKey, JSON.stringify(markers));

      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      expect(readContinuationMarkers).not.toHaveBeenCalled();

      for (const target of sessions) fail(target);
      for (let poll = 0; poll < 2; poll++) {
        readContinuationMarkers.mockClear();
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toHaveLength(threadCount);
        expect(readContinuationMarkers).toHaveBeenCalledTimes(1);
      }

      const [marked] = sessions;
      markers[`${marked.thread.id}:${marked.turn.id}`] = {
        status: "attempted",
      };
      storage.set(continuationMarkerKey, JSON.stringify(markers));
      expect(
        state.getCodexNativeUsageLimitCandidate(
          marked.thread.id,
          marked.turn.id,
        ),
      ).toBeNull();
      readContinuationMarkers.mockClear();
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(
        sessions
          .slice(1)
          .map(({ thread }) =>
            expect.objectContaining({ threadId: thread.id }),
          ),
      );
      expect(readContinuationMarkers).toHaveBeenCalledTimes(1);

      storage.set(continuationMarkerKey, "[]");
      readContinuationMarkers.mockClear();
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      expect(readContinuationMarkers).toHaveBeenCalledTimes(1);
    },
  );

  it("does not recertify a stopped turn that is still running while the stop settles", async () => {
    const stopped = session("stopped");
    const { state, rememberAction } = harness(stopped);
    await state.collectCodexNativeUsageLimitCandidates();

    rememberAction("turn/interrupt", { threadId: stopped.thread.id });
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    rememberAction("turn/start", { threadId: stopped.thread.id });
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(stopped);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);

    stopped.thread.status.type = "active";
    stopped.turn.id = "new-user-turn";
    stopped.turn.status = "inProgress";
    stopped.turn.error = null;
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(stopped);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([
      expect.objectContaining({
        threadId: stopped.thread.id,
        turnId: "new-user-turn",
      }),
    ]);
  });

  it("observes a different turn that started after a recorded stop", async () => {
    vi.useFakeTimers();
    try {
      const stopAtSeconds = 1_800_000_000;
      const stopAtMs = stopAtSeconds * 1_000 + 100;
      vi.setSystemTime(stopAtMs);
      const replaced = session("replaced");
      const sameSecond = session("same-second-replacement");
      const older = session("older");
      const equal = session("same-stop-time");
      const unknown = session("unknown-precision");
      const wrongSecond = session("wrong-second");
      const sameId = session("same-turn-id");
      const uuidAt = (atMs: number) => {
        const hex = atMs.toString(16).padStart(12, "0");
        return `${hex.slice(0, 8)}-${hex.slice(8)}-7000-8000-000000000000`;
      };
      sameId.turn.id = uuidAt(stopAtMs + 1);
      const targets = [
        { target: replaced, id: "next-second", seconds: stopAtSeconds + 1 },
        { target: sameSecond, id: uuidAt(stopAtMs + 1) },
        { target: older, id: uuidAt(stopAtMs - 1) },
        { target: equal, id: uuidAt(stopAtMs) },
        { target: unknown, id: "unverified-latest" },
        { target: wrongSecond, id: uuidAt(stopAtMs + 1_000) },
        { target: sameId, id: sameId.turn.id },
      ];
      const { state, rememberAction } = harness(
        ...targets.map(({ target }) => target),
      );
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      for (const { target, id, seconds = stopAtSeconds } of targets) {
        rememberAction("turn/interrupt", { threadId: target.thread.id });
        target.turn.id = id;
        Object.assign(target.turn, { startedAt: seconds });
      }

      vi.setSystemTime((stopAtSeconds + 2) * 1_000);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      for (const { target } of targets) fail(target);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual(
        [replaced, sameSecond].map((target) =>
          expect.objectContaining({
            threadId: target.thread.id,
            turnId: target.turn.id,
          }),
        ),
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps exact running proof across a failed read and a temporary pending approval", async () => {
    const tracked = session("tracked");
    const acknowledged = session("acknowledged");
    const { state, request, rememberAction, captureTurnStart } = harness(
      tracked,
      acknowledged,
    );
    await state.collectCodexNativeUsageLimitCandidates();

    const params = {
      threadId: acknowledged.thread.id,
      model: acknowledged.thread.model,
    };
    rememberAction("turn/start", params);
    const observe = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    );
    expect(observe).toBeTypeOf("function");
    observe?.({ turn: structuredClone(acknowledged.turn) });
    fail(tracked);
    fail(acknowledged);
    Object.assign(acknowledged.thread, { pendingApproval: true });

    const original = request.getMockImplementation();
    request.mockImplementation(async (method, params) => {
      if (method === "thread/read" && params.threadId === tracked.thread.id)
        throw new Error("Temporary fixture read failure");
      return original?.(method, params);
    });
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );
    for (const { thread, turn } of [tracked, acknowledged])
      expect(
        state.getCodexNativeUsageLimitCandidate(thread.id, turn.id),
      ).toBeNull();

    Object.assign(acknowledged.thread, { pendingApproval: false });
    request.mockImplementation(original!);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual(
      [tracked, acknowledged].map(({ thread, turn }) =>
        expect.objectContaining({ threadId: thread.id, turnId: turn.id }),
      ),
    );
  });

  it("scopes active evidence to the current verified local source and renderer", async () => {
    const tracked = session("tracked");
    const { state, request, makeClient, retire } = harness(tracked);
    await state.collectCodexNativeUsageLimitCandidates();
    fail(tracked);

    state.appServerClients = [makeClient("remote")];
    request.mockClear();
    expect(await state.collectCodexNativeUsageLimitCandidates()).toBeNull();
    expect(request).not.toHaveBeenCalled();

    state.appServerClients = [makeClient()];
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    tracked.thread.status.type = "active";
    tracked.turn.status = "inProgress";
    await state.collectCodexNativeUsageLimitCandidates();
    fail(tracked);
    retire();
    expect(await state.collectCodexNativeUsageLimitCandidates()).toBeNull();
  });

  it("distinguishes a failed loaded-session read from a verified empty snapshot", async () => {
    const { state, request } = harness();
    request.mockRejectedValueOnce(
      new Error("Fixture session list unavailable"),
    );
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    expect(request.mock.calls).toEqual([
      ["thread/loaded/list", { cursor: null, limit: 32 }],
      [
        "thread/list",
        {
          cursor: null,
          limit: 32,
          sortKey: "updated_at",
          sortDirection: "desc",
          archived: false,
          sourceKinds: ["vscode", "appServer", "cli"],
          modelProviders: [],
        },
      ],
      ["thread/loaded/list", { cursor: null, limit: 32 }],
      [
        "thread/list",
        {
          cursor: null,
          limit: 32,
          sortKey: "updated_at",
          sortDirection: "desc",
          archived: false,
          sourceKinds: ["vscode", "appServer", "cli"],
          modelProviders: [],
        },
      ],
    ]);
  });

  it("publishes only independently verified candidates when another latest-turn read fails", async () => {
    const unreadable = session("unreadable");
    const verified = session("verified");
    const { state, request } = harness(unreadable, verified);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    fail(unreadable);
    fail(verified);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (
        method === "thread/turns/list" &&
        params.threadId === unreadable.thread.id
      )
        throw new Error("Fixture latest turn unavailable");
      return original(method, params);
    });
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan([
        expect.objectContaining({ threadId: verified.thread.id }),
      ]),
    );
    verified.turn.status = "completed";
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
      candidates: [],
      complete: false,
      conflictingThreadIds: [verified.thread.id],
    });
    request.mockImplementation(original);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([expect.objectContaining({ threadId: unreadable.thread.id })]);
  });

  it.each(["thread/read", "thread/turns/list"])(
    "publishes verified peers across stalled %s batches without overlapping scans",
    async (stalledMethod) => {
      vi.useFakeTimers();
      try {
        const verified = session("verified");
        const stalled = Array.from({ length: 16 }, (_, index) =>
          session(`stalled-${index}`),
        );
        const targets = [...stalled.slice(0, 8), verified, ...stalled.slice(8)];
        const { state, request } = harness(...targets);
        await state.collectCodexNativeUsageLimitCandidates();
        for (const target of targets) fail(target);
        const original = request.getMockImplementation()!;
        request.mockClear();
        request.mockImplementation(async (method, params) => {
          if (
            method === stalledMethod &&
            params.threadId !== verified.thread.id
          )
            return new Promise(() => {});
          return original(method, params);
        });

        const firstPoll = state.collectCodexNativeUsageLimitCandidates();
        const secondPoll = state.collectCodexNativeUsageLimitCandidates();
        const calls = (method: string) =>
          request.mock.calls.filter(([name]) => name === method);
        await vi.advanceTimersByTimeAsync(2_499);
        expect(calls(stalledMethod)).toHaveLength(8);
        await vi.advanceTimersByTimeAsync(501);
        const partial = {
          candidates: [
            expect.objectContaining({ threadId: verified.thread.id }),
          ],
          complete: false,
        };
        expect(await firstPoll).toEqual(partial);
        expect(await secondPoll).toEqual(partial);
        expect(calls("thread/loaded/list")).toHaveLength(1);
        expect(calls(stalledMethod)).toHaveLength(targets.length);

        await vi.advanceTimersByTimeAsync(2_000);
        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
          partial,
        );
        request.mockImplementation(original);
        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
          candidates: targets.map(({ thread }) =>
            expect.objectContaining({ threadId: thread.id }),
          ),
          complete: true,
        });
        expect(calls("thread/loaded/list")).toHaveLength(2);
        expect(calls(stalledMethod)).toHaveLength(targets.length * 2);
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it.each([
    { idleCount: 1, cursors: [null] },
    { idleCount: 64, cursors: [null, "32", "64"] },
  ])(
    "bounds history requests on repeated polls with $idleCount idle sessions",
    async ({ idleCount, cursors }) => {
      const running = session("running");
      const idle = Array.from({ length: idleCount }, (_, index) =>
        session(`idle-${index}`, "idle"),
      );
      const sessions = [...idle, running];
      const { state, request } = harness(...sessions);
      const pages = cursors.map((cursor) => [
        "thread/loaded/list",
        { cursor, limit: 32 },
      ]);
      const metadata = sessions.map(({ thread }) => [
        "thread/read",
        { threadId: thread.id, includeTurns: false },
      ]);
      const latest = [
        "thread/turns/list",
        {
          threadId: running.thread.id,
          cursor: null,
          limit: 1,
          sortDirection: "desc",
          itemsView: "notLoaded",
        },
      ];

      for (const stopped of [false, false, true, true]) {
        if (stopped) fail(running);
        request.mockClear();
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual(
          stopped
            ? [expect.objectContaining({ threadId: running.thread.id })]
            : [],
        );
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/loaded/list",
          ),
        ).toEqual(pages);
        expect(
          request.mock.calls.filter(([method]) => method === "thread/read"),
        ).toEqual(metadata);
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/turns/list",
          ),
        ).toEqual([latest]);
        expect(request).toHaveBeenCalledTimes(
          pages.length + metadata.length + 1 + cursors.length,
        );
      }
    },
  );

  it.each([1, 64])(
    "bounds cold turn discovery and reuses unchanged idle metadata for %i chats",
    async (idleCount) => {
      const idle = Array.from({ length: idleCount }, (_, index) =>
        (() => {
          const target = session(`cold-idle-${index}`, "idle", "completed");
          Object.assign(target.thread, { updatedAt: 1 });
          return target;
        })(),
      );
      const { state, request } = harness(...idle);
      const headReads = () =>
        request.mock.calls.filter(([method]) => method === "thread/turns/list");

      const first = await state.collectCodexNativeUsageLimitCandidates(
        [],
        "cold-scan",
      );
      expect(first?.complete).toBe(idleCount === 1);
      expect(headReads()).toHaveLength(Math.min(idleCount, 32));
      if (idleCount > 32) expect(first?.scanInProgress).toBe(true);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates([], "cold-scan"),
      ).toEqual([]);
      expect(headReads()).toHaveLength(idleCount);
      for (const scanId of ["cold-recheck", "cold-recheck-again"]) {
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates([], scanId),
        ).toEqual([]);
        expect(headReads()).toHaveLength(idleCount);
      }

      const stopped = idle.at(-1)!;
      stopped.turn.status = "interrupted";
      Object.assign(stopped.thread, { updatedAt: 2 });
      const updated = await state.collectCodexNativeUsageLimitCandidates(
        [],
        "changed-head",
      );
      expectCompleteScan(updated).toEqual([]);
      expect(updated?.interruptedTurns).toEqual([
        expect.objectContaining({ threadId: stopped.thread.id }),
      ]);
      expect(headReads()).toHaveLength(idleCount + 1);
      expect(headReads().at(-1)?.[1]).toMatchObject({
        limit: 1,
        itemsView: "notLoaded",
      });
    },
  );

  it.each([
    [1, "notLoaded"],
    [273, "notLoaded"],
    [1, "idle"],
    [273, "systemError"],
  ] as const)(
    "bounds metadata and head reads across repeated polls for %i saved %s chats",
    async (savedCount, status) => {
      const saved = Array.from({ length: savedCount }, (_, index) =>
        session(`saved-history-${index}`, status, "completed"),
      );
      const interrupted = saved.at(-1)!;
      interrupted.turn.status = "interrupted";
      const { state, request } = harness(...saved);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (method === "thread/loaded/list")
          return { data: [], nextCursor: null };
        return original(method, params);
      });
      const reads = (method: string) =>
        request.mock.calls.filter(([name]) => name === method);

      for (let done = 0; done < savedCount; done += 32) {
        request.mockClear();
        const scan = await state.collectCodexNativeUsageLimitCandidates(
          [],
          "saved-history-first-sweep",
          true,
        );
        const last = done + 32 >= savedCount;
        expect(scan?.complete).toBe(last);
        if (!last) expect(scan?.scanInProgress).toBe(true);
        expect(scan?.candidates).toEqual([]);
        expect(scan?.interruptedTurns).toEqual(
          last
            ? [expect.objectContaining({ threadId: interrupted.thread.id })]
            : undefined,
        );
        const expectedThreads = saved.slice(done, done + 32);
        expect(reads("thread/read")).toEqual(
          expectedThreads.map(({ thread }) => [
            "thread/read",
            { threadId: thread.id, includeTurns: false },
          ]),
        );
        expect(reads("thread/turns/list")).toEqual(
          expectedThreads.map(({ thread }) => [
            "thread/turns/list",
            {
              threadId: thread.id,
              cursor: null,
              limit: 1,
              sortDirection: "desc",
              itemsView: "notLoaded",
            },
          ]),
        );
        expect(reads("thread/list").length).toBeLessThanOrEqual(8);
      }
      request.mockClear();
      if (savedCount > 256) {
        const firstPage = await state.collectCodexNativeUsageLimitCandidates(
          [],
          "saved-history-next-sweep",
          true,
        );
        expect(firstPage?.scanInProgress).toBe(true);
      }
      const next = await state.collectCodexNativeUsageLimitCandidates(
        [],
        "saved-history-next-sweep",
        true,
      );
      expectCompleteScan(next).toEqual([]);
      expect(next?.interruptedTurns).toEqual([
        expect.objectContaining({ threadId: interrupted.thread.id }),
      ]);
      expect(
        reads("thread/read").every(
          ([, params]) => params.threadId === interrupted.thread.id,
        ),
      ).toBe(true);
    },
  );

  it("restarts capped persisted pagination when cold discovery begins", async () => {
    const stopped = session("saved-before-cursor", "idle", "interrupted");
    const workers = Array.from({ length: 256 }, (_, index) => {
      const worker = session(`saved-worker-${index}`, "idle", "completed");
      Object.assign(worker.thread, { parentThreadId: stopped.thread.id });
      return worker;
    });
    const { state, request } = harness(stopped, ...workers);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );
    const listCursors = () =>
      request.mock.calls
        .filter(([method]) => method === "thread/list")
        .map(([, params]) => params.cursor);

    const warm = await state.collectCodexNativeUsageLimitCandidates();
    expect(warm?.complete).toBe(false);
    expect(warm?.interruptedTurns).toBeUndefined();
    const firstWindow = [null, "32", "64", "96", "128", "160", "192", "224"];
    expect(listCursors()).toEqual(firstWindow);

    request.mockClear();
    const scan = () =>
      state.collectCodexNativeUsageLimitCandidates(
        [],
        "first-cold-sweep",
        true,
      );
    const first = await scan();
    expect(first?.scanInProgress).toBe(true);
    expect(first?.interruptedTurns).toEqual([
      expect.objectContaining({ threadId: stopped.thread.id }),
    ]);
    expect(listCursors()).toEqual(firstWindow);

    request.mockClear();
    expectCompleteScan(await scan()).toEqual([]);
    expect(listCursors()).toEqual(["256"]);
  });

  it("continues a saved sweep past a full budget of exact ownership denials", async () => {
    const workers = Array.from({ length: 32 }, (_, index) =>
      session(`saved-worker-${index}`, "notLoaded", "completed"),
    );
    const stopped = session(
      "saved-stop-after-workers",
      "notLoaded",
      "interrupted",
    );
    const { state, request } = harness(...workers, stopped);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) => {
      if (method === "thread/loaded/list")
        return { data: [], nextCursor: null };
      if (method === "thread/read") {
        const worker = workers.find(
          ({ thread }) => thread.id === params.threadId,
        );
        if (worker)
          return { thread: { ...worker.thread, agentRole: "worker" } };
      }
      return original(method, params);
    });
    const scan = () =>
      state.collectCodexNativeUsageLimitCandidates(
        [],
        "saved-worker-sweep",
        true,
      );
    const exactReads = () =>
      request.mock.calls.filter(([method]) => method === "thread/read");

    const first = await scan();
    expect(first?.scanInProgress).toBe(true);
    expect(first?.conflictingThreadIds).toEqual(
      workers.map(({ thread }) => thread.id),
    );
    expect(exactReads()).toHaveLength(32);

    request.mockClear();
    const second = await scan();
    expectCompleteScan(second).toEqual([]);
    expect(second?.conflictingThreadIds).toEqual(first?.conflictingThreadIds);
    expect(second?.interruptedTurns).toEqual([
      expect.objectContaining({ threadId: stopped.thread.id }),
    ]);
    expect(exactReads()).toEqual([
      ["thread/read", { threadId: stopped.thread.id, includeTurns: false }],
    ]);
  });

  it("rechecks unchanged saved metadata after a new action on that thread", async () => {
    const changed = session("saved-action", "notLoaded", "completed");
    const unchanged = session("saved-no-action", "notLoaded", "completed");
    const { state, request, rememberAction } = harness(changed, unchanged);
    const original = request.getMockImplementation()!;
    request.mockImplementation(async (method, params) =>
      method === "thread/loaded/list"
        ? { data: [], nextCursor: null }
        : original(method, params),
    );

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(
        [],
        "saved-before-action",
        true,
      ),
    ).toEqual([]);
    rememberAction("turn/interrupt", { threadId: changed.thread.id });
    changed.turn.status = "interrupted";
    request.mockClear();

    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "saved-after-action",
      true,
    );
    expectCompleteScan(scan).toEqual([]);
    expect(scan?.interruptedTurns).toEqual([
      expect.objectContaining({ threadId: changed.thread.id }),
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/read"),
    ).toEqual([
      ["thread/read", { threadId: changed.thread.id, includeTurns: false }],
    ]);
  });

  it("finishes an idle sweep that outlasts the negative cache lifetime", async () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      vi.useRealTimers();
    });
    const idle = Array.from({ length: 353 }, (_, index) => {
      const target = session(`slow-idle-${index}`, "idle", "completed");
      Object.assign(target.thread, { updatedAt: 1 });
      return target;
    });
    const stopped = idle.at(-1)!;
    stopped.turn.status = "interrupted";
    const { state, request } = harness(...idle);

    for (let inspected = 32; inspected < idle.length; inspected += 32) {
      const scan = await state.collectCodexNativeUsageLimitCandidates(
        [],
        "slow-sweep",
      );
      expect(scan).toMatchObject({ complete: false, scanInProgress: true });
      expect(
        request.mock.calls.filter(([method]) => method === "thread/turns/list"),
      ).toHaveLength(inspected);
      await vi.advanceTimersByTimeAsync(3_000);
    }
    const scan = await state.collectCodexNativeUsageLimitCandidates(
      [],
      "slow-sweep",
    );
    expectCompleteScan(scan).toEqual([]);
    expect(scan?.interruptedTurns).toEqual([
      expect.objectContaining({ threadId: stopped.thread.id }),
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/turns/list"),
    ).toHaveLength(idle.length);
  });

  it("retains more than 64 exact start acknowledgements until their turns can be read", async () => {
    const running = Array.from({ length: 65 }, (_, index) =>
      session(`running-${index}`),
    );
    const { state, rememberAction, captureTurnStart } = harness(...running);
    for (const target of running) {
      const params = { threadId: target.thread.id, model: target.thread.model };
      rememberAction("turn/start", params);
      const observe = captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        params,
      );
      expect(observe).toBeTypeOf("function");
      observe?.({ turn: structuredClone(target.turn) });
      fail(target);
    }
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual(
      running.map(({ thread, turn }) =>
        expect.objectContaining({ threadId: thread.id, turnId: turn.id }),
      ),
    );
  });

  it("rejects a nonconsecutive loaded-session cursor cycle", async () => {
    const { state, request } = harness();
    let loadedCall = 0;
    request.mockImplementation(async (method) => {
      if (method === "thread/list")
        return { data: [], readStates: {}, nextCursor: null };
      const responses = [
        { data: [], nextCursor: "second" },
        { data: [], nextCursor: "third" },
        { data: [], nextCursor: "second" },
      ];
      return responses[loadedCall++];
    });
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );
    expect(
      request.mock.calls.filter(([method]) => method === "thread/loaded/list"),
    ).toEqual([
      ["thread/loaded/list", { cursor: null, limit: 32 }],
      ["thread/loaded/list", { cursor: "second", limit: 32 }],
      ["thread/loaded/list", { cursor: "third", limit: 32 }],
    ]);
    expect(
      request.mock.calls.filter(([method]) => method === "thread/list"),
    ).toEqual([
      [
        "thread/list",
        {
          cursor: null,
          limit: 32,
          sortKey: "updated_at",
          sortDirection: "desc",
          archived: false,
          sourceKinds: ["vscode", "appServer", "cli"],
          modelProviders: [],
        },
      ],
    ]);
  });

  it("uses the exact latest turn model when thread metadata omits it", async () => {
    const sampled = session("sampled");
    const acknowledged = session("acknowledged");
    const changed = session("changed");
    const conflicting = session("conflicting");
    const running = [sampled, acknowledged, changed, conflicting];
    for (const target of running) {
      Object.assign(target.turn, { model: target.thread.model });
      if (target !== conflicting)
        Object.assign(target.thread, { model: undefined });
    }
    Object.assign(conflicting.turn, { model: "another-model" });
    acknowledged.thread.status.type = "idle";
    const { state, rememberAction, captureTurnStart } = harness(...running);
    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual([]);
    const params = { threadId: acknowledged.thread.id, model: "request-model" };
    rememberAction("turn/start", params);
    const observe = captureTurnStart(
      state.appServerClients[0],
      "turn/start",
      params,
    );
    expect(observe).toBeTypeOf("function");
    observe?.({ turn: structuredClone(acknowledged.turn) });
    for (const target of running) fail(target);
    Object.assign(changed.turn, { model: "another-model" });

    expectCompleteScan(
      await state.collectCodexNativeUsageLimitCandidates(),
    ).toEqual(
      [sampled, acknowledged].map(({ thread, turn }) =>
        expect.objectContaining({
          threadId: thread.id,
          turnId: turn.id,
          model: "request-model",
          modelProvider: "openai",
        }),
      ),
    );
  });

  it("observes exact turns when the app server omits model metadata", async () => {
    const sampled = session("sampled");
    const retained = session("retained");
    const acknowledged = session("acknowledged");
    const modelFromStart = session("model-from-start");
    const unmatched = session("unmatched");
    const unknown = session("unknown");
    const malformed = session("malformed");
    const targets = [
      sampled,
      retained,
      acknowledged,
      modelFromStart,
      unmatched,
      unknown,
      malformed,
    ];
    for (const target of targets) {
      if (target !== retained) Object.assign(target.thread, { model: null });
    }
    for (const target of [acknowledged, modelFromStart, unmatched])
      target.thread.status.type = "idle";
    Object.assign(unknown.turn, { model: "unknown" });
    Object.assign(malformed.turn, { model: { id: "request-model" } });
    const { state, rememberAction, captureTurnStart } = harness(...targets);
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(),
    );

    for (const target of [acknowledged, modelFromStart, unmatched]) {
      const params = {
        threadId: target.thread.id,
        ...(target === acknowledged ? {} : { model: "request-model" }),
      };
      rememberAction("turn/start", params);
      const observe = captureTurnStart(
        state.appServerClients[0],
        "turn/start",
        params,
      );
      expect(observe).toBeTypeOf("function");
      observe?.({ turn: structuredClone(target.turn) });
    }
    unmatched.turn.id = "different-turn";
    Object.assign(retained.thread, { model: null });
    for (const target of targets) fail(target);
    expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
      incompleteScan(
        [sampled, retained, acknowledged, modelFromStart].map((target) =>
          expect.objectContaining({
            threadId: target.thread.id,
            turnId: target.turn.id,
            model:
              target === retained || target === modelFromStart
                ? "request-model"
                : null,
          }),
        ),
      ),
    );
  });

  it("keeps verified candidates during a delayed scan while action and marker evidence match", async () => {
    vi.useFakeTimers();
    try {
      const running = session("running");
      const stopped = session("stopped");
      const submitted = session("submitted");
      const unreadable = session("unreadable");
      const targets = [running, stopped, submitted, unreadable];
      const { state, request, rememberAction, storage } = harness(...targets);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      for (const target of targets) fail(target);
      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expect(scan?.complete).toBe(true);
      const candidates = scan?.candidates;
      expect(candidates?.map(({ threadId }) => threadId)).toEqual(
        targets.map(({ thread }) => thread.id),
      );

      const original = request.getMockImplementation();
      request.mockImplementation(async (method, params) => {
        if (
          method === "thread/read" &&
          params.threadId === unreadable.thread.id
        )
          throw new Error("Temporary fixture read failure");
        if (method === "thread/read" || method === "thread/turns/list")
          await new Promise((resolve) => setTimeout(resolve, 2_000));
        return original?.(method, params);
      });
      const delayed = state.collectCodexNativeUsageLimitCandidates();
      await vi.advanceTimersByTimeAsync(2_000);
      rememberAction("turn/interrupt", { threadId: stopped.thread.id });
      storage.set(
        "ccswitch-codex-continuations-v1",
        JSON.stringify({ [`${submitted.thread.id}:${submitted.turn.id}`]: {} }),
      );
      await vi.advanceTimersByTimeAsync(1_000);
      expect(await delayed).toEqual(incompleteScan([candidates?.[0]]));
      expect(
        state.getCodexNativeUsageLimitCandidate(
          unreadable.thread.id,
          unreadable.turn.id,
        ),
      ).toBeNull();

      running.turn.status = "interrupted";
      running.turn.error = null;
      await vi.advanceTimersByTimeAsync(1_000);
      expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual({
        candidates: [],
        complete: false,
        interruptedTurns: [
          {
            threadId: running.thread.id,
            turnId: running.turn.id,
            readAtMs: expect.any(Number),
          },
        ],
        readyInterruptedTurns: [
          {
            threadId: running.thread.id,
            turnId: running.turn.id,
            model: running.thread.model,
            readAtMs: expect.any(Number),
          },
        ],
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("rechecks interrupted and limited heads that expire before a slow inventory finishes", async () => {
    vi.useFakeTimers();
    try {
      const stopped = session("stopped", "idle", "interrupted");
      const limited = session("limited");
      fail(limited);
      const slow = Array.from({ length: 128 }, (_, i) => session(`slow-${i}`));
      const { state, request, startTurn } = harness(stopped, limited, ...slow);
      const original = request.getMockImplementation()!;
      request.mockImplementation(async (method, params) => {
        if (
          method === "thread/read" &&
          String(params.threadId).startsWith("slow-")
        )
          await new Promise((resolve) => setTimeout(resolve, 2_000));
        return original(method, params);
      });
      const poll = () =>
        state.collectCodexNativeUsageLimitCandidates(
          [],
          "slow-inventory",
          true,
        );
      const pending = poll();
      await vi.advanceTimersByTimeAsync(3_000);
      const first = await pending;
      expect(first?.readyInterruptedTurns).toHaveLength(1);
      expect(first?.candidates).toHaveLength(1);
      await vi.advanceTimersByTimeAsync(32_000);
      request.mockImplementation(original);
      request.mockClear();
      const stale = await poll();
      expect(stale?.readyInterruptedTurns).toBeUndefined();
      expect(stale?.candidates).toEqual([]);
      expect(stale?.complete).toBe(false);
      expect(stale?.scanInProgress).toBe(true);
      expect(request).not.toHaveBeenCalled();
      const fresh = await poll();
      expect(fresh?.complete).toBe(true);
      expect(fresh?.readyInterruptedTurns).toEqual([
        expect.objectContaining({ turnId: stopped.turn.id }),
      ]);
      expect(fresh?.candidates).toEqual([
        expect.objectContaining({ turnId: limited.turn.id }),
      ]);
      for (const target of [stopped, limited]) {
        expect(
          request.mock.calls.filter(
            ([method, params]) =>
              method === "thread/turns/list" &&
              params.threadId === target.thread.id &&
              params.limit === 1,
          ),
        ).toHaveLength(1);
      }
      expect(startTurn).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("expires previously verified candidates during an unusually long enumeration", async () => {
    vi.useFakeTimers();
    try {
      const running = session("running");
      const { state, request } = harness(running);
      expectCompleteScan(
        await state.collectCodexNativeUsageLimitCandidates(),
      ).toEqual([]);
      fail(running);
      const scan = await state.collectCodexNativeUsageLimitCandidates();
      expect(scan?.complete).toBe(true);
      const candidates = scan?.candidates;
      expect(candidates).toHaveLength(1);

      request.mockImplementation(async (method, { cursor }) => {
        await new Promise((resolve) => setTimeout(resolve, 2_000));
        if (method === "thread/list")
          return { data: [], readStates: {}, nextCursor: null };
        const next = Number(cursor ?? 0) + 1;
        return { data: [], nextCursor: next < 17 ? String(next) : null };
      });
      const firstPoll = state.collectCodexNativeUsageLimitCandidates();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await firstPoll).toEqual(incompleteScan(candidates));
      await vi.advanceTimersByTimeAsync(30_000);
      const overduePoll = state.collectCodexNativeUsageLimitCandidates();
      expect(await overduePoll).toEqual(incompleteScan());

      const resumedPoll = state.collectCodexNativeUsageLimitCandidates();
      await vi.advanceTimersByTimeAsync(3_000);
      expect(await resumedPoll).toEqual(incompleteScan());
      await vi.runAllTimersAsync();
      expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
        incompleteScan(),
      );

      const terminalPoll = state.collectCodexNativeUsageLimitCandidates();
      await vi.runAllTimersAsync();
      expectCompleteScan(await terminalPoll).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["current", "new action", "new generation"])(
    "rechecks a delayed scan at harvest with %s",
    async (change) => {
      vi.useFakeTimers();
      try {
        const running = session("running");
        const { state, request, rememberAction } = harness(running);
        expectCompleteScan(
          await state.collectCodexNativeUsageLimitCandidates(),
        ).toEqual([]);
        fail(running);
        request.mockClear();
        const original = request.getMockImplementation();
        request.mockImplementation(async (method, params) => {
          if (method === "thread/read" || method === "thread/turns/list")
            await new Promise((resolve) => setTimeout(resolve, 2_000));
          return original?.(method, params);
        });
        const firstPoll = state.collectCodexNativeUsageLimitCandidates();
        const overlappingPoll = state.collectCodexNativeUsageLimitCandidates();
        await vi.advanceTimersByTimeAsync(3_000);
        expect(await firstPoll).toEqual(incompleteScan());
        expect(await overlappingPoll).toEqual(incompleteScan());
        expect(request.mock.calls.map(([method]) => method)).toEqual([
          "thread/loaded/list",
          "thread/list",
          "thread/read",
          "thread/turns/list",
        ]);
        await vi.advanceTimersByTimeAsync(1_000);
        if (change === "new action")
          rememberAction("turn/interrupt", { threadId: running.thread.id });
        if (change === "new generation") state.runtimeGeneration++;
        request.mockImplementation(original!);
        expect(await state.collectCodexNativeUsageLimitCandidates()).toEqual(
          change === "current"
            ? {
                candidates: [
                  expect.objectContaining({ threadId: running.thread.id }),
                ],
                complete: true,
              }
            : change === "new generation"
              ? null
              : { candidates: [], complete: true },
        );
        expect(
          request.mock.calls.filter(
            ([method]) => method === "thread/loaded/list",
          ),
        ).toHaveLength(1);
      } finally {
        vi.useRealTimers();
      }
    },
  );
});
