import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import test from "node:test";
import {
  commitDevBuildOutcome,
  DEV_CARGO_INCREMENTAL,
  devBuildFingerprint,
  devBuildRecoveryPauseReason,
  devCargoCompileFailure,
  devCrashReport,
  exchangeDevBuildMessage,
  finishDevBuildWorker,
  readDevBuildOutcome,
} from "./dev-build-recovery.mjs";

const first = "00000000-0000-4000-8000-000000000001";
const second = "00000000-0000-4000-8000-000000000002";
const fingerprint = "a".repeat(64);
const artifactId = "b".repeat(64);
const app = { pid: 32, processStartedAtTicks: "134058312000000039" };
const stackOverflow = {
  kind: "native-crash",
  appPid: app.pid,
  processStartedAtTicks: app.processStartedAtTicks,
  buildFingerprint: fingerprint,
  artifactId,
  nativeStatus: 0xc00000fd,
  uptimeMs: 1000,
};
const retryableCrash = { ...stackOverflow, nativeStatus: 0xc0000005 };

test("development build identity uses incremental Cargo compilation", () => {
  assert.equal(DEV_CARGO_INCREMENTAL, "1");
  const hash = devBuildFingerprint([["src/main.rs", fingerprint]], {
    devUrl: "http://localhost:3000",
    environment: {},
  });
  assert.match(hash, /^[a-f0-9]{64}$/u);
});

test("the verified input fingerprint is stable across identical saves and includes effective options", () => {
  const someInputs = [
    ["src\\main.rs", fingerprint],
    ["Cargo.lock", artifactId],
  ];
  const options = {
    devUrl: "http://localhost:3000",
    environment: { RUSTFLAGS: "-C debuginfo=1", API_KEY: "redacted-fixture" },
  };
  const hash = devBuildFingerprint(someInputs, options);
  assert.equal(
    hash,
    devBuildFingerprint([...someInputs].reverse(), {
      ...options,
      environment: { ...options.environment, API_KEY: "different-fixture" },
    }),
  );
  assert.notEqual(
    hash,
    devBuildFingerprint(someInputs, { ...options, environment: {} }),
  );
  assert.notEqual(
    hash,
    devBuildFingerprint([["src/main.rs", artifactId], someInputs[1]], options),
  );
});

test("a Cargo exit code by itself, and runtime output that resembles a compile error, stay unknown", () => {
  const compilerSummary =
    "\x1b[31merror\x1b[0m: could not compile `fixture` (lib) due to 1 previous error\r\n";
  assert.equal(devCargoCompileFailure(compilerSummary, 101, false), true);
  assert.equal(
    devCargoCompileFailure(
      'error: could not compile `fixture` (bin "fixture") due to 2 previous errors; 1 warning emitted\r\n',
      101,
      false,
    ),
    true,
  );
  assert.equal(devCargoCompileFailure(compilerSummary, 101, true), false);
  assert.equal(devCargoCompileFailure(compilerSummary, 1, false), false);
  assert.equal(
    devCargoCompileFailure("cargo exited with status 101", 101, false),
    false,
  );
});

test("outcomes must match the active attempt and native process creation identity", () => {
  assert.equal(
    readDevBuildOutcome({ ...stackOverflow, attemptId: first }, second, app),
    null,
  );
  assert.equal(
    readDevBuildOutcome({ ...stackOverflow, attemptId: first }, first, {
      ...app,
      processStartedAtTicks: "134058312000000040",
    }),
    null,
  );
  assert.equal(
    readDevBuildOutcome(
      { ...stackOverflow, attemptId: first, artifactId: null },
      first,
      app,
    ).verifiedBuildFingerprint,
    null,
  );
  assert.equal(
    readDevBuildOutcome({ ...stackOverflow, attemptId: first }, first, app)
      .verifiedBuildFingerprint,
    fingerprint,
  );
});

