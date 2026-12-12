import assert from "node:assert/strict";
import test from "node:test";
import { parseGuardianJson } from "./ccswitchmulti-guardian-core.mjs";

import {
  createDevReconnectTracker,
  createDevWatchdogOutputReader,
  DEV_RECOVERY_POLICY,
  devBuildCircuitBreakerDecision,
  devRestartDecision,
} from "./dev-watchdog-policy.mjs";

const nowMs = 2_000_000;
const stackOverflow = 0xc00000fd;
const verifiedCrash = {
  kind: "native-crash",
  ownershipVerified: true,
  verifiedBuildFingerprint: "inputs-a",
  nativeStatus: 0xc0000005,
};

test("automatic development recovery has a single restart budget", () => {
  assert.equal(DEV_RECOVERY_POLICY.maxAutomaticDevRestarts, 1);
  assert.equal(
    DEV_RECOVERY_POLICY.maxAutomaticDevRestarts <=
      DEV_RECOVERY_POLICY.maxRestarts,
    true,
  );
});

function decideBuild(outcome, overrides = {}) {
  return devBuildCircuitBreakerDecision({
    outcome,
    watchdogEnabled: true,
    nowMs,
    restartTimesMs: [],
    ...overrides,
  });
}

test("a stack overflow pauses immediately for a verified build", () => {
  const first = decideBuild({
    ...verifiedCrash,
    nativeStatus: -1073741571,
  });
  assert.deepEqual(first, {
    restart: false,
    reason: "native-stack-overflow",
    state: {
      buildFingerprint: "inputs-a",
      pauseReason: "native-stack-overflow",
      lastNativeStatus: stackOverflow,
    },
    manualRetryAvailable: false,
  });
  assert.deepEqual(
    decideBuild(
      { ...verifiedCrash, nativeStatus: stackOverflow },
      {
        state: first.state,
      },
    ),
    {
      restart: false,
      reason: "native-stack-overflow",
      state: first.state,
      manualRetryAvailable: false,
    },
  );
});

test("a stack overflow without a build fingerprint also pauses immediately", () => {
  const decision = decideBuild({
    ...verifiedCrash,
    verifiedBuildFingerprint: null,
    nativeStatus: stackOverflow,
  });
  assert.deepEqual(decision, {
    restart: false,
    reason: "native-stack-overflow",
    state: {
      buildFingerprint: null,
      pauseReason: "native-stack-overflow",
      lastNativeStatus: stackOverflow,
    },
    manualRetryAvailable: false,
  });
});

test("a different native status does not grant another retry for the same inputs", () => {
  const { state } = decideBuild(verifiedCrash);
  const decision = decideBuild(
    { ...verifiedCrash, nativeStatus: 0xc0000006 },
    { state },
  );
  assert.equal(decision.restart, false);
  assert.equal(decision.reason, "repeated-native-crash");
  assert.equal(decision.state.lastNativeStatus, 0xc0000006);
});

test("an owned, confirmed compile failure pauses even with global budget available", () => {
  const outcome = { ...verifiedCrash, kind: "compile-failure" };
  const failure = decideBuild(outcome);
  assert.deepEqual(failure, {
    restart: false,
    reason: "compile-failure",
    state: {
      buildFingerprint: "inputs-a",
      pauseReason: "compile-failure",
      lastNativeStatus: null,
    },
    manualRetryAvailable: false,
  });
  assert.deepEqual(
    decideBuild(verifiedCrash, { state: failure.state }),
    failure,
  );

  const unknownBuild = decideBuild({
    ...outcome,
    verifiedBuildFingerprint: null,
  });
  assert.equal(unknownBuild.restart, false);
  assert.equal(unknownBuild.reason, "compile-failure");
  assert.equal(unknownBuild.state, null);
});

test("intentional and clean exits and a disabled watchdog cannot rearm a build", () => {
  const crash = decideBuild(verifiedCrash);
  const pause = decideBuild(verifiedCrash, { state: crash.state });
  for (const state of [crash.state, pause.state]) {
    for (const [outcome, watchdogEnabled, reason] of [
      [
        { kind: "intentional", intentionalExitReason: "expected-exit" },
        true,
        "expected-exit",
      ],
      [{ kind: "clean" }, true, "clean-exit"],
      [verifiedCrash, false, "disabled"],
    ]) {
      assert.deepEqual(decideBuild(outcome, { state, watchdogEnabled }), {
        restart: false,
        reason,
        state,
        manualRetryAvailable: false,
      });
    }
  }
  assert.equal(decideBuild({ kind: "clean" }).state, null);
});

