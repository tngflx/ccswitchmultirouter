import { createHash } from "node:crypto";
import {
  DEV_RECOVERY_POLICY,
  recentDevRestartTimesMs,
  devBuildCircuitBreakerDecision,
  isNativeStackOverflowStatus,
  normalizeNativeStatus,
} from "./dev-watchdog-policy.mjs";

export const isDevBuildFingerprint = (value) =>
  typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
export const isDevBuildAttemptId = (value) =>
  typeof value === "string" &&
  /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(value);

// Keep the launcher and build identity aligned with Cargo's development
// profile. A change here must invalidate a previously recorded build attempt.
export const DEV_CARGO_INCREMENTAL = "1";

function isNativeStatus(value) {
  const normalized = normalizeNativeStatus(value);
  return normalized !== null && normalized !== 0;
}

export function readDevBuildRecovery(session) {
  if (!session || !Object.hasOwn(session, "buildRecovery")) return null;
  const record = session.buildRecovery;
  const state = record?.state;
  if (
    record?.schemaVersion !== 1 ||
    !isDevBuildAttemptId(record.lastAttemptId) ||
    !state ||
    (state.pauseReason === "compile-failure"
      ? !(
          state.buildFingerprint === null ||
          isDevBuildFingerprint(state.buildFingerprint)
        ) || state.lastNativeStatus !== null
      : ![null, "repeated-native-crash", "native-stack-overflow"].includes(
          state.pauseReason,
        ) ||
        (state.pauseReason !== "native-stack-overflow" &&
          !isDevBuildFingerprint(state.buildFingerprint)) ||
        (state.pauseReason === "native-stack-overflow" &&
          state.buildFingerprint !== null &&
          !isDevBuildFingerprint(state.buildFingerprint)) ||
        !isNativeStatus(state.lastNativeStatus))
  ) {
    throw new Error("Development build recovery record is invalid");
  }
  return record;
}

export function devBuildRecoveryPauseReason(session) {
  const pending = session && Object.hasOwn(session, "pendingWorkerOutcome");
  if (pending && !isDevBuildAttemptId(session.pendingWorkerOutcome)) {
    throw new Error("Development worker recovery ownership is invalid");
  }
  const recovery = readDevBuildRecovery(session);
  if (recovery)
    return recovery.state.pauseReason ?? "native-crash-retry-reserved";
  return pending ? "worker-outcome-pending" : null;
}

function hashParts(parts) {
  return createHash("sha256").update(JSON.stringify(parts)).digest("hex");
}

const BUILD_OPTION_KEYS = [
  "CARGO_BUILD_TARGET",
  "CARGO_BUILD_RUSTFLAGS",
  "CARGO_ENCODED_RUSTFLAGS",
  "RUSTFLAGS",
  "RUSTC",
  "RUSTC_WRAPPER",
  "RUSTC_WORKSPACE_WRAPPER",
  "RUSTUP_TOOLCHAIN",
];

export function devBuildFingerprint(
  entries,
  { devUrl, environment = process.env } = {},
) {
  const normalized = entries.map(([name, digest]) => [
    name.replaceAll("\\", "/"),
    digest,
  ]);
  normalized.sort(([left], [right]) =>
    left > right ? 1 : left < right ? -1 : 0,
  );
  const overrides = Object.keys(environment)
    .filter(
      (key) =>
        BUILD_OPTION_KEYS.includes(key) ||
        /^CARGO_(?:PROFILE|TARGET)_/.test(key),
    )
    .sort()
    .map((key) => [key, environment[key]]);
  return hashParts([
    normalized,
    { devUrl, incremental: DEV_CARGO_INCREMENTAL === "1", overrides },
  ]);
}

export function devBuildArtifactId(identity, stat) {
  return hashParts([
    identity.executablePath,
    ...[stat.dev, stat.ino, stat.size, stat.mtimeNs, stat.ctimeNs].map(String),
  ]);
}