test("a stack overflow without an app identity is still a terminal outcome", () => {
  const outcome = readDevBuildOutcome(
    {
      ...stackOverflow,
      attemptId: first,
      appPid: null,
      processStartedAtTicks: null,
      buildFingerprint: null,
      artifactId: null,
    },
    first,
    null,
  );
  assert.deepEqual(outcome, {
    kind: "native-crash",
    ownershipVerified: true,
    verifiedBuildFingerprint: null,
    artifactId: null,
    nativeStatus: stackOverflow.nativeStatus,
    uptimeMs: stackOverflow.uptimeMs,
  });

  let ledger = {
    state: "running",
    restartTimesMs: [],
    pendingWorkerOutcome: first,
  };
  const result = commitDevBuildOutcome(
    ledger,
    {
      attemptId: first,
      nowMs: 10,
      watchdogEnabled: true,
      outcome,
    },
    (record) => {
      ledger = JSON.parse(JSON.stringify(record));
    },
  );
  assert.equal(result.decision.restart, false);
  assert.equal(result.decision.reason, "native-stack-overflow");
  assert.equal(result.paused, true);
  assert.equal(devBuildRecoveryPauseReason(ledger), "native-stack-overflow");
  assert.deepEqual(ledger.buildRecovery.state, {
    buildFingerprint: null,
    pauseReason: "native-stack-overflow",
    lastNativeStatus: stackOverflow.nativeStatus,
  });
});

test("one reserved retry survives supervisor replacement and a repeated crash pauses durably", () => {
  let ledger = {
    state: "running",
    restartTimesMs: [],
    pendingWorkerOutcome: first,
  };
  const persist = (record) => {
    ledger = JSON.parse(JSON.stringify(record));
  };
  const exit = (attemptId, nowMs) =>
    commitDevBuildOutcome(
      ledger,
      {
        attemptId,
        nowMs,
        watchdogEnabled: true,
        outcome: readDevBuildOutcome(
          { ...retryableCrash, attemptId },
          attemptId,
          app,
        ),
      },
      persist,
    );
  assert.equal(exit(first, 10).decision.reason, "native-crash-retry");
  assert.deepEqual(ledger.restartTimesMs, [10]);
  assert.equal(
    devBuildRecoveryPauseReason(ledger),
    "native-crash-retry-reserved",
  );
  assert.equal(exit(first, 11).decision.reason, "stale-worker-outcome");
  assert.deepEqual(ledger.restartTimesMs, [10]);
  ledger.pendingWorkerOutcome = second;
  const result = exit(second, 12);
  assert.equal(result.paused, true);
  assert.equal(devBuildRecoveryPauseReason(ledger), "repeated-native-crash");
  assert.deepEqual(ledger.restartTimesMs, [10]);
  assert.equal(exit(second, 13).decision.reason, "stale-worker-outcome");
});

test("a failed terminal write leaves the pending attempt blocking other recovery owners", () => {
  let ledger = { state: "running", restartTimesMs: [] };
  assert.throws(
    () =>
      commitDevBuildOutcome(
        ledger,
        {
          attemptId: first,
          nowMs: 10,
          watchdogEnabled: true,
          outcome: {
            kind: "compile-failure",
            ownershipVerified: true,
            verifiedBuildFingerprint: null,
          },
        },
        (record) => {
          if (!record.pendingWorkerOutcome)
            throw new Error("fixture write failure");
          ledger = JSON.parse(JSON.stringify(record));
        },
      ),
    /fixture write failure/,
  );
  assert.equal(devBuildRecoveryPauseReason(ledger), "worker-outcome-pending");
  assert.deepEqual(ledger.restartTimesMs, []);
  const result = commitDevBuildOutcome(
    ledger,
    {
      attemptId: first,
      nowMs: 11,
      watchdogEnabled: true,
      outcome: {
        kind: "compile-failure",
        ownershipVerified: true,
        verifiedBuildFingerprint: null,
      },
    },
    (record) => {
      ledger = record;
    },
  );
  assert.equal(result.paused, true);
  assert.equal(devBuildRecoveryPauseReason(ledger), "compile-failure");
  assert.equal(ledger.buildRecovery.state.buildFingerprint, null);
});