test("changed inputs offer a manual launch without forgetting the failed build", () => {
  const crash = decideBuild(verifiedCrash);
  const { state } = decideBuild(verifiedCrash, { state: crash.state });
  const identicalSave = {
    kind: "inputs-observed",
    verifiedBuildFingerprint: "inputs-a",
  };
  const realEdit = { ...identicalSave, verifiedBuildFingerprint: "inputs-b" };
  assert.deepEqual(decideBuild(identicalSave, { state }), {
    restart: false,
    reason: "no-new-build-inputs",
    state,
    manualRetryAvailable: false,
  });
  assert.deepEqual(decideBuild(realEdit, { state }), {
    restart: false,
    reason: "new-build-inputs",
    state,
    manualRetryAvailable: true,
  });
  assert.equal(decideBuild(verifiedCrash, { state }).restart, false);

  const newBuild = decideBuild(
    { ...verifiedCrash, verifiedBuildFingerprint: "inputs-b" },
    { state },
  );
  assert.equal(newBuild.restart, true);
  assert.equal(newBuild.state.buildFingerprint, "inputs-b");
  assert.equal(newBuild.state.pauseReason, null);
});

test("the existing five-in-30-minute cap takes priority over build eligibility", () => {
  const atBoundary = [
    nowMs - 30 * 60_000,
    nowMs - 4,
    nowMs - 3,
    nowMs - 2,
    nowMs - 1,
  ];
  const rateLimited = decideBuild(verifiedCrash, {
    restartTimesMs: atBoundary,
  });
  assert.deepEqual(rateLimited, {
    restart: false,
    reason: "rate-limited",
    state: null,
    manualRetryAvailable: false,
  });
  assert.equal(
    decideBuild(verifiedCrash, {
      state: rateLimited.state,
      restartTimesMs: atBoundary,
      nowMs: nowMs + 1,
    }).restart,
    true,
  );

  const { state } = decideBuild({ ...verifiedCrash, kind: "compile-failure" });
  const edits = {
    kind: "inputs-observed",
    verifiedBuildFingerprint: "inputs-b",
  };
  assert.deepEqual(decideBuild(edits, { state, restartTimesMs: atBoundary }), {
    ...rateLimited,
    state,
  });
  assert.deepEqual(
    decideBuild(
      { ...verifiedCrash, verifiedBuildFingerprint: "inputs-b" },
      { state, restartTimesMs: atBoundary },
    ),
    { ...rateLimited, state },
  );
});

test("unknown but owned exits use the existing restart policy without recording a crash", () => {
  const { state } = decideBuild(verifiedCrash);
  for (const outcome of [
    { ...verifiedCrash, kind: "unknown", exitCode: 101 },
    { ...verifiedCrash, verifiedBuildFingerprint: "   " },
    { ...verifiedCrash, nativeStatus: null },
  ]) {
    for (const restartTimesMs of [[], Array(5).fill(nowMs)]) {
      const decision = decideBuild(outcome, { state, restartTimesMs });
      assert.deepEqual(decision, {
        ...devRestartDecision({ watchdogEnabled: true, nowMs, restartTimesMs }),
        state,
        manualRetryAvailable: false,
      });
    }
  }
});

test("unverified ownership and uncertain identity cannot bypass a pause", () => {
  const unowned = { ...verifiedCrash, ownershipVerified: false };
  assert.deepEqual(decideBuild(unowned), {
    restart: false,
    reason: "ownership-unverified",
    state: null,
    manualRetryAvailable: false,
  });
  const { state } = decideBuild({ ...verifiedCrash, kind: "compile-failure" });
  for (const outcome of [
    { ...verifiedCrash, kind: "unknown" },
    { ...verifiedCrash, verifiedBuildFingerprint: null },
  ]) {
    assert.deepEqual(decideBuild(outcome, { state }), {
      restart: false,
      reason: "compile-failure",
      state,
      manualRetryAvailable: false,
    });
  }
});

const key = "0123456789abcdef";

test("a sustained reconnect loop requests a rebuild without waiting four hours", () => {
  const tracker = createDevReconnectTracker();
  tracker.observe({ event: "reconnect_failed", key }, 0);
  tracker.observe({ event: "reconnect_failed", key }, 30_000);
  tracker.observe({ event: "reconnect_failed", key }, 60_000);
  assert.equal(tracker.recoveryReason(60_000), "reconnect-loop");
});

test("rapid repeated retries retain the duration anchor while memory stays bounded", () => {
  const tracker = createDevReconnectTracker();
  for (let second = 0; second <= 60; second += 1) {
    tracker.observe(
      { event: "retry_scheduled", key, attempt: (second % 5) + 1 },
      second * 1_000,
    );
  }
  assert.equal(tracker.recoveryReason(60_000), "reconnect-loop");
});

test("a single transient failure and stale failures do not request a restart", () => {
  const tracker = createDevReconnectTracker();
  tracker.observe({ event: "reconnect_failed", key }, 0);
  assert.equal(tracker.recoveryReason(60_000), null);
  tracker.observe({ event: "reconnect_failed", key }, 30_000);
  tracker.observe({ event: "reconnect_failed", key }, 60_000);
  assert.equal(tracker.recoveryReason(180_001), null);
});