// Cargo's exit code is shared with runtime failures. Only recognize its own
// bounded compile-failure summary from the Tauri Cargo stderr before launch.
export function devCargoCompileFailure(stderrTail, exitCode, appStarted) {
  if (exitCode !== 101 || appStarted) return false;
  return stderrTail
    .replaceAll(/\x1b\[[0-?]*[ -/]*[@-~]/g, "")
    .split(/\r?\n/)
    .some((line) =>
      /^error: could not compile `[^`\r\n]+`(?: \([^\r\n]*\))? due to \d+ previous errors?(?:; \d+ warnings? emitted)?\s*$/.test(
        line,
      ),
    );
}

export function readDevBuildOutcome(message, attemptId, appIdentity) {
  if (!isDevBuildAttemptId(attemptId) || message?.attemptId !== attemptId)
    return null;
  const verifiedBuildFingerprint = isDevBuildFingerprint(
    message.buildFingerprint,
  )
    ? message.buildFingerprint
    : null;
  if (message.kind === "compile-failure") {
    if (appIdentity) return null;
    return {
      kind: message.kind,
      ownershipVerified: true,
      verifiedBuildFingerprint,
    };
  }
  const nativeStatus = normalizeNativeStatus(message.nativeStatus);
  if (
    message.kind !== "native-crash" ||
    !isNativeStatus(nativeStatus) ||
    !Number.isSafeInteger(message.uptimeMs) ||
    message.uptimeMs < 0
  )
    return null;
  if (!appIdentity) {
    if (
      !isNativeStackOverflowStatus(nativeStatus) ||
      message.appPid != null ||
      message.processStartedAtTicks != null
    )
      return null;
    return {
      kind: message.kind,
      ownershipVerified: true,
      verifiedBuildFingerprint,
      artifactId: null,
      nativeStatus,
      uptimeMs: message.uptimeMs,
    };
  }
  if (
    message.appPid !== appIdentity.pid ||
    message.processStartedAtTicks !== appIdentity.processStartedAtTicks
  )
    return null;
  const artifactId = isDevBuildFingerprint(message.artifactId)
    ? message.artifactId
    : null;
  return {
    kind: message.kind,
    ownershipVerified: true,
    verifiedBuildFingerprint: artifactId ? verifiedBuildFingerprint : null,
    artifactId,
    nativeStatus,
    uptimeMs: message.uptimeMs,
  };
}

export function exchangeDevBuildMessage(
  peer,
  message,
  { timeoutMs = 10_000 } = {},
) {
  if (!peer.connected) return Promise.resolve(false);
  return new Promise((resolve) => {
    const finish = (accepted) => {
      clearTimeout(timeout);
      peer.off("message", ack);
      peer.off("disconnect", disconnect);
      resolve(accepted);
    };
    const disconnect = () => finish(false);
    const ack = (reply) => {
      if (
        reply?.type === "dev-build-ack" &&
        reply.operation === message.type &&
        reply.attemptId === message.attemptId
      ) {
        finish(reply.accepted === true);
      }
    };
    const timeout = setTimeout(disconnect, timeoutMs);
    peer.on("message", ack);
    peer.once("disconnect", disconnect);
    try {
      peer.send(message, (error) => {
        if (error) disconnect();
      });
    } catch {
      disconnect();
    }
  });
}

export function applyDevBuildOutcome(
  session,
  {
    attemptId,
    outcome,
    watchdogEnabled,
    nowMs,
    expectedExit,
    cleanExit,
    maxRestarts = DEV_RECOVERY_POLICY.maxRestarts,
  },
) {
  const recovery = readDevBuildRecovery(session);
  if (
    !isDevBuildAttemptId(attemptId) ||
    session.pendingWorkerOutcome !== attemptId ||
    recovery?.lastAttemptId === attemptId
  ) {
    return {
      decision: { restart: false, reason: "stale-worker-outcome" },
      updated: null,
    };
  }
  const history = recentDevRestartTimesMs(
    session.restartTimesMs ?? session.supervisorRestartTimesMs,
    nowMs,
  );
  const decision = devBuildCircuitBreakerDecision({
    outcome: expectedExit
      ? { kind: "intentional", intentionalExitReason: "expected-exit" }
      : cleanExit
        ? { kind: "clean" }
        : (outcome ?? { kind: "unknown", ownershipVerified: true }),
    state: recovery?.state,
    watchdogEnabled,
    nowMs,
    restartTimesMs: history,
    maxRestarts,
  });
  if (
    decision.restart &&
    recovery?.state.pauseReason === null &&
    !outcome?.verifiedBuildFingerprint
  ) {
    // An unclassified retry exit cannot replenish a reservation for this build.
    decision.restart = false;
    decision.reason = "native-crash-retry-reserved";
  }
  const updated = {
    ...session,
    restartTimesMs: decision.restart ? [...history, nowMs] : history,
  };
  delete updated.pendingWorkerOutcome;
  delete updated.supervisorRestartTimesMs;
  const state =
    decision.reason === "compile-failure" &&
    outcome?.kind === "compile-failure" &&
    !outcome.verifiedBuildFingerprint
      ? {
          buildFingerprint: null,
          pauseReason: "compile-failure",
          lastNativeStatus: null,
        }
      : decision.state;
  const stateChanged = state !== recovery?.state && state !== null;
  if (stateChanged)
    updated.buildRecovery = {
      schemaVersion: 1,
      lastAttemptId: attemptId,
      state,
    };
  const paused = stateChanged && Boolean(state.pauseReason);
  return { decision, updated, paused };
}

export function commitDevBuildOutcome(
  current,
  options,
  persist,
  { cleanupPending = false } = {},
) {
  if (
    Object.hasOwn(current, "pendingWorkerOutcome") &&
    current.pendingWorkerOutcome !== options.attemptId
  ) {
    return { decision: { restart: false, reason: "stale-worker-outcome" } };
  }
  const pending = { ...current, pendingWorkerOutcome: options.attemptId };
  const result = applyDevBuildOutcome(pending, options);
  if (!result.updated) return result;
  if (cleanupPending) {
    result.updated.pendingWorkerOutcome = options.attemptId;
  } else {
    result.updated = finishDevBuildWorker(result.updated, result.decision);
  }
  if (!Object.hasOwn(current, "pendingWorkerOutcome")) persist(pending);
  persist(result.updated);
  return result;
}

export function finishDevBuildWorker(record, decision) {
  const updated = { ...record, roots: [] };
  delete updated.workerPid;
  delete updated.workerIdentity;
  delete updated.pendingWorkerOutcome;
  if (!decision.restart && !updated.buildRecovery) {
    // A supervisor that returned a terminal decision is not an absent owner
    // eligible for a replacement through the legacy fallback.
    updated.state = "stopping";
  }
  return updated;
}

export function devCrashReport(record, outcome, { nowMs, revision, dirty }) {
  const { state } = record;
  return {
    schemaVersion: 1,
    timestamp: new Date(nowMs).toISOString(),
    reason: state.pauseReason,
    revision: /^[a-f0-9]{40,64}$/.test(revision ?? "") ? revision : null,
    dirty: typeof dirty === "boolean" ? dirty : null,
    buildFingerprint: state.buildFingerprint,
    artifactId: isDevBuildFingerprint(outcome?.artifactId)
      ? outcome.artifactId
      : null,
    exitStatus:
      state.lastNativeStatus === null
        ? null
        : `0x${state.lastNativeStatus.toString(16).padStart(8, "0")}`,
    uptimeMs:
      Number.isSafeInteger(outcome?.uptimeMs) && outcome.uptimeMs >= 0
        ? outcome.uptimeMs
        : null,
    nativeCrashCount:
      state.pauseReason === "repeated-native-crash"
        ? 2
        : state.pauseReason === "native-stack-overflow"
          ? 1
          : 0,
    regressionCommand:
      state.lastNativeStatus === 0xc00000fd
        ? "cargo test --locked --manifest-path src-tauri/Cargo.toml --lib -- v1_responses_streams_on_the_proxy_worker_stack transformed_codex_handlers_dispatch_capacity_retry_before_client_idle_timeout"
        : "pnpm test:dev-recovery",
  };
}