test("a typed outcome is durable before acknowledgement and cleanup cannot charge it again", () => {
  let ledger = {
    state: "running",
    workerPid: 101,
    workerIdentity: { ProcessId: 101 },
    roots: [{ role: "tauri", pid: app.pid }],
    restartTimesMs: [],
  };
  const persist = (record) => {
    ledger = JSON.parse(JSON.stringify(record));
  };
  const outcome = readDevBuildOutcome(
    { ...retryableCrash, attemptId: first },
    first,
    app,
  );
  const { decision } = commitDevBuildOutcome(
    ledger,
    { attemptId: first, nowMs: 10, watchdogEnabled: true, outcome },
    persist,
    { cleanupPending: true },
  );
  assert.equal(decision.reason, "native-crash-retry");
  assert.equal(ledger.pendingWorkerOutcome, first);
  assert.equal(ledger.workerPid, 101);
  assert.equal(
    devBuildRecoveryPauseReason(ledger),
    "native-crash-retry-reserved",
  );
  const cleaned = finishDevBuildWorker(ledger, decision);
  assert.deepEqual(cleaned.restartTimesMs, [10]);
  assert.equal(Object.hasOwn(cleaned, "pendingWorkerOutcome"), false);
  assert.equal(Object.hasOwn(cleaned, "workerPid"), false);
  assert.equal(Object.hasOwn(cleaned, "workerIdentity"), false);
  assert.deepEqual(cleaned.roots, []);
});

test("legacy unknown exits retain the global cap and clean exits settle without a crash charge", () => {
  let ledger = { state: "running", restartTimesMs: [1, 2, 3, 4, 5] };
  const persist = (record) => {
    ledger = record;
  };
  const options = { attemptId: first, nowMs: 10, watchdogEnabled: true };
  assert.equal(devBuildRecoveryPauseReason(ledger), null);
  assert.equal(
    commitDevBuildOutcome(ledger, options, persist).decision.reason,
    "rate-limited",
  );
  assert.deepEqual(ledger.restartTimesMs, [1, 2, 3, 4, 5]);
  assert.equal(
    commitDevBuildOutcome(ledger, { ...options, cleanExit: true }, persist)
      .decision.reason,
    "clean-exit",
  );
  assert.equal(Object.hasOwn(ledger, "buildRecovery"), false);
});

test("the incident report only contains bounded, classified evidence", () => {
  const report = devCrashReport(
    {
      state: {
        buildFingerprint: fingerprint,
        pauseReason: "repeated-native-crash",
        lastNativeStatus: stackOverflow.nativeStatus,
      },
    },
    {
      ...stackOverflow,
      rawStderr: "redacted-fixture",
    },
    { nowMs: 10, revision: "redacted-fixture", dirty: true },
  );
  assert.equal(report.revision, null);
  assert.equal(report.exitStatus, "0xc00000fd");
  assert.equal(report.artifactId, artifactId);
  assert.equal(report.uptimeMs, 1000);
  assert.equal(report.nativeCrashCount, 2);
  assert.match(
    report.regressionCommand,
    /v1_responses_streams_on_the_proxy_worker_stack/,
  );
  assert.doesNotMatch(JSON.stringify(report), /redacted-fixture/);
  assert.equal(
    devCrashReport(
      {
        state: {
          buildFingerprint: null,
          pauseReason: "native-stack-overflow",
          lastNativeStatus: stackOverflow.nativeStatus,
        },
      },
      stackOverflow,
      { nowMs: 10, revision: null, dirty: null },
    ).nativeCrashCount,
    1,
  );
});

test("a worker only accepts an acknowledgement for its exact operation and generation", async () => {
  const peer = Object.assign(new EventEmitter(), {
    connected: true,
    send: () => {},
  });
  const pending = exchangeDevBuildMessage(peer, {
    type: "dev-build-start",
    attemptId: second,
  });
  peer.emit("message", {
    type: "dev-build-ack",
    operation: "dev-build-start",
    attemptId: first,
    accepted: false,
  });
  peer.emit("message", {
    type: "dev-build-ack",
    operation: "dev-build-outcome",
    attemptId: second,
    accepted: false,
  });
  peer.emit("message", {
    type: "dev-build-ack",
    operation: "dev-build-start",
    attemptId: second,
    accepted: true,
  });
  assert.equal(await pending, true);
  const disconnected = exchangeDevBuildMessage(peer, {
    type: "dev-build-start",
    attemptId: first,
  });
  peer.emit("disconnect");
  assert.equal(await disconnected, false);
  assert.equal(peer.listenerCount("message"), 0);
});