test("a reconnect opening a socket does not erase repeated stream failures", () => {
  const tracker = createDevReconnectTracker();
  tracker.observe({ event: "reconnect_failed", key }, 0);
  tracker.observe({ event: "reconnected", key }, 20_000);
  tracker.observe({ event: "reconnect_failed", key }, 30_000);
  tracker.observe({ event: "reconnect_failed", key }, 60_000);
  assert.equal(tracker.recoveryReason(60_000), "reconnect-loop");
});

test("repeated reconnect attempts trigger recovery even when opening each socket succeeds", () => {
  const tracker = createDevReconnectTracker();
  tracker.observe({ event: "retry_scheduled", key, attempt: 1 }, 0);
  tracker.observe({ event: "reconnected", key, attempt: 1 }, 20_000);
  tracker.observe({ event: "retry_scheduled", key, attempt: 2 }, 30_000);
  tracker.observe({ event: "retry_scheduled", key, attempt: 3 }, 60_000);
  assert.equal(tracker.recoveryReason(60_000), "reconnect-loop");
});

test("scheduling and failure records for one attempt count only once", () => {
  const tracker = createDevReconnectTracker();
  tracker.observe({ event: "retry_scheduled", key, attempt: 1 }, 0);
  tracker.observe({ event: "reconnect_failed", key, attempt: 1 }, 30_000);
  tracker.observe({ event: "reconnect_failed", key, attempt: 1 }, 60_000);
  assert.equal(tracker.recoveryReason(60_000), null);
});

for (const event of ["stream_finished", "stream_cancelled"]) {
  test(`${event} clears a completed request's sustained retry loop`, () => {
    const tracker = createDevReconnectTracker();
    tracker.observe({ event: "retry_scheduled", key, attempt: 1 }, 0);
    tracker.observe({ event: "retry_scheduled", key, attempt: 2 }, 30_000);
    tracker.observe({ event: "retry_scheduled", key, attempt: 3 }, 60_000);
    assert.equal(tracker.recoveryReason(60_000), "reconnect-loop");

    tracker.observe({ event, key }, 60_001);
    assert.equal(tracker.recoveryReason(60_001), null);
    tracker.observe({ event: "retry_scheduled", key, attempt: 1 }, 60_002);
    assert.equal(tracker.recoveryReason(60_002), null);
  });

  test(`${event} clears only its matching request`, () => {
    const tracker = createDevReconnectTracker();
    const otherKey = "fedcba9876543210";
    for (const streamKey of [key, otherKey]) {
      tracker.observe(
        { event: "retry_scheduled", key: streamKey, attempt: 1 },
        0,
      );
      tracker.observe(
        { event: "retry_scheduled", key: streamKey, attempt: 2 },
        30_000,
      );
      tracker.observe(
        { event: "retry_scheduled", key: streamKey, attempt: 3 },
        60_000,
      );
    }
    tracker.observe({ event, key }, 60_001);
    assert.equal(tracker.recoveryReason(60_001), "reconnect-loop");
    tracker.observe({ event, key: otherKey }, 60_002);
    assert.equal(tracker.recoveryReason(60_002), null);
  });
}

test("different streams and capacity waits cannot create a reconnect loop", () => {
  const tracker = createDevReconnectTracker();
  tracker.observe({ event: "reconnect_failed", key }, 0);
  tracker.observe(
    { event: "reconnect_failed", key: "fedcba9876543210" },
    30_000,
  );
  tracker.observe(
    { event: "retry_scheduled", key, reasonClass: "upstream_capacity" },
    60_000,
  );
  assert.equal(tracker.recoveryReason(60_000), null);
});

test("the dev control reader reconstructs split packets and ignores normal logs", () => {
  const packets = [];
  const reader = createDevWatchdogOutputReader((packet) =>
    packets.push(packet),
  );
  reader.push('ordinary log\n[ccsm-dev-watchdog] {"event":"recon');
  reader.push(`nect_failed","key":"${key}"}\n`);
  reader.push("[ccsm-dev-watchdog] invalid JSON\n");
  assert.deepEqual(packets, [{ event: "reconnect_failed", key }]);
});

test("the dev control reader preserves exact FILETIME through an injected parser", () => {
  const packets = [];
  const reader = createDevWatchdogOutputReader(
    (packet) => packets.push(packet),
    { parsePacket: parseGuardianJson },
  );
  reader.push(
    '[ccsm-dev-watchdog] {"event":"ready","pid":123,"processStartedAtTicks":134058312000000',
  );
  reader.push("039}\n");
  assert.deepEqual(packets, [
    {
      event: "ready",
      pid: 123,
      processStartedAtTicks: "134058312000000039",
    },
  ]);
});
