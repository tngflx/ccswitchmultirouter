import { spawn, spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  existsSync,
  closeSync,
  mkdirSync,
  openSync,
  readFileSync,
  readdirSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  watch,
  writeFileSync,
} from "node:fs";
import {
  acquireDevSessionLaunchLock,
  DEV_RECOVERY_FLAG,
  parseDevSupervisorLaunchArgs,
  prepareDevSessionLaunch,
} from "./dev-session-launch.mjs";
import {
  commitPlannedDevExit,
  stopPlannedWindowsApp,
} from "./dev-app-exit.mjs";
import { parseGuardianJson, utcTicks } from "./ccswitchmulti-guardian-core.mjs";
import {
  commitDevBuildOutcome,
  DEV_CARGO_INCREMENTAL,
  devBuildArtifactId,
  devBuildFingerprint,
  devBuildRecoveryPauseReason,
  devCargoCompileFailure,
  devCrashReport,
  exchangeDevBuildMessage,
  finishDevBuildWorker,
  isDevBuildAttemptId,
  isDevBuildFingerprint,
  readDevBuildOutcome,
  readDevBuildRecovery,
} from "./dev-build-recovery.mjs";
import { observeDevNativeExit } from "./dev-native-exit.mjs";
import {
  appendBoundedDevLog,
  appendDevRecoveryOutput,
  devRecoveryLogPath,
  devRecoveryOutputInstalled,
  DEV_WATCHDOG_LOG_MAX_BYTES,
  spawnDevRecoveryProcess,
} from "./dev-recovery-output.mjs";
import {
  launchIndependentWindowsProcess,
  stopIndependentWindowsProcess,
} from "./dev-independent-watchdog.mjs";
import net from "node:net";
import path from "node:path";
import process from "node:process";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import {
  createDevWatchdogOutputReader,
  DEV_RECOVERY_POLICY,
  devRestartDecision,
  isNativeStackOverflowStatus,
  normalizeNativeStatus,
  readDevWatchdogOverride,
  readWatchdogEnabledSetting,
  recentDevRestartTimesMs,
} from "./dev-watchdog-policy.mjs";
import {
  windowsJsonQueryCommand,
  parseWindowsJsonQueryOutput,
  runWindowsJsonQuery,
} from "./windows-json-query.mjs";
export {
  windowsJsonQueryCommand,
  parseWindowsJsonQueryOutput,
  runWindowsJsonQuery,
} from "./windows-json-query.mjs";

// A four-hour quiet period keeps the running Tauri binary stable during normal
// development while still rebuilding automatically after sustained backend
// editing. Startup always runs the Tauri/Cargo build; --delay controls only
// rebuilds triggered by later edits. Use --delay 0 for immediate edit rebuilds.
const DEFAULT_DELAY_MS = 14_400_000;
const DEFAULT_FRONTEND_PORT = 3000;
const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, "..");
const TAURI_DIR = path.join(REPO_ROOT, "src-tauri");
const WATCH_EVENT_BATCH_MS = 100;
const CHILD_EXIT_TIMEOUT_MS = 10_000;
const DEV_CHILD_STDIO_DRAIN_TIMEOUT_MS = 250;
const WINDOWS_PROCESS_EXIT_TIMEOUT_MS = 2_000;
const WINDOWS_LISTENER_RELEASE_TIMEOUT_MS = 60_000;
const DEV_AUTO_RESTART_DELAY_MS = 1_000;
const DEV_SUPERVISOR_PUBLICATION_TIMEOUT_MS = 30_000;
const DEV_WATCHDOG_LIVENESS_FALLBACK_TIMEOUT_MS = 1_500;
const DEV_WATCHDOG_POLL_MS = 5_000;
const DEV_WATCHDOG_DIAGNOSTIC_INTERVAL_MS = 60_000;
const DEV_WATCHDOG_LIVENESS_FALLBACK_MAX_BUFFER = 64 * 1024;
const DEV_SUPERVISOR_ENV = "CC_SWITCH_DEV_SUPERVISOR";
const DEV_WORKER_FLAG = "--ccsm-dev-worker";
const DEV_WATCHDOG_FLAG = "--ccsm-dev-watchdog";
const DEV_SESSION_ENV_KEYS = DEV_RECOVERY_POLICY.sessionEnvironmentKeys;
const BACKEND_WATCH_DIRECTORIES = [
  "src",
  "capabilities",
  "icons",
  "resources",
  "vendor/tao",
];
const BACKEND_ROOT_FILES = new Set([
  "Cargo.lock",
  "Cargo.toml",
  "build.rs",
  "tauri.conf.json",
  "tauri.windows.conf.json",
  "common-controls.manifest",
  "Info.plist",
]);
const BACKEND_REPO_ROOT_FILES = new Set([
  "rust-toolchain.toml",
  path.join("contracts", "openai-responses.v1.json"),
]);
// These are part of build identity without expanding the automatic edit watcher.
const CARGO_CONFIG_FILES = [
  path.join(".cargo", "config"),
  path.join(".cargo", "config.toml"),
];

export function normalizeCliArgs(args) {
  return args[0] === "--" ? args.slice(1) : args;
}

export function parseDelayMs(args, environment = process.env) {
  let unsupportedArgument;
  for (let index = 0; index < args.length; index += 1) {
    const argument = args[index];
    if (argument === "--delay" || argument === "-d") {
      index += 1;
      continue;
    }
    if (argument === "--no-rebuild") {
      continue;
    }
    if (argument !== "--help" && argument !== "-h") {
      unsupportedArgument = argument;
      break;
    }
  }
  const delayArgumentIndexes = args.flatMap((argument, index) =>
    argument === "--delay" || argument === "-d" ? [index] : [],
  );
  if (delayArgumentIndexes.length > 1) {
    throw new Error("Rebuild delay may only be specified once.");
  }
  const delayArgumentIndex = delayArgumentIndexes[0] ?? -1;
  const rawDelay =
    delayArgumentIndex >= 0
      ? args[delayArgumentIndex + 1]
      : environment.TAURI_DEV_REBUILD_DELAY_MS;

  if (unsupportedArgument !== undefined) {
    throw new Error(`Unknown argument "${unsupportedArgument}".`);
  }

  if (
    delayArgumentIndex >= 0 &&
    (rawDelay === undefined ||
      ["--delay", "-d", "--help", "-h"].includes(rawDelay))
  ) {
    throw new Error("Missing milliseconds after --delay.");
  }

  if (rawDelay === undefined) {
    return DEFAULT_DELAY_MS;
  }

  if (String(rawDelay).trim() === "") {
    throw new Error("Invalid rebuild delay: the value cannot be empty.");
  }
  const delayMs = Number(rawDelay);
  if (
    !Number.isSafeInteger(delayMs) ||
    delayMs < 0 ||
    delayMs > 2_147_483_647
  ) {
    throw new Error(
      `Invalid rebuild delay "${rawDelay}". Use a whole number from 0 to 2147483647 milliseconds.`,
    );
  }

  return delayMs;
}

export function parseNoRebuild(args, environment = process.env) {
  const flagCount = args.filter(
    (argument) => argument === "--no-rebuild",
  ).length;
  if (flagCount > 1) {
    throw new Error("The --no-rebuild flag may only be specified once.");
  }
  if (flagCount > 0) {
    return true;
  }

  const rawValue = environment.TAURI_DEV_NO_REBUILD;
  if (rawValue === undefined) {
    return false;
  }
  const normalized = String(rawValue).trim().toLowerCase();
  if (["1", "true", "yes", "on"].includes(normalized)) {
    return true;
  }
  if (["0", "false", "no", "off"].includes(normalized)) {
    return false;
  }
  throw new Error(
    `Invalid TAURI_DEV_NO_REBUILD value "${rawValue}". Use 1/true or 0/false.`,
  );
}

export function parsePort(environment = process.env) {
  const rawPort = environment.TAURI_DEV_PORT ?? DEFAULT_FRONTEND_PORT;
  const port = Number(rawPort);
  if (!Number.isInteger(port) || port < 1 || port > 65_535) {
    throw new Error(`Invalid development port "${rawPort}".`);
  }
  return port;
}

/**
 * Development uses the same persisted watchdog toggle as the packaged app.
 * A missing settings file is treated as enabled for backwards compatibility;
 * malformed JSON disables recovery so a broken preference cannot cause a
 * restart loop.
 */
export function resolveDevSettingsPath(environment = process.env) {
  const home =
    environment.CC_SWITCH_TEST_HOME ||
    (process.platform === "win32"
      ? environment.USERPROFILE
      : environment.HOME || environment.USERPROFILE);
  return home ? path.join(home, ".cc-switch", "settings.json") : null;
}

export function resolveDevRunMarkerPath(environment = process.env) {
  const settingsPath = resolveDevSettingsPath(environment);
  return settingsPath
    ? path.join(path.dirname(settingsPath), "logs", "app-run-marker.json")
    : null;
}

export function readDevRunMarkerPresent(
  environment = process.env,
  read = readFileSync,
  expected,
) {
  if (!expected) {
    return false;
  }
  const markerPath =
    expected.markerPath ?? resolveDevRunMarkerPath(environment);
  if (!markerPath) {
    return false;
  }
  try {
    const marker = parseGuardianJson(read(markerPath, "utf8"));
    return (
      validDevFiletime(expected.processStartedAtTicks) &&
      marker.pid === expected.pid &&
      marker.processStartedAtTicks === expected.processStartedAtTicks &&
      path.resolve(marker.executablePath).toLowerCase() ===
        path.resolve(expected.executablePath).toLowerCase()
    );
  } catch {
    return false;
  }
}

export function readDevWatchdogEnabled(
  environment = process.env,
  read = readFileSync,
) {
  const override = readDevWatchdogOverride(environment);
  if (override !== undefined) return override;

  const settingsPath = resolveDevSettingsPath(environment);
  if (!settingsPath) {
    return true;
  }
  let content;
  try {
    content = read(settingsPath, "utf8");
  } catch (error) {
    if (error.code === "ENOENT") {
      return true;
    }
    return false;
  }
  let settings;
  try {
    settings = JSON.parse(content);
  } catch {
    return false;
  }
  return readWatchdogEnabledSetting(settings);
}

export function devAutoRestartDecision({
  appStarted,
  appRunning = false,
  exitCode,
  signal,
  uncleanExit = false,
  runMarkerPresent = false,
  watchdogEnabled,
  nowMs = Date.now(),
  restartTimesMs = [],
}) {
  // The exact app marker distinguishes a crash from an intentional live quit.
  // Before startup, code zero still means the dev session failed to launch.
  return devRestartDecision({
    intentionalExitReason: ["SIGINT", "SIGTERM"].includes(signal)
      ? "signal"
      : undefined,
    cleanExit:
      (appRunning ||
        (exitCode === 0 && signal === null && appStarted !== false)) &&
      !uncleanExit &&
      !runMarkerPresent,
    watchdogEnabled,
    nowMs,
    restartTimesMs,
  });
}

export function readDevRunMarker(
  environment = process.env,
  read = readFileSync,
) {
  const settingsPath = resolveDevSettingsPath(environment);
  if (!settingsPath) return null;
  try {
    return JSON.parse(
      read(
        path.join(path.dirname(settingsPath), "logs", "app-run-marker.json"),
        "utf8",
      ),
    );
  } catch {
    return null;
  }
}

export function isDevCrashMarker(
  marker,
  sessionStartedAt,
  repoRoot = REPO_ROOT,
) {
  const executable = marker?.executablePath ?? marker?.executable_path;
  const startedAt = Date.parse(marker?.startedAt ?? marker?.started_at ?? "");
  return (
    Number.isInteger(marker?.pid) &&
    marker.pid > 0 &&
    typeof executable === "string" &&
    isPathInside(path.join(repoRoot, "src-tauri", "target"), executable) &&
    path.basename(executable).toLowerCase() ===
      (process.platform === "win32" ? "cc-switch.exe" : "cc-switch") &&
    Number.isFinite(startedAt) &&
    startedAt >= sessionStartedAt
  );
}

/**
 * The process started by `pnpm dev` is the long-lived supervisor. The actual
 * Vite/Tauri session runs in a child so a crash can restart the complete dev
 * lifecycle (including the initial Cargo build), instead of only relaunching
 * the already-built cc-switch executable.
 */
export function devWorkerRestartDecision({
  exitCode,
  signal,
  expectedExit = false,
  watchdogEnabled,
  nowMs = Date.now(),
  restartTimesMs = [],
  maxRestarts = DEV_RECOVERY_POLICY.maxRestarts,
}) {
  return devRestartDecision({
    intentionalExitReason: expectedExit ? "expected-exit" : undefined,
    cleanExit: exitCode === 0 && signal === null,
    watchdogEnabled,
    nowMs,
    restartTimesMs,
    maxRestarts,
  });
}

export function shouldEscalateDevWorkerRecovery(reason) {
  return reason === "backend-process-crashed";
}

export function readDevRestartTimesMs(session, nowMs = Date.now()) {
  const history = Array.isArray(session?.restartTimesMs)
    ? session.restartTimesMs
    : session?.supervisorRestartTimesMs;
  return recentDevRestartTimesMs(history, nowMs);
}

export function createDevWorkerRecovery({
  isCurrent,
  readEnabled = readDevWatchdogEnabled,
  readMarkerPresent,
  isRecoveryNeeded = () => true,
  recover,
  schedule = setTimeout,
  cancelScheduled = clearTimeout,
}) {
  let timer;
  let queued = false;
  let generation = 0;
  return {
    request(reason) {
      if (queued || !isCurrent() || !readEnabled() || !readMarkerPresent()) {
        return false;
      }
      queued = true;
      const requestedGeneration = ++generation;
      timer = schedule(() => {
        if (requestedGeneration !== generation) return;
        timer = undefined;
        if (!isCurrent()) return;
        if (!readEnabled() || !readMarkerPresent()) {
          queued = false;
          return;
        }
        let recoveryNeeded = false;
        try {
          recoveryNeeded = isRecoveryNeeded(reason) === true;
        } catch {
          // An unavailable identity probe is not proof of a current crash.
        }
        // Identity probes can block while the app clears its quit marker.
        if (
          !recoveryNeeded ||
          !isCurrent() ||
          !readEnabled() ||
          !readMarkerPresent()
        ) {
          queued = false;
          return;
        }
        // Only the outer supervisor owns restarts and their shared budget.
        recover(reason);
      }, DEV_AUTO_RESTART_DELAY_MS);
      return true;
    },
    cancel() {
      generation += 1;
      if (timer !== undefined) cancelScheduled(timer);
      timer = undefined;
      queued = false;
    },
  };
}

export function assertNormalCargoTargetDirectory(
  actualTargetDirectory,
  environment = process.env,
  tauriDirectory = TAURI_DIR,
) {
  if (environment.CARGO_TARGET_DIR !== undefined) {
    throw new Error(
      "CARGO_TARGET_DIR is not supported for development. Use the repository's normal src-tauri/target directory.",
    );
  }
  const expected = path.resolve(tauriDirectory, "target");
  const actual = path.resolve(String(actualTargetDirectory ?? ""));
  const normalize = (value) =>
    process.platform === "win32" ? value.toLowerCase() : value;
  if (normalize(actual) !== normalize(expected)) {
    throw new Error(
      `Cargo target directory must be ${expected}, but Cargo resolved ${actual}. Remove custom target-dir configuration before starting development.`,
    );
  }
}

export function createQuietPeriodScheduler(delayMs, callback) {
  let timer;
  let generation = 0;

  return {
    schedule() {
      generation += 1;
      const scheduledGeneration = generation;
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (scheduledGeneration !== generation) {
          return;
        }
        timer = undefined;
        callback();
      }, delayMs);
    },
    cancel() {
      generation += 1;
      clearTimeout(timer);
      timer = undefined;
    },
  };
}

export function createChangeEventBatcher(batchMs, callback) {
  const changedPaths = new Set();
  const deliverChanges = () => {
    if (changedPaths.size === 0) return false;
    const paths = [...changedPaths];
    changedPaths.clear();
    return callback(paths);
  };
  const scheduler = createQuietPeriodScheduler(batchMs, deliverChanges);

  return {
    add(changedPath) {
      changedPaths.add(changedPath);
      scheduler.schedule();
    },
    flush() {
      scheduler.cancel();
      return deliverChanges();
    },
    cancel() {
      changedPaths.clear();
      scheduler.cancel();
    },
  };
}

export function createExpectedExitRegistry() {
  const expectedChildren = new WeakSet();

  return {
    mark(child) {
      expectedChildren.add(child);
    },
    unmark(child) {
      expectedChildren.delete(child);
    },
    consume(child) {
      if (!expectedChildren.has(child)) {
        return false;
      }
      expectedChildren.delete(child);
      return true;
    },
  };
}

export function createBackendRebuildGate(
  delayMs,
  callback,
  flushPendingChanges = () => false,
) {
  let phase = "building";
  let changedDuringBuild = false;
  let quietPeriodElapsedDuringBuild = false;
  const rebuildIfQuiet = () => {
    // An edit still in the watcher batch can reschedule or cancel this rebuild.
    if (!flushPendingChanges()) callback();
  };
  const scheduler = createQuietPeriodScheduler(delayMs, () => {
    if (phase === "building") {
      quietPeriodElapsedDuringBuild = true;
      return;
    }
    rebuildIfQuiet();
  });

  const settleBuild = (nextPhase) => {
    if (phase === "cancelled") {
      return false;
    }
    phase = nextPhase;
    if (!changedDuringBuild) {
      return false;
    }
    changedDuringBuild = false;
    if (quietPeriodElapsedDuringBuild) {
      quietPeriodElapsedDuringBuild = false;
      rebuildIfQuiet();
    }
    return true;
  };

  return {
    markReady() {
      return settleBuild("ready");
    },
    markBuilding() {
      if (phase === "cancelled") {
        return false;
      }
      phase = "building";
      changedDuringBuild = false;
      quietPeriodElapsedDuringBuild = false;
      scheduler.cancel();
      return true;
    },
    markFailed() {
      return settleBuild("failed");
    },
    scheduleChange() {
      if (phase === "cancelled") {
        return "ignored";
      }
      if (phase === "building") {
        changedDuringBuild = true;
        quietPeriodElapsedDuringBuild = false;
        scheduler.schedule();
        return "deferred";
      }
      scheduler.schedule();
      return "scheduled";
    },
    clearChange() {
      if (phase === "cancelled") {
        return false;
      }
      changedDuringBuild = false;
      quietPeriodElapsedDuringBuild = false;
      scheduler.cancel();
      return true;
    },
    cancel() {
      phase = "cancelled";
      changedDuringBuild = false;
      quietPeriodElapsedDuringBuild = false;
      scheduler.cancel();
    },
  };
}

function backendPathKey(relativePath) {
  const normalized = path.normalize(relativePath);
  return process.platform === "win32" ? normalized.toLowerCase() : normalized;
}

function fingerprintBackendFile(filePath) {
  try {
    const metadata = statSync(filePath);
    if (!metadata.isFile()) {
      return null;
    }
    return createHash("sha256").update(readFileSync(filePath)).digest("hex");
  } catch (error) {
    if (error.code === "ENOENT") {
      return null;
    }
    throw error;
  }
}

export function snapshotBackendFileFingerprints({
  includeBuildOptions = false,
} = {}) {
  const entries = [];
  const addFile = (relativePath, baseDirectory = TAURI_DIR) => {
    const absolutePath = path.join(baseDirectory, relativePath);
    const trackedPath = path.relative(TAURI_DIR, absolutePath);
    const fingerprint = fingerprintBackendFile(absolutePath);
    if (fingerprint !== null) {
      entries.push([trackedPath, fingerprint]);
    }
  };
  const addDirectory = (relativeDirectory) => {
    const pending = [relativeDirectory];
    while (pending.length > 0) {
      const currentDirectory = pending.pop();
      const absoluteDirectory = path.join(TAURI_DIR, currentDirectory);
      for (const entry of readdirSync(absoluteDirectory, {
        withFileTypes: true,
      })) {
        const relativePath = path.join(currentDirectory, entry.name);
        if (entry.isDirectory()) {
          pending.push(relativePath);
        } else if (entry.isFile()) {
          addFile(relativePath);
        }
      }
    }
  };

  for (const relativeDirectory of BACKEND_WATCH_DIRECTORIES) {
    const absoluteDirectory = path.join(TAURI_DIR, relativeDirectory);
    if (
      existsSync(absoluteDirectory) &&
      statSync(absoluteDirectory).isDirectory()
    ) {
      addDirectory(relativeDirectory);
    }
  }
  for (const relativePath of BACKEND_ROOT_FILES) {
    addFile(relativePath);
  }
  for (const relativePath of BACKEND_REPO_ROOT_FILES) {
    addFile(relativePath, REPO_ROOT);
  }
  if (includeBuildOptions) {
    for (const config of CARGO_CONFIG_FILES) {
      addFile(config);
      addFile(config, REPO_ROOT);
    }
    addFile("package.json", REPO_ROOT);
    addFile("pnpm-lock.yaml", REPO_ROOT);
  }
  return entries;
}

export function resolveTauriRootBackendInput(filename) {
  if (!filename) {
    return null;
  }
  const relativePath = filename.toString();
  return BACKEND_ROOT_FILES.has(relativePath) ? relativePath : null;
}

export function resolveRepoRootBackendInput(filename) {
  if (!filename) {
    return null;
  }
  const relativePath = filename.toString();
  return BACKEND_REPO_ROOT_FILES.has(relativePath)
    ? path.join("..", relativePath)
    : null;
}

export function createBackendContentTracker(
  initialEntries = [],
  readFingerprint = fingerprintBackendFile,
) {
  let baseline = new Map();
  const current = new Map();
  const dirty = new Map();

  const replaceCurrent = (entries) => {
    current.clear();
    for (const [relativePath, fingerprint] of entries) {
      current.set(backendPathKey(relativePath), fingerprint);
    }
  };

  replaceCurrent(initialEntries);
  baseline = new Map(current);

  return {
    beginBuild(entries) {
      replaceCurrent(entries);
      baseline = new Map(current);
      dirty.clear();
    },
    record(relativePath, absolutePath) {
      const key = backendPathKey(relativePath);
      const nextFingerprint = readFingerprint(absolutePath);
      const hadCurrent = current.has(key);
      const previousFingerprint = current.get(key);
      const hasCurrent = nextFingerprint !== null;
      if (
        hadCurrent === hasCurrent &&
        (!hasCurrent || previousFingerprint === nextFingerprint)
      ) {
        return false;
      }

      if (hasCurrent) {
        current.set(key, nextFingerprint);
      } else {
        current.delete(key);
      }

      const hadBaseline = baseline.has(key);
      const baselineFingerprint = baseline.get(key);
      if (
        hadBaseline === hasCurrent &&
        (!hasCurrent || baselineFingerprint === nextFingerprint)
      ) {
        dirty.delete(key);
      } else {
        dirty.set(key, relativePath);
      }
      return true;
    },
    dirtyPaths() {
      return [...dirty.values()];
    },
  };
}

export function isTauriAppStartedOutput(output) {
  const withoutAnsi = output.replaceAll(/\x1b\[[0-?]*[ -/]*[@-~]/g, "");
  return /Running\s+[`']?[^`'\r\n]*[\\/]cc-switch(?:\.exe)?(?:[`']|\s|$)/i.test(
    withoutAnsi,
  );
}

function startProcess(command, args, options = {}) {
  return spawn(command, args, {
    cwd: REPO_ROOT,
    env: process.env,
    stdio: "inherit",
    detached: process.platform !== "win32",
    ...options,
  });
}

export function isPathInside(parentPath, candidatePath) {
  const relative = path.relative(
    path.resolve(parentPath),
    path.resolve(candidatePath),
  );
  return (
    relative === "" ||
    (!relative.startsWith(`..${path.sep}`) &&
      relative !== ".." &&
      !path.isAbsolute(relative))
  );
}

export function windowsDevDescendants(
  processes,
  rootPid,
  repoRoot = REPO_ROOT,
) {
  const tauriRoot = path.join(path.resolve(repoRoot), "src-tauri");
  const targetRoot = path.join(tauriRoot, "target");
  const byParent = new Map();
  for (const candidate of processes) {
    const parentPid = Number(candidate.ParentProcessId);
    const siblings = byParent.get(parentPid) ?? [];
    siblings.push(candidate);
    byParent.set(parentPid, siblings);
  }

  const classifyOwnedChild = (candidate, parentKind) => {
    const name = String(candidate.Name ?? "").toLowerCase();
    const executablePath = String(candidate.ExecutablePath ?? "");
    const commandLine = String(candidate.CommandLine ?? "");
    const normalizedCommand = commandLine.toLowerCase();

    if (parentKind === "tauri" && name === "cargo.exe") {
      return "cargo";
    }
    if (parentKind === "cargo") {
      if (name === "cargo.exe") return "cargo";
      if (name === "rustc.exe") return "compiler";
      if (
        name === "cc-switch.exe" &&
        executablePath &&
        isPathInside(targetRoot, executablePath)
      ) {
        return "app";
      }
      if (name === "cc-switch.exe") {
        return "unverified-app";
      }
    }
    if (
      parentKind === "tauri" &&
      name === "node.exe" &&
      normalizedCommand.includes("@tauri-apps/cli/tauri.js")
    ) {
      return "tauri";
    }
    return null;
  };

  const descendants = [];
  const pending = [{ pid: Number(rootPid), depth: 0, kind: "tauri" }];
  const visited = new Set([Number(rootPid)]);
  while (pending.length > 0) {
    const current = pending.shift();
    for (const candidate of byParent.get(current.pid) ?? []) {
      const pid = Number(candidate.ProcessId);
      if (!Number.isInteger(pid) || visited.has(pid)) {
        continue;
      }
      visited.add(pid);
      const kind = classifyOwnedChild(candidate, current.kind);
      if (!kind) {
        continue;
      }
      const entry = { ...candidate, depth: current.depth + 1, kind };
      descendants.push(entry);
      if (kind !== "app" && kind !== "unverified-app" && kind !== "compiler") {
        pending.push({ pid, depth: entry.depth, kind });
      }
    }
  }

  return descendants.sort((left, right) => right.depth - left.depth);
}

export function windowsFrontendDescendants(
  processes,
  rootPid,
  repoRoot = REPO_ROOT,
) {
  const nodeModulesRoot = path.join(path.resolve(repoRoot), "node_modules");
  const descendants = [];
  const pending = [{ pid: Number(rootPid), depth: 0 }];
  const visited = new Set([Number(rootPid)]);

  while (pending.length > 0) {
    const current = pending.shift();
    for (const candidate of processes.filter(
      (processInfo) =>
        Number(processInfo.ParentProcessId) === Number(current.pid),
    )) {
      const pid = Number(candidate.ProcessId);
      if (!Number.isInteger(pid) || visited.has(pid)) {
        continue;
      }
      visited.add(pid);
      const name = String(candidate.Name ?? "").toLowerCase();
      const executablePath = String(candidate.ExecutablePath ?? "");
      if (
        !["esbuild.exe", "node.exe"].includes(name) ||
        !executablePath ||
        !isPathInside(nodeModulesRoot, executablePath)
      ) {
        continue;
      }
      const entry = {
        ...candidate,
        depth: current.depth + 1,
        kind: "frontend-helper",
      };
      descendants.push(entry);
      pending.push({ pid, depth: entry.depth });
    }
  }

  return descendants.sort((left, right) => right.depth - left.depth);
}

export function windowsDevWorkerDescendants(
  processes,
  rootPid,
  repoRoot = REPO_ROOT,
) {
  const children = processes.filter(
    (candidate) => Number(candidate.ParentProcessId) === Number(rootPid),
  );
  const descendants = [];
  for (const child of children) {
    if (String(child.Name).toLowerCase() !== "node.exe") continue;
    const command = String(child.CommandLine ?? "")
      .replaceAll("\\", "/")
      .toLowerCase();
    // The runner launches scripts relative to cwd. Match the exact script
    // suffix, while descendants remain bound to this worker's PID.
    if (command.includes("node_modules/@tauri-apps/cli/tauri.js")) {
      descendants.push(
        ...windowsDevDescendants(processes, child.ProcessId, repoRoot).map(
          (entry) => ({ ...entry, depth: entry.depth + 1 }),
        ),
        { ...child, kind: "tauri", depth: 1 },
      );
    } else if (command.includes("node_modules/vite/bin/vite.js")) {
      descendants.push(
        ...windowsFrontendDescendants(processes, child.ProcessId, repoRoot).map(
          (entry) => ({ ...entry, depth: entry.depth + 1 }),
        ),
        { ...child, kind: "frontend", depth: 1 },
      );
    }
  }
  return descendants.sort((left, right) => right.depth - left.depth);
}

export function queryWindowsProcesses(
  processId,
  { runQuery = runWindowsJsonQuery } = {},
) {
  if (processId !== undefined && !Number.isInteger(processId)) {
    throw new Error("A process query requires an integer PID.");
  }
  const script = windowsJsonQueryCommand(
    `$ErrorActionPreference = 'Stop'
Get-CimInstance Win32_Process${processId === undefined ? "" : ` -Filter 'ProcessId = ${processId}'`} -ErrorAction Stop |
ForEach-Object {
  $row = $_ | Select-Object ProcessId,ParentProcessId,Name,ExecutablePath,CommandLine,CreationDate
  if ($row.Name -ieq 'cc-switch.exe') {
    $native = $null
    try {
      $native = Get-Process -Id $row.ProcessId -ErrorAction Stop
      $null = $native.Handle
      $nativeStartedAt = $native.StartTime.ToUniversalTime()
      # CIM retains microseconds, while the retained native handle retains
      # 100ns FILETIME. Bind the sources at CIM precision, then publish the
      # exact native value as a string; never round a native identity to Number.
      if ($native.Path -ine $row.ExecutablePath -or
          ($nativeStartedAt.Ticks - ($nativeStartedAt.Ticks % 10)) -ne
          ([DateTimeOffset]$row.CreationDate).UtcTicks -or $native.HasExited) {
        throw 'Development app native process identity changed.'
      }
      $row | Add-Member -NotePropertyName NativeStartedAtFiletime -NotePropertyValue $nativeStartedAt.ToFileTimeUtc().ToString([Globalization.CultureInfo]::InvariantCulture)
    } catch {
      # A racing exit or denied native query is not authority for a planned
      # stop. Keep inventory usable, but omit the unverified native identity.
    } finally {
      if ($null -ne $native) { $native.Dispose() }
    }
  }
  $row
} | ConvertTo-Json -Compress`,
  );
  const stdout = runQuery(script, "process");
  if (!stdout.trim()) {
    return [];
  }
  const parsed = parseWindowsJsonQueryOutput(stdout, "process");
  return (Array.isArray(parsed) ? parsed : [parsed]).filter(Boolean);
}

export function parseWindowsListeners(stdout) {
  if (!String(stdout ?? "").trim()) {
    return [];
  }
  const parsed = parseWindowsJsonQueryOutput(stdout, "listener");
  return (Array.isArray(parsed) ? parsed : [parsed])
    .filter(Boolean)
    .map((listener) => ({
      address: String(listener.LocalAddress),
      port: Number(listener.LocalPort),
    }))
    .filter(
      (listener) =>
        listener.address &&
        Number.isInteger(listener.port) &&
        listener.port >= 1 &&
        listener.port <= 65_535,
    );
}

function queryWindowsListeners(processInfo) {
  const processId = Number(processInfo.ProcessId);
  const script = windowsJsonQueryCommand(
    [
      `Get-NetTCPConnection -State Listen -OwningProcess ${processId} -ErrorAction SilentlyContinue |`,
      "Select-Object LocalAddress,LocalPort |",
      "Sort-Object LocalAddress,LocalPort -Unique |",
      "ConvertTo-Json -Compress",
    ].join(" "),
  );
  return parseWindowsListeners(runWindowsJsonQuery(script, "listener"));
}

export function sameWindowsProcess(left, right) {
  const leftExecutable = String(left?.ExecutablePath ?? "");
  const rightExecutable = String(right?.ExecutablePath ?? "");
  const leftCreationDate = String(left?.CreationDate ?? "");
  const rightCreationDate = String(right?.CreationDate ?? "");
  if (
    !leftExecutable ||
    !rightExecutable ||
    !leftCreationDate ||
    !rightCreationDate
  ) {
    return false;
  }
  let leftStartedAtUtc;
  let rightStartedAtUtc;
  try {
    leftStartedAtUtc = windowsProcessStartedAtUtc(left);
    rightStartedAtUtc = windowsProcessStartedAtUtc(right);
  } catch {
    return false;
  }
  return (
    (left?.NativeStartedAtFiletime === undefined ||
      right?.NativeStartedAtFiletime === undefined ||
      (validDevFiletime(left.NativeStartedAtFiletime) &&
        left.NativeStartedAtFiletime === right.NativeStartedAtFiletime)) &&
    Number(left?.ProcessId) === Number(right?.ProcessId) &&
    String(left?.Name ?? "").toLowerCase() ===
      String(right?.Name ?? "").toLowerCase() &&
    path.resolve(leftExecutable).toLowerCase() ===
      path.resolve(rightExecutable).toLowerCase() &&
    leftStartedAtUtc === rightStartedAtUtc
  );
}

const FILETIME_UNIX_OFFSET = 116444736000000000n;
const validDevFiletime = (value) =>
  typeof value === "string" &&
  /^[1-9]\d{0,19}$/.test(value) &&
  BigInt(value) <= 18446744073709551615n;

function nativeDevProcessFiletime(processInfo) {
  const value = processInfo?.NativeStartedAtFiletime;
  if (!validDevFiletime(value)) return undefined;
  try {
    const nativeTicks = BigInt(value);
    // This is only the native-to-CIM binding check. The ready/marker identity
    // below still requires equality with every exact native 100ns tick.
    return nativeTicks - (nativeTicks % 10n) ===
      utcTicks(processInfo.CreationDate) + FILETIME_UNIX_OFFSET
      ? value
      : undefined;
  } catch {
    return undefined;
  }
}

// This identity comes losslessly from the owning backend's ready packet. Never
// infer its marker directory from the device-local settings path: the app-config
// root may be overridden independently. Compare exact retained-handle FILETIME,
// not a Number or reconstructed CIM timestamp. The native planned stop also
// revalidates the retained process and marker at the mutation boundary.
export function devAppIdentityMatchesProcess(identity, processInfo) {
  if (
    !Number.isInteger(identity?.pid) ||
    identity.pid < 1 ||
    Number(processInfo?.ProcessId) !== identity.pid ||
    String(processInfo?.Name).toLowerCase() !== "cc-switch.exe" ||
    typeof identity.executablePath !== "string" ||
    !path.isAbsolute(identity.executablePath) ||
    !validDevFiletime(identity.processStartedAtTicks) ||
    typeof identity.markerPath !== "string" ||
    !path.isAbsolute(identity.markerPath) ||
    path.basename(identity.markerPath).toLowerCase() !==
      "app-run-marker.json" ||
    path.basename(path.dirname(identity.markerPath)).toLowerCase() !== "logs" ||
    typeof processInfo.ExecutablePath !== "string" ||
    path.resolve(identity.executablePath).toLowerCase() !==
      path.resolve(processInfo.ExecutablePath).toLowerCase()
  )
    return false;
  try {
    return (
      nativeDevProcessFiletime(processInfo) ===
        identity.processStartedAtTicks &&
      (identity.processStartedAtUtc === undefined ||
        utcTicks(identity.processStartedAtUtc) ===
          utcTicks(processInfo.CreationDate))
    );
  } catch {
    return false;
  }
}

// Compatibility for an already-running older launcher which never persisted a
// ready identity. A guessed default location is not authority: accept it only
// after exact process and canonical config-scope verification, then require the
// native mutation boundary to re-read a still-present marker.
export function legacyDevAppIdentityForPlannedStop(
  processInfo,
  {
    environment = process.env,
    read = readFileSync,
    resolveConfigPath = realpathSync,
  } = {},
) {
  const markerPath = resolveDevRunMarkerPath(environment);
  if (!markerPath) return undefined;
  try {
    const marker = parseGuardianJson(read(markerPath, "utf8"));
    const configRoot = resolveConfigPath(
      path.dirname(path.dirname(markerPath)),
    );
    let normalizedRoot = path.resolve(configRoot).replaceAll("/", "\\");
    if (normalizedRoot.startsWith("\\\\?\\UNC\\"))
      normalizedRoot = "\\\\" + normalizedRoot.slice(8);
    else if (normalizedRoot.startsWith("\\\\?\\"))
      normalizedRoot = normalizedRoot.slice(4);
    const configScope = createHash("sha256")
      .update(normalizedRoot.toLowerCase())
      .digest("hex")
      .slice(0, 16);
    const expectedTicks = nativeDevProcessFiletime(processInfo);
    if (
      marker.configScope !== configScope ||
      typeof marker.startedAt !== "string" ||
      !marker.startedAt.trim() ||
      !validDevFiletime(marker.processStartedAtTicks) ||
      marker.processStartedAtTicks !== expectedTicks
    )
      return undefined;
    const identity = {
      pid: marker.pid,
      executablePath: marker.executablePath,
      processStartedAtTicks: marker.processStartedAtTicks,
      processStartedAtUtc: processInfo.CreationDate,
      markerPath,
    };
    return devAppIdentityMatchesProcess(identity, processInfo)
      ? identity
      : undefined;
  } catch {
    return undefined;
  }
}

export function createDevRootRecord(
  message,
  processes,
  { repoRoot = REPO_ROOT, platform = process.platform } = {},
) {
  if (
    message?.type !== "dev-root" ||
    !["tauri", "vite"].includes(message.role) ||
    !Number.isInteger(message.pid) ||
    message.pid < 1
  )
    return undefined;
  const identity =
    platform === "win32"
      ? processes.find(
          (candidate) => Number(candidate.ProcessId) === message.pid,
        )
      : null;
  if (platform === "win32") {
    if (!identity || String(identity.Name).toLowerCase() !== "node.exe")
      return undefined;
    const command = String(identity.CommandLine ?? "")
      .replaceAll("\\", "/")
      .toLowerCase();
    const rootScript =
      message.role === "tauri"
        ? "node_modules/@tauri-apps/cli/tauri.js"
        : "node_modules/vite/bin/vite.js";
    if (!command.includes(rootScript)) return undefined;
  }
  const root = { pid: message.pid, role: message.role, identity };
  if (message.appIdentity !== undefined) {
    if (message.role !== "tauri" || platform !== "win32") return undefined;
    const app = windowsDevDescendants(processes, message.pid, repoRoot).find(
      (candidate) =>
        candidate.kind === "app" &&
        candidate.ProcessId === message.appIdentity?.pid,
    );
    if (!devAppIdentityMatchesProcess(message.appIdentity, app))
      return undefined;
    root.appIdentity = {
      pid: message.appIdentity.pid,
      executablePath: message.appIdentity.executablePath,
      processStartedAtTicks: message.appIdentity.processStartedAtTicks,
      processStartedAtUtc: app.CreationDate,
      markerPath: message.appIdentity.markerPath,
    };
  }
  return root;
}

function devAppIdentitiesFromRoots(roots = []) {
  return (Array.isArray(roots) ? roots : [])
    .filter((root) => root.role === "tauri" && root.appIdentity)
    .map((root) => root.appIdentity);
}

export function windowsProcessObservationCrashed(observed, current) {
  const completeIdentity = (identity) =>
    Number.isInteger(identity?.ProcessId) &&
    identity.ProcessId > 0 &&
    [identity.Name, identity.ExecutablePath, identity.CreationDate].every(
      (value) => typeof value === "string" && value.trim().length > 0,
    ) &&
    sameWindowsProcess(identity, identity);
  if (!completeIdentity(observed) || (current && !completeIdentity(current))) {
    return false;
  }
  return !sameWindowsProcess(observed, current);
}

export function windowsProcessStartedAtUtc(processInfo) {
  const value = String(processInfo?.CreationDate ?? "");
  const epoch = /^\/Date\((\d+)(?:[+-]\d+)?\)\/$/.exec(value);
  if (epoch) return new Date(Number(epoch[1])).toISOString();
  const wmi =
    /^(\d{4})(\d{2})(\d{2})(\d{2})(\d{2})(\d{2})(?:\.(\d{1,6}))?([+-])(\d{3})$/.exec(
      value,
    );
  if (wmi) {
    const milliseconds = Number((wmi[7] ?? "").padEnd(3, "0").slice(0, 3));
    const local = Date.UTC(
      Number(wmi[1]),
      Number(wmi[2]) - 1,
      Number(wmi[3]),
      Number(wmi[4]),
      Number(wmi[5]),
      Number(wmi[6]),
      milliseconds,
    );
    const offsetMinutes = Number(wmi[9]);
    const offsetMilliseconds =
      (wmi[8] === "+" ? 1 : -1) * offsetMinutes * 60 * 1_000;
    return new Date(local - offsetMilliseconds).toISOString();
  }
  return new Date(value).toISOString();
}

export async function waitForWindowsProcessExit(
  processInfo,
  queryProcesses,
  timeoutMs = WINDOWS_PROCESS_EXIT_TIMEOUT_MS,
) {
  const deadline = Date.now() + timeoutMs;
  while (true) {
    const current = queryProcesses().find(
      (candidate) =>
        Number(candidate.ProcessId) === Number(processInfo.ProcessId),
    );
    if (!sameWindowsProcess(processInfo, current)) {
      return;
    }
    if (Date.now() >= deadline) {
      throw new Error(
        `${processInfo.Name} PID ${processInfo.ProcessId} did not exit within ${timeoutMs}ms.`,
      );
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

export function waitForChildExit(child, timeoutMs = CHILD_EXIT_TIMEOUT_MS) {
  if (!child || child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve();
  }

  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error(`PID ${child.pid} did not exit within ${timeoutMs}ms.`));
    }, timeoutMs);
    const onExit = () => {
      cleanup();
      resolve();
    };
    const cleanup = () => {
      clearTimeout(timer);
      child.off("exit", onExit);
    };
    child.once("exit", onExit);
    if (child.exitCode !== null || child.signalCode !== null) {
      onExit();
    }
  });
}

export function observeDevChildTermination(
  child,
  classifyExit,
  {
    drainTimeoutMs = DEV_CHILD_STDIO_DRAIN_TIMEOUT_MS,
    schedule = setTimeout,
    cancelScheduled = clearTimeout,
  } = {},
) {
  let timer;
  let classified = false;
  const classifyOnce = (code, signal) => {
    if (classified) return;
    classified = true;
    if (timer !== undefined) cancelScheduled(timer);
    child.off("exit", onExit);
    child.off("close", onClose);
    classifyExit(code, signal);
  };
  const onExit = (code, signal) => {
    // Orphaned Cargo/app children can hold inherited pipes open after CLI exit.
    timer = schedule(() => classifyOnce(code, signal), drainTimeoutMs);
  };
  const onClose = (code, signal) => classifyOnce(code, signal);
  child.once("exit", onExit);
  child.once("close", onClose);
}

export function isListenerBindable(listener) {
  return new Promise((resolve) => {
    const server = net.createServer();
    const finish = (bindable) => {
      server.removeAllListeners();
      resolve(bindable);
    };
    server.once("error", () => finish(false));
    server.once("listening", () => {
      server.close((error) => finish(!error));
    });
    server.listen({
      host: listener.address,
      port: listener.port,
      exclusive: true,
    });
  });
}

export async function waitForWindowsListenersReleased(
  listeners,
  probeListener = isListenerBindable,
  timeoutMs = WINDOWS_LISTENER_RELEASE_TIMEOUT_MS,
) {
  if (listeners.length === 0) {
    return;
  }
  const deadline = Date.now() + timeoutMs;
  while (true) {
    const results = await Promise.all(listeners.map(probeListener));
    if (results.every(Boolean)) {
      return;
    }
    if (Date.now() >= deadline) {
      const endpoints = listeners
        .map(({ address, port }) => `${address}:${port}`)
        .join(", ");
      throw new Error(
        `Owned listener(s) ${endpoints} were not reusable within ${timeoutMs}ms.`,
      );
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

function runTaskkill(processId, force, tree = false) {
  return spawnSync(
    "taskkill",
    [
      "/PID",
      String(processId),
      ...(tree ? ["/T"] : []),
      ...(force ? ["/F"] : []),
    ],
    {
      encoding: "utf8",
      windowsHide: true,
    },
  );
}

export async function stopVerifiedWindowsApp(
  processInfo,
  {
    queryProcesses = queryWindowsProcesses,
    queryListeners = queryWindowsListeners,
    terminate = runTaskkill,
    waitForProcessExit = waitForWindowsProcessExit,
    waitForListenersReleased = waitForWindowsListenersReleased,
    forcedTimeoutMs = WINDOWS_PROCESS_EXIT_TIMEOUT_MS,
    plannedExitReason,
    plannedAppExits,
    appIdentities = [],
    readLegacyAppIdentity = legacyDevAppIdentityForPlannedStop,
    stopPlannedApp = stopPlannedWindowsApp,
    writeEvent = writeDevLifecycleEvent,
    log = console.log,
  } = {},
) {
  let plannedProof;
  const planned =
    plannedExitReason &&
    String(processInfo.Name).toLowerCase() === "cc-switch.exe";
  if (planned)
    writeEvent("dev-planned-app-stop", {
      app_pid: processInfo.ProcessId,
      reason: plannedExitReason,
      stage: "requested",
    });
  const listeners = queryListeners(processInfo);
  const current = queryProcesses().find(
    (candidate) =>
      Number(candidate.ProcessId) === Number(processInfo.ProcessId),
  );
  if (current && !sameWindowsProcess(processInfo, current)) {
    throw new Error(
      `PID ${processInfo.ProcessId} was reused before ${processInfo.Name} shutdown.`,
    );
  }

  if (current) {
    log(
      `[dev] Force-terminating verified ${processInfo.Name} PID ${processInfo.ProcessId} process tree before rebuild.`,
    );
    if (
      plannedExitReason &&
      String(processInfo.Name).toLowerCase() === "cc-switch.exe"
    ) {
      const appIdentity = appIdentities.length
        ? appIdentities.find((identity) =>
            devAppIdentityMatchesProcess(identity, current),
          )
        : readLegacyAppIdentity(current);
      if (!appIdentity)
        throw new Error(
          "The live development app has no verified runtime marker identity; exit it gracefully before restarting development (legacy/default marker could not be verified).",
        );
      plannedProof = stopPlannedApp(current, {
        markerPath: appIdentity.markerPath,
        reason: plannedExitReason,
        requireMarker: true,
      });
      writeEvent("dev-planned-app-stop", {
        app_pid: processInfo.ProcessId,
        reason: plannedExitReason,
        stage: plannedProof?.terminated
          ? plannedProof.markerText == null
            ? "terminated_no_marker"
            : "terminated"
          : "already_exited",
      });
    }
    // A negative native result means the retained app already exited. Never
    // fall back to a PID-based kill after that identity may have been reused.
    const mayTerminate = !plannedProof;
    const forcedResult = mayTerminate
      ? terminate(processInfo.ProcessId, true, true)
      : undefined;
    if (forcedResult?.error) {
      throw forcedResult.error;
    }
    try {
      await waitForProcessExit(processInfo, queryProcesses, forcedTimeoutMs);
    } catch (error) {
      throw new Error(
        `Could not stop owned ${processInfo.Name} process tree at PID ${processInfo.ProcessId}: ${String(forcedResult?.stderr ?? "").trim() || error.message}`,
      );
    }
  }
  if (planned && !current)
    writeEvent("dev-planned-app-stop", {
      app_pid: processInfo.ProcessId,
      reason: plannedExitReason,
      stage: "already_exited_before_stop",
    });

  if (listeners.length > 0) {
    log(
      `[dev] Waiting for ${listeners.length} owned listener(s) to become reusable.`,
    );
    await waitForListenersReleased(listeners);
  }
  if (plannedProof?.terminated) plannedAppExits?.push(plannedProof);
}

export async function runPlannedDevCleanup(
  cleanup,
  reason,
  { commit = commitPlannedDevExit } = {},
) {
  const plannedAppExits = [];
  await cleanup({ plannedExitReason: reason, plannedAppExits });
  for (const proof of plannedAppExits) commit(proof);
}

export async function stopWindowsProcess(
  child,
  selectDescendants,
  {
    queryProcesses = queryWindowsProcesses,
    queryListeners = queryWindowsListeners,
    terminate = runTaskkill,
    waitForProcessExit = waitForWindowsProcessExit,
    waitForListenersReleased = waitForWindowsListenersReleased,
    terminateRoot = false,
    expectedRootIdentity,
    plannedExitReason,
    plannedAppExits,
    appIdentities,
    readLegacyAppIdentity,
    stopPlannedApp,
    log = console.log,
  } = {},
) {
  const processes = queryProcesses();
  const initialRoot = processes.find(
    (candidate) => Number(candidate.ProcessId) === Number(child.pid),
  );
  // Recorded roots may already be gone, leaving owned descendants behind.
  // A reused root PID belongs to a different tree and must never be selected.
  if (
    expectedRootIdentity &&
    initialRoot &&
    !sameWindowsProcess(expectedRootIdentity, initialRoot)
  ) {
    return;
  }
  const rootIdentity = expectedRootIdentity ?? initialRoot;
  const descendants = selectDescendants(processes, child.pid);

  for (const descendant of descendants) {
    if (descendant.kind === "unverified-app") {
      const current = queryProcesses().find(
        (candidate) =>
          Number(candidate.ProcessId) === Number(descendant.ProcessId),
      );
      if (!current) {
        continue;
      }
      throw new Error(
        `Refusing to restart because cc-switch.exe PID ${descendant.ProcessId} is outside the verified Cargo target directory or has no executable path.`,
      );
    }
    const current = queryProcesses().find(
      (candidate) =>
        Number(candidate.ProcessId) === Number(descendant.ProcessId),
    );
    if (!sameWindowsProcess(descendant, current)) {
      continue;
    }
    if (descendant.kind === "app" || descendant.kind === "frontend") {
      await stopVerifiedWindowsApp(descendant, {
        queryProcesses,
        queryListeners,
        terminate,
        waitForProcessExit,
        waitForListenersReleased,
        plannedExitReason,
        plannedAppExits,
        appIdentities,
        readLegacyAppIdentity,
        stopPlannedApp,
        log,
      });
      continue;
    }
    const result = terminate(descendant.ProcessId, true);
    if (result.error) {
      throw result.error;
    }
    try {
      await waitForProcessExit(descendant, queryProcesses);
    } catch (error) {
      throw new Error(
        `Could not stop owned ${descendant.Name} PID ${descendant.ProcessId}: ${String(result.stderr ?? "").trim() || error.message}`,
      );
    }
  }

  if (terminateRoot) {
    const currentRoot = queryProcesses().find(
      (candidate) => Number(candidate.ProcessId) === Number(child.pid),
    );
    // Descendant/listener cleanup can await for a minute. Recheck the original
    // identity immediately before taskkill so a recycled PID cannot be killed.
    if (sameWindowsProcess(rootIdentity, currentRoot)) {
      const rootResult = terminate(child.pid, true, true);
      if (rootResult?.error) throw rootResult.error;
      await waitForProcessExit(currentRoot, queryProcesses);
    }
  } else if (child.exitCode === null && child.signalCode === null) {
    try {
      child.kill();
    } catch (error) {
      if (error.code !== "ESRCH") {
        throw error;
      }
    }
  }
  await waitForChildExit(child);
}

async function stopProcessTree(child, selectWindowsDescendants, options) {
  if (!child) {
    return;
  }

  if (process.platform === "win32") {
    await stopWindowsProcess(child, selectWindowsDescendants, options);
  } else {
    if (child.exitCode !== null || child.signalCode !== null) {
      return;
    }
    try {
      process.kill(-child.pid, "SIGTERM");
    } catch (error) {
      if (error.code !== "ESRCH") {
        throw error;
      }
    }
    await waitForChildExit(child);
  }
}

function isPortOpenOnHost(port, host) {
  return new Promise((resolve) => {
    const socket = net.createConnection({ host, port });
    const finish = (isOpen) => {
      socket.destroy();
      resolve(isOpen);
    };
    socket.setTimeout(500);
    socket.once("connect", () => {
      finish(true);
    });
    socket.once("error", () => finish(false));
    socket.once("timeout", () => finish(false));
  });
}

async function isPortOpen(port) {
  const results = await Promise.all([
    isPortOpenOnHost(port, "127.0.0.1"),
    isPortOpenOnHost(port, "::1"),
  ]);
  return results.some(Boolean);
}

async function waitForPort(port, child, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) {
      throw new Error("Vite exited before its development server was ready.");
    }
    if (await isPortOpen(port)) {
      return;
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new Error(`Vite did not open port ${port} within ${timeoutMs}ms.`);
}

function queryCargoTargetDirectory() {
  const result = spawnSync(
    "cargo",
    [
      "metadata",
      "--manifest-path",
      path.join(TAURI_DIR, "Cargo.toml"),
      "--no-deps",
      "--format-version",
      "1",
    ],
    {
      cwd: REPO_ROOT,
      env: process.env,
      encoding: "utf8",
      windowsHide: true,
    },
  );
  if (result.error) {
    throw result.error;
  }
  if (result.status !== 0) {
    throw new Error(
      String(result.stderr ?? "").trim() ||
        `cargo metadata exited with status ${result.status}.`,
    );
  }
  const metadata = JSON.parse(result.stdout);
  return metadata.target_directory;
}

export function reportDevSupervisorDecision(
  decision,
  outcome,
  logger = console,
) {
  if (decision.restart)
    logger.log(
      `[dev watchdog] pnpm dev session exited (${outcome.signal ?? `code ${outcome.exitCode}`}); restarting the complete Vite + Cargo/Tauri dev build.`,
    );
  else if (decision.reason === "rate-limited")
    logger.error(
      `[dev watchdog] Restart limit reached (${DEV_RECOVERY_POLICY.maxAutomaticDevRestarts} in ${DEV_RECOVERY_POLICY.restartWindowMs / 60_000} minutes).`,
    );
}

export async function superviseDevSessions({
  spawnSession,
  cleanSession,
  beforeSpawn,
  decideOwnedExit,
  readEnabled = readDevWatchdogEnabled,
  isStopping = () => false,
  waitToRestart = () =>
    new Promise((resolve) => setTimeout(resolve, DEV_AUTO_RESTART_DELAY_MS)),
  now = Date.now,
  restartTimesMs = [],
  restartLimit = DEV_RECOVERY_POLICY.maxRestarts,
  onRestart = () => {},
  onEvent = () => {},
}) {
  while (!isStopping()) {
    const release = beforeSpawn ? await beforeSpawn() : null;
    let child;
    let exited;
    try {
      if (isStopping()) return 0;
      child = spawnSession();
      exited = new Promise((resolve) => {
        const onExit = (exitCode, signal) => {
          child.off("error", onError);
          resolve({ exitCode, signal });
        };
        const onError = (error) => {
          child.off("exit", onExit);
          resolve({ exitCode: 1, signal: null, error });
        };
        child.once("exit", onExit);
        child.once("error", onError);
      });
    } finally {
      if (release) await release();
    }
    const outcome = await exited;
    // Cleanup finishes before a new worker starts; orphaned Cargo, cc-switch
    // and Vite processes must not retain listeners or the debug executable.
    await cleanSession(child);
    const decisionAtMs = now();
    const decision = decideOwnedExit
      ? await decideOwnedExit(child, outcome)
      : devWorkerRestartDecision({
          ...outcome,
          expectedExit: isStopping(),
          watchdogEnabled: readEnabled(),
          nowMs: decisionAtMs,
          restartTimesMs,
          maxRestarts: restartLimit,
        });
    const watchdogEvent =
      decision.reason === "rate-limited"
        ? {
            event: "dev-session-restart-limited",
            detail: {
              supervisorPid: process.pid,
              restartCount: readDevRestartTimesMs(
                { restartTimesMs },
                decisionAtMs,
              ).length,
            },
          }
        : null;
    onEvent(decision, outcome, watchdogEvent);
    if (!decision.restart) return outcome.exitCode ?? 1;
    if (!decideOwnedExit) {
      const restartAtMs = now();
      restartTimesMs.splice(
        0,
        restartTimesMs.length,
        ...readDevRestartTimesMs({ restartTimesMs }, restartAtMs),
        restartAtMs,
      );
      onRestart();
    }
    await waitToRestart();
    if (!readEnabled()) return outcome.exitCode ?? 1;
  }
  return 0;
}

export function devWorkerCommand(
  args,
  environment = process.env,
  pipeOutput = devRecoveryOutputInstalled(),
) {
  return {
    executable: process.execPath,
    args: [fileURLToPath(import.meta.url), DEV_WORKER_FLAG, ...args],
    options: {
      cwd: REPO_ROOT,
      env: { ...environment, [DEV_SUPERVISOR_ENV]: "1" },
      stdio: [
        "inherit",
        pipeOutput ? "pipe" : "inherit",
        pipeOutput ? "pipe" : "inherit",
        "ipc",
      ],
      detached: process.platform !== "win32",
      windowsHide: true,
    },
  };
}

function devSessionPath() {
  const settingsPath = resolveDevSettingsPath();
  return settingsPath
    ? path.join(path.dirname(settingsPath), "logs", "dev-session.json")
    : null;
}

export function devSessionEnvironment(environment) {
  return Object.fromEntries(
    DEV_SESSION_ENV_KEYS.filter(
      (key) => typeof environment?.[key] === "string",
    ).map((key) => [key, environment[key]]),
  );
}

/**
 * A worker may retire its monitors on IPC disconnect only when the canonical
 * marker proves that a serialized manual launcher already owns the handoff.
 * Every process identity in this check is exact; PID equality alone is not
 * sufficient because Windows can recycle a PID between observations.
 */
export function isManualTakeoverHandoff(
  session,
  { workerPid, workerIdentity, supervisorPid } = {},
) {
  const owner = session?.handoffOwner;
  const exactWorkerIdentity = (recorded) => {
    if (!sameWindowsProcess(recorded, workerIdentity)) return false;
    try {
      return (
        utcTicks(recorded.CreationDate) ===
          utcTicks(workerIdentity.CreationDate) &&
        Number(recorded.ParentProcessId) === Number(supervisorPid) &&
        Number(workerIdentity.ParentProcessId) === Number(supervisorPid) &&
        typeof recorded.CommandLine === "string" &&
        recorded.CommandLine === workerIdentity.CommandLine
      );
    } catch {
      return false;
    }
  };
  if (
    session?.schemaVersion !== 1 ||
    session.state !== "stopping" ||
    session.handoffIntent !== "manual_takeover" ||
    !owner ||
    !Number.isSafeInteger(workerPid) ||
    workerPid < 1 ||
    !Number.isSafeInteger(supervisorPid) ||
    supervisorPid < 1 ||
    Number(session.supervisorPid) !== Number(supervisorPid) ||
    Number(owner.supervisorPid) !== Number(supervisorPid) ||
    owner.supervisorStartedAtUtc !== session.supervisorStartedAtUtc ||
    Number(session.workerPid) !== Number(workerPid) ||
    Number(owner.workerPid) !== Number(workerPid) ||
    !workerIdentity ||
    !exactWorkerIdentity(session.workerIdentity) ||
    !exactWorkerIdentity(owner.workerIdentity)
  ) {
    return false;
  }
  return true;
}

export function preserveManualTakeoverHandoff(session, persisted) {
  const {
    handoffIntent: _intent,
    handoffOwner: _owner,
    handoffPhase: _phase,
    ...current
  } = session;
  if (
    current.state !== "running" ||
    persisted?.supervisorStartedAtUtc !== current.supervisorStartedAtUtc ||
    persisted?.repoRoot !== current.repoRoot ||
    persisted?.scriptPath !== current.scriptPath ||
    persisted?.supervisorExecutablePath !== current.supervisorExecutablePath ||
    !isManualTakeoverHandoff(persisted, {
      workerPid: current.workerPid,
      workerIdentity: current.workerIdentity,
      supervisorPid: current.supervisorPid,
    })
  )
    return current;
  return {
    ...current,
    state: "stopping",
    handoffIntent: persisted.handoffIntent,
    handoffOwner: persisted.handoffOwner,
    handoffPhase: persisted.handoffPhase,
  };
}

export function createDevSupervisorHandoff({
  getWorker,
  getContext,
  readSession,
  persistSession,
  onRequested,
}) {
  const verified = () => {
    const session = readSession();
    const context = getContext();
    return session?.supervisorStartedAtUtc === context.supervisorStartedAtUtc &&
      isManualTakeoverHandoff(session, context)
      ? session
      : undefined;
  };
  return {
    request() {
      const child = getWorker();
      if (!child?.connected) return false;
      let session;
      try {
        session = verified();
      } catch {
        return false;
      }
      if (!session) return false;
      onRequested();
      if (session.handoffPhase !== "worker_ready") {
        try {
          child.send({ type: "dev-handoff" }, () => {});
        } catch {
          return false;
        }
      }
      return true;
    },
    acknowledge(child, message) {
      if (
        child !== getWorker() ||
        message?.type !== "dev-handoff-ready" ||
        message.workerPid !== child?.pid
      )
        return false;
      let session;
      try {
        session = verified();
      } catch {
        return false;
      }
      if (!session) return false;
      onRequested();
      try {
        persistSession({ ...session, handoffPhase: "worker_ready" });
      } catch {
        return false;
      }
      return true;
    },
  };
}

export function retireDevWorkerForManualHandoff({
  readSession,
  context,
  isRetired,
  retireMonitors,
  acknowledge,
}) {
  let session;
  try {
    session = readSession();
  } catch {
    return false;
  }
  if (!isManualTakeoverHandoff(session, context)) return false;
  if (!isRetired()) retireMonitors();
  acknowledge({ type: "dev-handoff-ready", workerPid: context.workerPid });
  return true;
}

export async function waitForManualDevHandoffReady({
  expected,
  readSession,
  refreshHandoff,
  timeoutMs = 15_000,
  now = Date.now,
  wait = (milliseconds) =>
    new Promise((resolve) => setTimeout(resolve, milliseconds)),
}) {
  const deadline = now() + timeoutMs;
  let refreshAfter = now() + 1_000;
  while (true) {
    let lostPublication = false;
    try {
      const session = readSession();
      if (
        session?.supervisorStartedAtUtc === expected.supervisorStartedAtUtc &&
        session.handoffPhase === "worker_ready" &&
        isManualTakeoverHandoff(session, {
          supervisorPid: expected.supervisorPid,
          workerPid: expected.workerPid,
          workerIdentity: expected.workerIdentity,
        })
      )
        return session;
      // A queued old publication may have read running before native prepare
      // wrote the intent. Revalidate natively before republishing only that
      // exact still-running owner; ordinary stop and new owners stay closed.
      lostPublication =
        session?.state === "running" &&
        session.supervisorStartedAtUtc === expected.supervisorStartedAtUtc &&
        isManualTakeoverHandoff(
          {
            ...session,
            state: "stopping",
            handoffIntent: "manual_takeover",
            handoffOwner: {
              supervisorPid: expected.supervisorPid,
              supervisorStartedAtUtc: expected.supervisorStartedAtUtc,
              workerPid: expected.workerPid,
              workerIdentity: expected.workerIdentity,
            },
          },
          {
            supervisorPid: expected.supervisorPid,
            workerPid: expected.workerPid,
            workerIdentity: expected.workerIdentity,
          },
        );
    } catch {}
    if (
      lostPublication &&
      refreshHandoff &&
      now() >= refreshAfter &&
      now() < deadline
    ) {
      await refreshHandoff();
      refreshAfter = now() + 1_000;
      continue;
    }
    if (now() >= deadline)
      throw new Error(
        "The previous development worker did not acknowledge a verified handoff; its owner was left running.",
      );
    await wait(Math.min(50, deadline - now()));
  }
}

export async function handleDevWorkerDisconnect({
  isStopping,
  readSession,
  workerPid,
  supervisorPid,
  queryWorkerIdentity,
  verifiedWorkerIdentity,
  retireMonitors,
  shutdown,
  writeEvent = writeDevLifecycleEvent,
  timeoutMs = 5_000,
  now = Date.now,
  wait = (milliseconds) =>
    new Promise((resolve) => setTimeout(resolve, milliseconds)),
}) {
  const deadline = now() + timeoutMs;
  let workerIdentity = verifiedWorkerIdentity;
  while (true) {
    if (isStopping()) return "already-stopping";
    if (!workerIdentity) {
      try {
        workerIdentity = queryWorkerIdentity();
      } catch {}
    }
    try {
      if (
        isManualTakeoverHandoff(readSession(), {
          workerPid,
          workerIdentity,
          supervisorPid,
        })
      ) {
        retireMonitors();
        writeEvent("dev-worker-disconnect", {
          worker_pid: workerPid,
          decision: "handoff",
          identity_source: verifiedWorkerIdentity ? "startup" : "disconnect",
        });
        return "handoff";
      }
    } catch {}
    if (now() >= deadline) break;
    await wait(Math.min(50, deadline - now()));
  }
  writeEvent("dev-worker-disconnect", {
    worker_pid: workerPid,
    decision: workerIdentity ? "no_exact_handoff" : "identity_unavailable",
  });
  void shutdown(1);
  return "shutdown";
}

function writeDevWatchdogEvent(event, detail) {
  const markerPath = devSessionPath();
  if (!markerPath) return;
  try {
    const record = JSON.stringify({
      timestamp: new Date().toISOString(),
      event,
      detail,
    });
    const line = Buffer.from(`${record}\n`);
    if (line.length > DEV_WATCHDOG_LOG_MAX_BYTES) return;
    appendBoundedDevLog(
      path.join(path.dirname(markerPath), "dev-watchdog.jsonl"),
      line,
      DEV_WATCHDOG_LOG_MAX_BYTES,
    );
  } catch {}
}

function writeDevLifecycleEvent(event, detail) {
  if (isMainModule) writeDevWatchdogEvent(event, detail);
}

export function recordUnexpectedTauriExit(
  { code, signal, uncleanExit, appPid, workerPid },
  { platform = process.platform, writeEvent = writeDevWatchdogEvent } = {},
) {
  const status =
    platform === "win32" && Number.isInteger(code) ? code >>> 0 : null;
  writeEvent("dev-tauri-unexpected-exit", {
    workerPid,
    appPid: appPid ?? null,
    exitCode: code ?? null,
    signal: signal ?? null,
    crashMarkerPresent: uncleanExit,
    windowsStatus:
      status === null ? null : `0x${status.toString(16).padStart(8, "0")}`,
    windowsStatusName: status === 0xc00000fd ? "STATUS_STACK_OVERFLOW" : null,
  });
}

export function devTerminalNativeCrashOutcome({
  attemptId,
  code,
  buildFingerprint,
  buildInputsStable,
  appIdentity,
}) {
  // The Tauri wrapper can lose the app identity before reporting the native
  // status. Preserve this fatal evidence without guessing a replacement app.
  const nativeStatus = normalizeNativeStatus(code);
  if (!attemptId || !isNativeStackOverflowStatus(nativeStatus)) {
    return null;
  }
  return {
    kind: "native-crash",
    appPid: appIdentity?.pid ?? null,
    processStartedAtTicks: appIdentity?.processStartedAtTicks ?? null,
    buildFingerprint: buildInputsStable ? buildFingerprint : null,
    artifactId: null,
    nativeStatus,
    uptimeMs: 0,
  };
}

function devBuildRevision() {
  const git = (args) =>
    spawnSync("git", ["--no-optional-locks", ...args], {
      cwd: REPO_ROOT,
      windowsHide: true,
      timeout: 2_000,
      maxBuffer: 512 * 1024,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    });
  const revision = git(["rev-parse", "--verify", "HEAD"]);
  const status = git(["status", "--porcelain", "--untracked-files=normal"]);
  return {
    revision: revision.status === 0 ? revision.stdout.trim() : null,
    dirty: status.status === 0 ? status.stdout.length > 0 : null,
  };
}

function writeDevCrashReport(markerPath, report) {
  const filename = path.join(path.dirname(markerPath), "dev-crash-report.json");
  const temporary = `${filename}.${randomUUID()}.tmp`;
  let created = false;
  try {
    const descriptor = openSync(temporary, "wx");
    created = true;
    try {
      writeFileSync(descriptor, `${JSON.stringify(report, null, 2)}\n`);
    } finally {
      closeSync(descriptor);
    }
    renameSync(temporary, filename);
    console.error(
      `[dev watchdog] Automatic recovery paused (${report.reason}). Report: ${filename}`,
    );
  } catch {
    if (created) {
      try {
        rmSync(temporary, { force: true });
      } catch {}
    }
    console.error(
      `[dev watchdog] Automatic recovery paused (${report.reason}). Could not write the incident report.`,
    );
  }
}

function devSupervisorIsAlive(session, processes) {
  if (!Number.isInteger(session?.supervisorPid) || session.supervisorPid < 1)
    return false;
  if (process.platform === "win32") {
    const identity = processes.find(
      (candidate) => Number(candidate.ProcessId) === session.supervisorPid,
    );
    return Boolean(
      identity &&
      typeof identity.ExecutablePath === "string" &&
      typeof identity.CreationDate === "string" &&
      path.resolve(identity.ExecutablePath).toLowerCase() ===
        path.resolve(session.supervisorExecutablePath).toLowerCase() &&
      windowsProcessStartedAtUtc(identity) === session.supervisorStartedAtUtc,
    );
  }
  try {
    process.kill(session.supervisorPid, 0);
    return true;
  } catch (error) {
    if (error.code !== "ESRCH") throw error;
    return false;
  }
}

/**
 * Bounded fallback used only after the authoritative Windows process query
 * times out. It may prove that a PID is absent, but it must never claim that
 * a live PID belongs to our supervisor. Exact executable/start-time identity
 * remains mandatory in the replacement publication path.
 */
export function probeDevSupervisorLivenessFallback(
  supervisorPid,
  {
    platform = process.platform,
    kill = process.kill,
    run = spawnSync,
    timeoutMs = DEV_WATCHDOG_LIVENESS_FALLBACK_TIMEOUT_MS,
  } = {},
) {
  if (
    platform !== "win32" ||
    !Number.isSafeInteger(supervisorPid) ||
    supervisorPid < 1
  )
    return "unknown";
  try {
    kill(supervisorPid, 0);
    return "present";
  } catch (error) {
    // ESRCH proves absence. EPERM/EACCES proves that the PID exists but is
    // inaccessible to this process; never let a secondary query override that
    // positive liveness signal. Other errors remain unknown and may use the
    // bounded tasklist cross-check below.
    if (error?.code === "ESRCH") return "absent";
    if (["EPERM", "EACCES"].includes(error?.code)) return "present";
  }
  try {
    const result = run(
      "tasklist.exe",
      ["/FI", `PID eq ${supervisorPid}`, "/FO", "CSV", "/NH"],
      {
        encoding: "utf8",
        windowsHide: true,
        timeout: timeoutMs,
        maxBuffer: DEV_WATCHDOG_LIVENESS_FALLBACK_MAX_BUFFER,
      },
    );
    if (!result || result.error || result.status !== 0) return "unknown";
    const pidPattern = new RegExp(`^"[^"\r\n]+","${supervisorPid}"(?:,|$)`);
    const lines = String(result.stdout ?? "").split(/\r?\n/);
    return lines.some((line) => pidPattern.test(line.trim()))
      ? "present"
      : "absent";
  } catch {
    return "unknown";
  }
}

export async function waitForDevSupervisorPublication({
  expected,
  readSession,
  isRunning,
  verifyOwnership = () => expected.supervisorStartedAtUtc !== undefined,
  timeoutMs = DEV_SUPERVISOR_PUBLICATION_TIMEOUT_MS,
  onTimeout = () => {},
  now = Date.now,
  wait = (milliseconds) =>
    new Promise((resolve) => setTimeout(resolve, milliseconds)),
}) {
  const deadline = now() + timeoutMs;
  let timeoutReported = false;
  const normalizeExecutable = (value) => {
    const resolved = path.resolve(value);
    return process.platform === "win32" ? resolved.toLowerCase() : resolved;
  };
  while (true) {
    if (!isRunning()) {
      throw new Error(
        `Replacement dev supervisor PID ${expected.supervisorPid} exited before publishing its session.`,
      );
    }
    let session;
    try {
      session = readSession();
    } catch {
      // An in-progress or unreadable marker is not a confirmed handoff.
    }
    const matchesReplacement =
      session?.schemaVersion === 1 &&
      session.state === "running" &&
      session.supervisorPid === expected.supervisorPid &&
      typeof session.supervisorExecutablePath === "string" &&
      normalizeExecutable(session.supervisorExecutablePath) ===
        normalizeExecutable(expected.supervisorExecutablePath) &&
      session.repoRoot === expected.repoRoot &&
      session.scriptPath === expected.scriptPath &&
      Number.isFinite(Date.parse(session.supervisorStartedAtUtc)) &&
      (expected.supervisorStartedAtUtc === undefined ||
        session.supervisorStartedAtUtc === expected.supervisorStartedAtUtc) &&
      Date.parse(session.startedAtUtc) >= expected.launchedAtMs;
    if (matchesReplacement) {
      try {
        if (verifyOwnership(session)) return session;
      } catch {
        // Transient identity-query failures cannot release recovery ownership.
      }
    }
    if (!timeoutReported && now() >= deadline) {
      timeoutReported = true;
      // A live unpublished child still owns this attempt; never race fallback.
      onTimeout(
        new Error(
          `Replacement dev supervisor PID ${expected.supervisorPid} did not publish its owned session within ${timeoutMs}ms.`,
        ),
      );
    }
    await wait(100);
  }
}

function persistDetachedDevSession(markerPath, session) {
  const temporary = `${markerPath}.${process.pid}.tmp`;
  writeFileSync(temporary, JSON.stringify(session));
  renameSync(temporary, markerPath);
}

export async function handoffDetachedDevSupervisor({
  supervisorPid,
  markerPath,
  session,
  now = Date.now,
  readEnabled = readDevWatchdogEnabled,
  persistSession = (nextSession) =>
    persistDetachedDevSession(markerPath, nextSession),
  readSession = () => JSON.parse(readFileSync(markerPath, "utf8")),
  acquireLaunchLock = acquireDevSessionLaunchLock,
  spawnReplacement = async (specification) => {
    const { child } = await spawnDevRecoveryProcess(specification);
    return child;
  },
  waitForPublication = waitForDevSupervisorPublication,
  queryProcesses = queryWindowsProcesses,
  isSupervisorAbsent = () => {
    if (process.platform === "win32") {
      try {
        const processes = queryProcesses(supervisorPid);
        return (
          Array.isArray(processes) &&
          !processes.some(
            (candidate) => Number(candidate.ProcessId) === supervisorPid,
          )
        );
      } catch {
        return probeDevSupervisorLivenessFallback(supervisorPid) === "absent";
      }
    }
    try {
      process.kill(supervisorPid, 0);
      return false;
    } catch (error) {
      return error?.code === "ESRCH";
    }
  },
  writeEvent = writeDevWatchdogEvent,
  executable = process.execPath,
  scriptPath = fileURLToPath(import.meta.url),
  repoRoot = REPO_ROOT,
  environment = process.env,
}) {
  // This snapshot is the version observed by the detached watcher. It is not
  // authority to overwrite a marker that an explicit/newer launcher published.
  const observedSession = structuredClone(session);
  const normalizePath = (value) => {
    if (typeof value !== "string") return undefined;
    const normalized = path.resolve(value);
    return process.platform === "win32" ? normalized.toLowerCase() : normalized;
  };
  const sessionChanged = (current) => {
    if (current?.state === "stopping") return "intentional-stop";
    return current?.schemaVersion === 1 &&
      current.state === "running" &&
      current.supervisorPid === supervisorPid &&
      Number.isSafeInteger(supervisorPid) &&
      supervisorPid > 0 &&
      typeof current.supervisorStartedAtUtc === "string" &&
      Number.isFinite(Date.parse(current.supervisorStartedAtUtc)) &&
      normalizePath(current.supervisorExecutablePath) ===
        normalizePath(executable) &&
      normalizePath(current.repoRoot) === normalizePath(repoRoot) &&
      normalizePath(current.scriptPath) === normalizePath(scriptPath) &&
      isDeepStrictEqual(current, observedSession)
      ? undefined
      : "superseded-session";
  };
  const skip = (reason, current, retry = false) => {
    const decision = { restart: false, reason };
    writeEvent("dev-supervisor-restart-skipped", {
      supervisorPid,
      reason,
      restartCount: readDevRestartTimesMs(current, now()).length,
    });
    return { restarted: false, ...(retry ? { retry: true } : {}), decision };
  };
  let replacement;
  let decision;
  let launchedAtMs;
  const buildStop = (current) => {
    try {
      return devBuildRecoveryPauseReason(current);
    } catch {
      return "invalid-build-recovery";
    }
  };
  const releaseLaunch = await acquireLaunchLock({ markerPath });
  try {
    releaseLaunch.assertHeld();
    let current = readSession();
    releaseLaunch.assertHeld();
    let changed = sessionChanged(current);
    if (changed) return skip(changed, current);
    const initialBuildStop = buildStop(current);
    if (initialBuildStop) return skip(initialBuildStop, current);
    decision = devWorkerRestartDecision({
      exitCode: 1,
      signal: null,
      watchdogEnabled: readEnabled(),
      nowMs: now(),
      restartTimesMs: readDevRestartTimesMs(current, now()),
      maxRestarts: DEV_RECOVERY_POLICY.maxAutomaticDevRestarts,
    });
    if (!decision.restart) return skip(decision.reason, current);

    // An earlier absent observation can become stale while a manual launch is
    // waiting for serialization. Unknown/present cannot authorize a relaunch.
    const absent = await isSupervisorAbsent({
      supervisorPid,
      session: current,
    });
    releaseLaunch.assertHeld();
    current = readSession();
    releaseLaunch.assertHeld();
    changed = sessionChanged(current);
    if (changed) return skip(changed, current);
    if (absent !== true)
      return skip("supervisor-present-or-unknown", current, true);
    const finalBuildStop = buildStop(current);
    if (finalBuildStop) return skip(finalBuildStop, current);
    const nowMs = now();
    const restartTimesMs = readDevRestartTimesMs(current, nowMs);
    decision = devWorkerRestartDecision({
      exitCode: 1,
      signal: null,
      watchdogEnabled: readEnabled(),
      nowMs,
      restartTimesMs,
      maxRestarts: DEV_RECOVERY_POLICY.maxAutomaticDevRestarts,
    });
    if (!decision.restart) return skip(decision.reason, current);
    releaseLaunch.assertHeld();
    const claimed = { ...current, restartTimesMs: [...restartTimesMs, nowMs] };
    delete claimed.supervisorRestartTimesMs;
    persistSession(claimed);
    releaseLaunch.assertHeld();

    // Charge the one canonical ledger and launch under the same ownership gate
    // used by explicit pnpm dev. Never hold it while waiting for the child to
    // publish: the child must acquire this gate to claim the replacement.
    launchedAtMs = now();
    writeEvent("dev-supervisor-restarting", {
      oldPid: supervisorPid,
      outputPath: devRecoveryLogPath(markerPath),
    });
    releaseLaunch.assertHeld();
    replacement = await spawnReplacement({
      executable,
      markerPath,
      args: [
        scriptPath,
        DEV_RECOVERY_FLAG,
        String(supervisorPid),
        ...claimed.args,
      ],
      options: {
        cwd: repoRoot,
        env: { ...environment, ...devSessionEnvironment(claimed.environment) },
      },
    });
  } finally {
    await releaseLaunch();
  }
  try {
    await waitForPublication({
      expected: {
        supervisorPid: replacement.pid,
        supervisorExecutablePath: executable,
        repoRoot,
        scriptPath,
        launchedAtMs,
      },
      readSession,
      isRunning: () =>
        replacement.exitCode === null && replacement.signalCode === null,
      verifyOwnership: (recorded) =>
        process.platform !== "win32" ||
        devSupervisorIsAlive(recorded, queryProcesses(replacement.pid)),
      onTimeout: (error) =>
        writeEvent("dev-supervisor-publication-timeout", {
          oldPid: supervisorPid,
          newPid: replacement.pid,
          error: error.message,
        }),
    });
    writeEvent("dev-supervisor-restarted", {
      oldPid: supervisorPid,
      newPid: replacement.pid,
    });
  } catch (error) {
    writeEvent("dev-supervisor-publication-failed", {
      oldPid: supervisorPid,
      newPid: replacement.pid,
      error: error.message,
    });
    return {
      restarted: false,
      retry: true,
      decision,
      replacementPid: replacement.pid,
    };
  } finally {
    replacement.unref();
  }
  return { restarted: true, decision, replacementPid: replacement.pid };
}

export async function runDetachedDevWatchdog(
  supervisorPid,
  {
    markerPath = devSessionPath(),
    readSession = () => JSON.parse(readFileSync(markerPath, "utf8")),
    wait = (milliseconds) =>
      new Promise((resolve) => setTimeout(resolve, milliseconds)),
    queryProcesses = queryWindowsProcesses,
    livenessFallback = ({ supervisorPid: pid }) =>
      probeDevSupervisorLivenessFallback(pid),
    handoff = handoffDetachedDevSupervisor,
    writeEvent = writeDevWatchdogEvent,
    now = Date.now,
  } = {},
) {
  if (!markerPath) return;
  const diagnosticTimes = new Map();
  const writeDiagnostic = (event, detail) => {
    // Keep different outcomes (especially absence) visible, but don't write
    // the same failed probe on every retry or key by arbitrary error strings.
    const key = `${event}:${detail.result ?? "failed"}`;
    const at = now();
    const lastDiagnosticAt = diagnosticTimes.get(key);
    if (
      lastDiagnosticAt === undefined ||
      at - lastDiagnosticAt >= DEV_WATCHDOG_DIAGNOSTIC_INTERVAL_MS
    ) {
      writeEvent(event, detail);
      diagnosticTimes.set(key, at);
    }
  };
  while (true) {
    await wait(DEV_WATCHDOG_POLL_MS);
    try {
      let session;
      try {
        session = readSession();
      } catch (error) {
        if (error.code === "ENOENT") return;
        throw error;
      }
      if (
        session.supervisorPid !== supervisorPid ||
        session.state !== "running" ||
        session.repoRoot !== REPO_ROOT ||
        session.scriptPath !== fileURLToPath(import.meta.url)
      )
        return;
      let alive;
      try {
        alive = devSupervisorIsAlive(
          session,
          process.platform === "win32" ? queryProcesses(supervisorPid) : [],
        );
      } catch (error) {
        const fallback = await livenessFallback({
          supervisorPid,
          error,
          session,
        });
        writeDiagnostic("dev-watchdog-liveness-fallback", {
          supervisorPid,
          result: ["present", "absent", "unknown"].includes(fallback)
            ? fallback
            : "unknown",
          reason: String(error?.message || error).slice(0, 240),
        });
        // Only a positive absence proof can advance to recovery. A live or
        // unknown fallback result remains fail-closed and retries later.
        if (fallback !== "absent") continue;
        alive = false;
      }
      if (alive) continue;
      const result = await handoff({
        supervisorPid,
        markerPath,
        session,
        readSession,
        queryProcesses,
      });
      if (result.retry) continue;
      return;
    } catch (error) {
      writeDiagnostic("dev-watchdog-iteration-failed", {
        error: String(error?.message ?? error).slice(0, 240),
      });
    }
  }
}

function sendDevRoot(role, child, appIdentity) {
  if (process.connected)
    process.send({
      type: "dev-root",
      role,
      pid: child.pid,
      ...(appIdentity ? { appIdentity } : {}),
    });
}

export async function cleanRecordedDevRoots(
  roots,
  {
    queryProcesses = queryWindowsProcesses,
    stopProcess = stopWindowsProcess,
    platform = process.platform,
    ...options
  } = {},
) {
  for (const root of roots) {
    const select =
      root.role === "tauri"
        ? windowsDevDescendants
        : windowsFrontendDescendants;
    if (platform === "win32") {
      const current = queryProcesses().find(
        (candidate) => Number(candidate.ProcessId) === root.pid,
      );
      if (current && !sameWindowsProcess(root.identity, current)) continue;
      const child = { pid: root.pid, exitCode: 0, signalCode: null };
      await stopProcess(
        child,
        (processes, pid) => [
          ...select(processes, pid),
          ...(current
            ? [
                {
                  ...current,
                  depth: 0,
                  kind: root.role === "vite" ? "frontend" : "tauri",
                },
              ]
            : []),
        ],
        {
          ...options,
          queryProcesses,
          appIdentities: devAppIdentitiesFromRoots([root]),
          terminateRoot: true,
          expectedRootIdentity: root.identity,
        },
      );
    } else {
      try {
        process.kill(-root.pid, "SIGTERM");
      } catch (error) {
        if (error.code !== "ESRCH") throw error;
      }
    }
  }
}

export async function cleanRecordedDevWorker(
  session,
  {
    queryProcesses = queryWindowsProcesses,
    stopProcess = stopWindowsProcess,
    platform = process.platform,
    ...options
  } = {},
) {
  if (!Number.isInteger(session?.workerPid)) return;
  if (platform !== "win32") {
    try {
      process.kill(-session.workerPid, "SIGTERM");
    } catch (error) {
      if (error.code !== "ESRCH") throw error;
    }
    return;
  }
  const current = queryProcesses().find(
    (candidate) => Number(candidate.ProcessId) === session.workerPid,
  );
  if (!current) return;
  const command = String(current.CommandLine ?? "");
  const matchesIdentity = session.workerIdentity
    ? sameWindowsProcess(session.workerIdentity, current)
    : String(current.Name).toLowerCase() === "node.exe" &&
      command.includes(fileURLToPath(import.meta.url)) &&
      command.includes(DEV_WORKER_FLAG) &&
      Date.parse(windowsProcessStartedAtUtc(current)) >=
        Date.parse(session.startedAtUtc);
  if (!matchesIdentity) return;
  await stopProcess(
    { pid: session.workerPid, exitCode: 0, signalCode: null },
    windowsDevWorkerDescendants,
    {
      ...options,
      queryProcesses,
      appIdentities: devAppIdentitiesFromRoots(session.roots),
      terminateRoot: true,
      expectedRootIdentity: current,
    },
  );
}

export function persistIndependentWatchdog({
  launch,
  persist,
  stop,
  onCleanupFailure = () => {},
}) {
  const identity = launch();
  try {
    persist(identity);
    return identity;
  } catch (error) {
    try {
      stop(identity);
    } catch (cleanupError) {
      onCleanupFailure(cleanupError);
    }
    throw error;
  }
}

async function runDevSupervisor(launchArgs) {
  const launch = parseDevSupervisorLaunchArgs(launchArgs);
  const { args } = launch;
  // Validate the requested settings before retiring a working development session.
  parseDelayMs(args);
  parseNoRebuild(args);
  parsePort();
  const markerPath = devSessionPath();
  const useBuildRecovery = process.platform === "win32" && Boolean(markerPath);
  const releaseLaunch = await acquireDevSessionLaunchLock({ markerPath });
  let launchReleased = false;
  try {
    const readSession = () => JSON.parse(readFileSync(markerPath, "utf8"));
    const cleanSessionRecord = async (record, options) => {
      await cleanRecordedDevWorker(record, options);
      await cleanRecordedDevRoots(record.roots ?? [], options);
    };
    const { previous, restartTimesMs, plannedCleanupComplete } =
      await prepareDevSessionLaunch({
        markerPath,
        repoRoot: REPO_ROOT,
        scriptPath: fileURLToPath(import.meta.url),
        executable: process.execPath,
        ...launch,
        queryProcesses: () =>
          process.platform === "win32" ? queryWindowsProcesses() : [],
        assertLaunchHeld: releaseLaunch.assertHeld,
        beforeOwnerStop: async (
          current,
          _handoffSession,
          { refreshHandoff },
        ) => {
          const ready = await waitForManualDevHandoffReady({
            expected: current,
            readSession,
            refreshHandoff,
          });
          writeDevLifecycleEvent("dev-live-owner-handoff", {
            supervisor_pid: current.supervisorPid,
            stage: "worker_ready",
          });
          await runPlannedDevCleanup(
            (options) => cleanSessionRecord(ready, options),
            "development_manual_restart",
          );
        },
      });
    if (previous && !plannedCleanupComplete) {
      console.log(
        `[dev] Replacing previous development session (PID ${previous.supervisorPid}).`,
      );
      // Keep startup serialized until all old worker roots/listeners are gone.
      // No replacement marker may discard their cleanup identity in the meantime.
      // Old workers cannot acknowledge the live-owner protocol. Their first
      // replacement remains an unplanned transition rather than a false proof.
      await cleanSessionRecord(previous);
    }
    releaseLaunch.assertHeld();
    let supervisorIdentity;
    const processes =
      process.platform === "win32" ? queryWindowsProcesses() : [];
    if (process.platform === "win32") {
      supervisorIdentity = processes.find(
        (candidate) => Number(candidate.ProcessId) === process.pid,
      );
      if (!supervisorIdentity) {
        throw new Error(
          "Could not verify this development supervisor's process identity.",
        );
      }
    }
    let worker;
    let workerIdentity;
    let stopping = false;
    let manualHandoff = false;
    let roots = new Map();
    let restartTimer;
    let finishRestartWait;
    let buildAttempt;
    let buildMessages = Promise.resolve();
    let buildPersistenceFailed = false;
    let retryFingerprint;
    const previousBuildRecovery = readDevBuildRecovery(previous);
    const session = {
      schemaVersion: 1,
      handoffProtocolVersion: 1,
      supervisorPid: process.pid,
      supervisorExecutablePath: process.execPath,
      supervisorStartedAtUtc: supervisorIdentity
        ? windowsProcessStartedAtUtc(supervisorIdentity)
        : new Date(Date.now() - process.uptime() * 1000).toISOString(),
      repoRoot: REPO_ROOT,
      scriptPath: fileURLToPath(import.meta.url),
      args,
      environment: devSessionEnvironment(process.env),
      startedAtUtc: new Date().toISOString(),
      restartTimesMs,
      supervisorLaunchCount: (previous?.supervisorLaunchCount ?? 0) + 1,
      workerLaunchCount: previous?.workerLaunchCount ?? 0,
      state: "running",
      ...(previousBuildRecovery && { buildRecovery: previousBuildRecovery }),
    };
    const lockPath = markerPath ? `${markerPath}.lock` : null;
    if (lockPath) {
      mkdirSync(path.dirname(lockPath), { recursive: true });
      let lock;
      try {
        lock = openSync(lockPath, "wx");
      } catch (error) {
        if (error.code !== "EEXIST") throw error;
        let owner;
        try {
          owner = JSON.parse(readFileSync(lockPath, "utf8"));
        } catch {}
        if (
          devSupervisorIsAlive(
            owner,
            process.platform === "win32" ? queryWindowsProcesses() : [],
          ) ||
          (!owner && Date.now() - statSync(lockPath).mtimeMs < 5_000)
        )
          throw new Error(
            "Another pnpm dev supervisor is starting or running.",
          );
        rmSync(lockPath);
        lock = openSync(lockPath, "wx");
      }
      try {
        writeFileSync(lock, JSON.stringify(session));
      } finally {
        closeSync(lock);
      }
    }
    const writeSession = (record) => {
      const temporary = `${markerPath}.${process.pid}.tmp`;
      writeFileSync(temporary, JSON.stringify(record));
      renameSync(temporary, markerPath);
    };
    const saveSession = () => {
      if (!markerPath) return;
      mkdirSync(path.dirname(markerPath), { recursive: true });
      let persisted;
      // The new explicit launcher writes this record while the old supervisor
      // is still alive. Preserve it across any queued root/worker publication
      // so the old worker cannot lose the handoff intent before disconnect.
      if (session.state === "running") {
        try {
          persisted = JSON.parse(readFileSync(markerPath, "utf8"));
        } catch {}
      }
      writeSession(
        preserveManualTakeoverHandoff(
          {
            ...session,
            workerPid: worker?.pid,
            workerIdentity,
            roots: [...roots.values()],
          },
          persisted,
        ),
      );
    };
    const isCurrentOwner = (record) =>
      record?.supervisorPid === process.pid &&
      record.supervisorStartedAtUtc === session.supervisorStartedAtUtc &&
      record.state === "running" &&
      !record.handoffIntent &&
      !stopping &&
      !manualHandoff;
    const withWorkerLedger = async (child, operation) => {
      const release = await acquireDevSessionLaunchLock({ markerPath });
      try {
        release.assertHeld();
        const current = readSession();
        if (
          !isCurrentOwner(current) ||
          worker !== child ||
          current.workerPid !== child.pid
        )
          return null;
        const persist = (updated) => {
          release.assertHeld();
          writeSession(updated);
          for (const key of ["pendingWorkerOutcome", "buildRecovery"]) {
            if (Object.hasOwn(updated, key)) session[key] = updated[key];
            else delete session[key];
          }
          session.state = updated.state;
          restartTimesMs.splice(
            0,
            restartTimesMs.length,
            ...updated.restartTimesMs,
          );
        };
        return operation(current, persist);
      } finally {
        await release();
      }
    };
    const receiveBuildMessage = (child, message) =>
      withWorkerLedger(child, (current, persist) => {
        const { attemptId } = message;
        if (!isDevBuildAttemptId(attemptId)) return false;
        const previous = readDevBuildRecovery(current);
        const appIdentity = roots.get("tauri")?.appIdentity;
        if (message.type === "dev-build-start") {
          if (
            !isDevBuildFingerprint(message.buildFingerprint) ||
            buildAttempt?.id === attemptId ||
            previous?.lastAttemptId === attemptId
          )
            return false;
          if (
            retryFingerprint &&
            retryFingerprint !== message.buildFingerprint
          ) {
            console.error(
              "[dev watchdog] Build inputs changed before the retry. Run pnpm dev to launch the new inputs.",
            );
            return false;
          }
          retryFingerprint = undefined;
          persist({ ...current, pendingWorkerOutcome: attemptId });
          buildAttempt = {
            id: attemptId,
            fingerprint: message.buildFingerprint,
            revision: devBuildRevision(),
          };
          return true;
        }
        if (buildAttempt?.id !== attemptId || buildAttempt.decision)
          return false;
        if (message.type === "dev-build-ready") {
          if (
            current.pendingWorkerOutcome !== attemptId ||
            !appIdentity ||
            appIdentity.pid !== message.appPid ||
            appIdentity.processStartedAtTicks !== message.processStartedAtTicks
          )
            return false;
          const updated = { ...current };
          delete updated.pendingWorkerOutcome;
          if (
            message.buildFingerprint === buildAttempt.fingerprint &&
            isDevBuildFingerprint(message.artifactId)
          ) {
            buildAttempt.artifactId = message.artifactId;
            if (
              previous &&
              previous.state.buildFingerprint !== buildAttempt.fingerprint
            )
              delete updated.buildRecovery;
          }
          persist(updated);
          return true;
        }
        const outcome = readDevBuildOutcome(
          message,
          buildAttempt.id,
          appIdentity,
        );
        if (!outcome) return false;
        if (
          outcome.verifiedBuildFingerprint !== buildAttempt.fingerprint ||
          (outcome.kind === "native-crash" &&
            outcome.artifactId !== buildAttempt.artifactId)
        ) {
          outcome.verifiedBuildFingerprint = null;
        }
        const nowMs = Date.now();
        const result = commitDevBuildOutcome(
          current,
          {
            attemptId,
            outcome,
            nowMs,
            watchdogEnabled: readDevWatchdogEnabled(),
            maxRestarts: DEV_RECOVERY_POLICY.maxAutomaticDevRestarts,
          },
          persist,
          { cleanupPending: true },
        );
        if (!result.updated) return false;
        buildAttempt.decision = result.decision;
        if (result.paused) {
          writeDevCrashReport(
            markerPath,
            devCrashReport(result.updated.buildRecovery, outcome, {
              nowMs,
              ...buildAttempt.revision,
            }),
          );
        }
        return true;
      });
    const stop = (exitCode) => {
      if (stopping) return;
      stopping = true;
      manualHandoff = false;
      process.exitCode = exitCode;
      session.state = "stopping";
      delete session.handoffIntent;
      delete session.handoffOwner;
      delete session.handoffPhase;
      saveSession();
      clearTimeout(restartTimer);
      finishRestartWait?.();
      if (worker?.connected) worker.send({ type: "dev-shutdown", exitCode });
    };
    const onInterrupt = () => stop(130);
    const onTerminate = () => stop(143);
    process.once("SIGINT", onInterrupt);
    process.once("SIGTERM", onTerminate);
    saveSession();
    writeDevLifecycleEvent("dev-supervisor-started", {
      supervisorPid: process.pid,
      supervisorLaunchCount: session.supervisorLaunchCount,
      previousSupervisorPid: previous?.supervisorPid ?? null,
    });
    const handoff = createDevSupervisorHandoff({
      getWorker: () => worker,
      getContext: () => ({
        supervisorPid: process.pid,
        supervisorStartedAtUtc: session.supervisorStartedAtUtc,
        workerPid: worker?.pid,
        workerIdentity,
      }),
      readSession,
      persistSession: writeSession,
      onRequested: () => {
        if (!manualHandoff)
          writeDevLifecycleEvent("dev-live-owner-handoff", {
            supervisor_pid: process.pid,
            stage: "requested",
          });
        manualHandoff = true;
        clearTimeout(restartTimer);
        finishRestartWait?.();
      },
    });
    const handoffTimer = setInterval(() => {
      if (!stopping) handoff.request();
    }, 250);
    if (markerPath) {
      const outputPath = devRecoveryLogPath(markerPath);
      console.log(
        `[dev watchdog] Launcher recovery output: ${outputPath}. Follow it with Get-Content -LiteralPath '${outputPath.replaceAll("'", "''")}' -Tail 60 -Wait.`,
      );
      try {
        const watchdogArgs = [
          fileURLToPath(import.meta.url),
          DEV_WATCHDOG_FLAG,
          String(process.pid),
        ];
        if (process.platform === "win32") {
          // A detached child still inherits pnpm's ancestor job. An independent
          // native launch is required for recovery after pnpm itself exits.
          session.watchdogIdentity = persistIndependentWatchdog({
            launch: () =>
              launchIndependentWindowsProcess({
                executable: process.execPath,
                args: watchdogArgs,
                cwd: REPO_ROOT,
                env: process.env,
              }),
            persist: (identity) => {
              session.watchdogIdentity = identity;
              saveSession();
            },
            stop: (identity) => {
              const result = stopIndependentWindowsProcess(identity);
              delete session.watchdogIdentity;
              return result;
            },
            onCleanupFailure: (cleanupError) =>
              writeDevWatchdogEvent("dev-watchdog-cleanup-failed", {
                error: cleanupError.message,
              }),
          });
          appendDevRecoveryOutput(
            outputPath,
            `${JSON.stringify({
              timestamp: new Date().toISOString(),
              event: "dev-independent-watchdog-started",
              pid: process.pid,
              watchdogPid: session.watchdogIdentity.ProcessId,
            })}\n`,
          );
        } else {
          const { child: detachedWatchdog } = await spawnDevRecoveryProcess({
            executable: process.execPath,
            markerPath,
            args: watchdogArgs,
            options: { cwd: REPO_ROOT, env: process.env },
          });
          detachedWatchdog.unref();
          detachedWatchdog.once("error", (error) =>
            writeDevWatchdogEvent("dev-watchdog-spawn-failed", {
              error: error.message,
            }),
          );
        }
      } catch (error) {
        writeDevWatchdogEvent("dev-watchdog-spawn-failed", {
          error: error.message,
        });
        console.error(
          "[dev watchdog] Could not start launcher recovery; see dev-watchdog.jsonl.",
        );
      }
    }
    let completed = false;
    try {
      const code = await superviseDevSessions({
        restartLimit: DEV_RECOVERY_POLICY.maxAutomaticDevRestarts,
        beforeSpawn: useBuildRecovery
          ? async () => {
              if (!launchReleased) {
                launchReleased = true;
                return releaseLaunch;
              }
              const release = await acquireDevSessionLaunchLock({ markerPath });
              try {
                release.assertHeld();
                if (isCurrentOwner(readSession())) return release;
                throw new Error(
                  "Development recovery no longer owns its session",
                );
              } catch (error) {
                await release();
                throw error;
              }
            }
          : undefined,
        spawnSession() {
          roots = new Map();
          buildAttempt = undefined;
          buildMessages = Promise.resolve();
          buildPersistenceFailed = false;
          session.workerLaunchCount += 1;
          saveSession();
          const command = devWorkerCommand(args);
          worker = spawn(command.executable, command.args, command.options);
          const sessionWorker = worker;
          for (const [stream, destination] of [
            [sessionWorker.stdout, process.stdout],
            [sessionWorker.stderr, process.stderr],
          ]) {
            // An orphan inheriting a worker pipe must not outlive the checks
            // that otherwise let this exact supervisor exit.
            stream?.unref?.();
            stream?.on("data", (chunk) => destination.write(chunk));
          }
          workerIdentity = null;
          saveSession();
          if (process.platform === "win32" && worker.pid) {
            workerIdentity = queryWindowsProcesses().find(
              (candidate) => Number(candidate.ProcessId) === worker.pid,
            );
            saveSession();
          }
          writeDevLifecycleEvent("dev-worker-started", {
            supervisorPid: process.pid,
            workerPid: worker.pid ?? null,
            supervisorLaunchCount: session.supervisorLaunchCount,
            workerLaunchCount: session.workerLaunchCount,
          });
          // The replacement now owns its first worker and its persisted identity.
          // Concurrent explicit launches can take over after the startup gate opens.
          if (!launchReleased) {
            releaseLaunch.assertHeld();
            launchReleased = true;
            void releaseLaunch();
          }
          worker.on("message", (message) => {
            if (worker !== sessionWorker) return;
            if (
              useBuildRecovery &&
              [
                "dev-build-start",
                "dev-build-ready",
                "dev-build-outcome",
              ].includes(message?.type)
            ) {
              buildMessages = buildMessages.then(async () => {
                let accepted = false;
                try {
                  accepted = await receiveBuildMessage(sessionWorker, message);
                } catch {
                  buildPersistenceFailed = true;
                  console.error(
                    "[dev watchdog] Could not persist owned build evidence.",
                  );
                }
                if (sessionWorker.connected) {
                  sessionWorker.send(
                    {
                      type: "dev-build-ack",
                      operation: message.type,
                      attemptId: message.attemptId,
                      accepted: accepted === true,
                    },
                    () => {},
                  );
                }
              });
              return;
            }
            if (handoff.acknowledge(sessionWorker, message)) {
              writeDevLifecycleEvent("dev-live-owner-handoff", {
                supervisor_pid: process.pid,
                stage: "readiness_persisted",
              });
              return;
            }
            if (
              message?.type !== "dev-root" ||
              !["tauri", "vite"].includes(message.role) ||
              !Number.isInteger(message.pid)
            )
              return;
            const root = createDevRootRecord(
              message,
              process.platform === "win32" ? queryWindowsProcesses() : [],
            );
            if (!root) return;
            roots.set(message.role, root);
            saveSession();
          });
          return worker;
        },
        decideOwnedExit: useBuildRecovery
          ? async (child, exit) => {
              if (stopping || manualHandoff)
                return { restart: false, reason: "expected-exit" };
              await buildMessages;
              if (buildPersistenceFailed)
                return { restart: false, reason: "persistence-failed" };
              try {
                return (
                  (await withWorkerLedger(child, (current, persist) => {
                    const attemptId = buildAttempt?.id ?? randomUUID();
                    let decision = buildAttempt?.decision;
                    let updated;
                    if (decision) {
                      if (current.pendingWorkerOutcome !== attemptId)
                        return {
                          restart: false,
                          reason: "stale-worker-outcome",
                        };
                      updated = finishDevBuildWorker(current, decision);
                      persist(updated);
                    } else {
                      const result = commitDevBuildOutcome(
                        current,
                        {
                          attemptId,
                          watchdogEnabled: readDevWatchdogEnabled(),
                          maxRestarts:
                            DEV_RECOVERY_POLICY.maxAutomaticDevRestarts,
                          nowMs: Date.now(),
                          expectedExit: ["SIGINT", "SIGTERM"].includes(
                            exit.signal,
                          ),
                          cleanExit:
                            exit.exitCode === 0 && exit.signal === null,
                        },
                        persist,
                      );
                      decision = result.decision;
                      updated = result.updated;
                      if (!updated) return decision;
                    }
                    worker = undefined;
                    workerIdentity = undefined;
                    roots.clear();
                    retryFingerprint =
                      decision.reason === "native-crash-retry"
                        ? updated.buildRecovery.state.buildFingerprint
                        : undefined;
                    return decision;
                  })) ?? { restart: false, reason: "superseded-session" }
                );
              } catch {
                console.error(
                  "[dev watchdog] Could not persist the build recovery decision. Restart refused.",
                );
                return { restart: false, reason: "persistence-failed" };
              }
            }
          : undefined,
        async cleanSession(child) {
          if (manualHandoff) return;
          if (!child.pid) return;
          if (process.platform === "win32") {
            await stopProcessTree(child, windowsDevWorkerDescendants, {
              expectedRootIdentity: workerIdentity,
            });
          } else {
            try {
              process.kill(-child.pid, "SIGTERM");
            } catch (error) {
              if (error.code !== "ESRCH") throw error;
            }
          }
          await cleanRecordedDevRoots([...roots.values()]);
        },
        isStopping: () => stopping || manualHandoff,
        restartTimesMs: session.restartTimesMs,
        onRestart: saveSession,
        waitToRestart: () =>
          new Promise((resolve) => {
            finishRestartWait = resolve;
            restartTimer = setTimeout(resolve, DEV_AUTO_RESTART_DELAY_MS);
          }),
        onEvent(decision, outcome, watchdogEvent) {
          if (watchdogEvent) {
            writeDevWatchdogEvent(watchdogEvent.event, watchdogEvent.detail);
          }
          reportDevSupervisorDecision(decision, outcome);
        },
      });
      // Keep the ancestor alive until the new launcher commits its app receipt
      // and explicitly stops this owner. Windows job teardown would otherwise
      // kill remaining roots before the new cleanup transaction can complete.
      while (manualHandoff && !stopping) {
        await new Promise((resolve) => setTimeout(resolve, 250));
      }
      if (!stopping) process.exitCode = code;
      completed = true;
    } finally {
      process.off("SIGINT", onInterrupt);
      process.off("SIGTERM", onTerminate);
      clearTimeout(restartTimer);
      clearInterval(handoffTimer);
      if (markerPath && completed && !manualHandoff) {
        let recorded;
        try {
          recorded = JSON.parse(readFileSync(markerPath, "utf8"));
        } catch {}
        if (
          recorded?.supervisorPid === process.pid &&
          recorded?.supervisorStartedAtUtc === session.supervisorStartedAtUtc &&
          !Object.hasOwn(recorded, "buildRecovery") &&
          !Object.hasOwn(recorded, "pendingWorkerOutcome")
        )
          rmSync(markerPath, { force: true });
        let owner;
        try {
          owner = JSON.parse(readFileSync(lockPath, "utf8"));
        } catch {}
        if (
          owner?.supervisorPid === process.pid &&
          owner?.supervisorStartedAtUtc === session.supervisorStartedAtUtc
        )
          rmSync(lockPath, { force: true });
      }
    }
  } finally {
    await releaseLaunch();
  }
}

async function runDevWorker(args) {
  const hadParent = typeof process.send === "function";
  const useBuildRecovery =
    hadParent && process.platform === "win32" && Boolean(devSessionPath());
  const supervisorPid = process.ppid;
  // This process cannot reuse its own PID while alive. Capture its verified
  // identity before launching app roots so handoff cleanup never depends on
  // an overloaded CIM probe at the moment its parent is terminated.
  let verifiedWorkerIdentity;
  if (hadParent && process.platform === "win32") {
    try {
      verifiedWorkerIdentity = queryWindowsProcesses(process.pid).find(
        (candidate) => Number(candidate.ProcessId) === process.pid,
      );
    } catch {}
  }
  let parentLost = hadParent && !process.connected;
  let requestedExitCode;
  if (hadParent) {
    process.once("disconnect", () => {
      parentLost = true;
    });
    process.on("message", (message) => {
      if (message?.type === "dev-shutdown")
        requestedExitCode = message.exitCode ?? 0;
    });
  }
  if (args.includes("--help") || args.includes("-h")) {
    console.log(`Usage: pnpm dev:delayed -- [--delay milliseconds] [--no-rebuild]

Runs Vite with immediate frontend HMR and always builds the Tauri backend once
on startup. Later backend edits rebuild only after they remain unchanged for
the configured quiet period.

Options:
  -d, --delay <ms>  Quiet period before a backend rebuild (default: 14400000 / 4 hours)
  --no-rebuild      Disable rebuilds triggered by later source edits; startup
                    still builds the backend (watchdog recovery still applies)

Watchdog:
  watchdogEnabled recovers unexpected process exits, up to
  ${DEV_RECOVERY_POLICY.maxAutomaticDevRestarts} automatic restart(s) per ${DEV_RECOVERY_POLICY.restartWindowMs / 60_000} minutes.
  Sustained reconnect loops are recorded as diagnostics and do not trigger a full-session restart. On Windows, confirmed
  compile failures and repeat native crashes of a verified build pause recovery
  and write dev-crash-report.json. Start a new build manually after an input change.
  The detached watchdog can recover an absent supervisor after it verifies that
  the session is eligible. Its launcher output goes to dev-recovery.log.
  Ctrl+C, a clean/manual quit, a disabled watchdog, or the restart limit does
  not trigger another launch.

Environment:
  TAURI_DEV_REBUILD_DELAY_MS  Same setting as --delay; CLI option takes priority
  TAURI_DEV_NO_REBUILD         Same setting as --no-rebuild (1/true or 0/false)
  CCSM_CARGO_TARGET_MAX_GB     Debug cache cleanup threshold in GiB (default: 6, 0 disables)

Use "pnpm dev:immediate" for the same verified lifecycle with no quiet delay.`);
    return;
  }

  const delayMs = parseDelayMs(args);
  const noRebuild = parseNoRebuild(args);
  const frontendPort = parsePort();
  assertNormalCargoTargetDirectory(path.join(TAURI_DIR, "target"));
  assertNormalCargoTargetDirectory(queryCargoTargetDirectory(), {});
  if (await isPortOpen(frontendPort)) {
    throw new Error(
      `Port ${frontendPort} is already in use. Stop the existing dev session before running pnpm dev:delayed.`,
    );
  }
  // Drain parent-disconnect/shutdown events after synchronous Cargo preflight.
  await new Promise((resolve) => setImmediate(resolve));
  if (
    parentLost ||
    (hadParent && !process.connected) ||
    requestedExitCode !== undefined
  ) {
    process.exitCode = requestedExitCode ?? 1;
    if (process.connected) process.disconnect();
    return;
  }

  console.log(
    `[dev] Frontend HMR is immediate; backend ${noRebuild ? "rebuilds are disabled (--no-rebuild)" : `rebuilds after ${delayMs}ms without changes`}.`,
  );

  const vite = startProcess(process.execPath, [
    "./node_modules/vite/bin/vite.js",
    "--port",
    String(frontendPort),
    "--strictPort",
  ]);
  sendDevRoot("vite", vite);
  let tauri;
  const appIdentitiesByTauri = new WeakMap();
  let backendWatchers = [];
  let shuttingDown = false;
  let restartInProgress = false;
  let shutdownPromise;
  let tauriRecovery;
  let nativeExitObserver;
  let recoveringTauri;
  let backendContentRevision = 0;
  const expectedTauriExits = createExpectedExitRegistry();
  const backendContentTracker = createBackendContentTracker();
  let lastBackendEditAt;
  let lastBackendEditPaths = [];

  const logBackendEvent = (message) => {
    console.log(`[dev ${new Date().toISOString()}] ${message}`);
  };

  const reportScheduledRebuild = (changedPaths, scheduleResult) => {
    const displayedPaths = changedPaths.slice(0, 3).join(", ");
    const extraCount = changedPaths.length - 3;
    const summary = `${displayedPaths}${extraCount > 0 ? ` (+${extraCount} more)` : ""}`;
    const lastEdit = lastBackendEditAt
      ? `; last edit detected at ${lastBackendEditAt}`
      : "";
    if (scheduleResult === "deferred") {
      logBackendEvent(
        `Backend changed while building: ${summary}; one follow-up rebuild will run after this build settles${lastEdit}.`,
      );
      return;
    }
    logBackendEvent(
      `Backend changed: ${summary}; rebuilding after ${delayMs}ms without further backend edits${lastEdit}.`,
    );
  };

  const changeBatcher = createChangeEventBatcher(
    WATCH_EVENT_BATCH_MS,
    (changedPaths) => {
      if (shuttingDown) return false;
      let contentStateChanged = false;
      for (const changedPath of changedPaths) {
        if (
          backendContentTracker.record(
            changedPath,
            path.join(TAURI_DIR, changedPath),
          )
        ) {
          contentStateChanged = true;
        }
      }
      if (!contentStateChanged) {
        return false;
      }
      backendContentRevision += 1;

      const dirtyPaths = backendContentTracker.dirtyPaths();
      if (dirtyPaths.length === 0) {
        rebuildGate.clearChange();
        logBackendEvent(
          "Backend edit reverted to the current build baseline; pending rebuild cancelled.",
        );
        lastBackendEditAt = new Date().toISOString();
        lastBackendEditPaths = [];
        return true;
      }
      lastBackendEditAt = new Date().toISOString();
      lastBackendEditPaths = dirtyPaths;
      const displayedPaths = dirtyPaths.slice(0, 8).join(", ");
      const extraCount = dirtyPaths.length - 8;
      logBackendEvent(
        `Backend edit detected: ${displayedPaths}${extraCount > 0 ? ` (+${extraCount} more)` : ""}.`,
      );
      if (noRebuild) {
        logBackendEvent(
          `Backend rebuild suppressed; latest detected edit is ${lastBackendEditAt}.`,
        );
      } else {
        reportScheduledRebuild(dirtyPaths, rebuildGate.scheduleChange());
      }
      return true;
    },
  );

  const closeBackendWatchers = () => {
    changeBatcher.cancel();
    for (const backendWatcher of backendWatchers) {
      backendWatcher.close();
    }
    backendWatchers = [];
  };

  const startBackendWatchers = () => {
    if (backendWatchers.length > 0) {
      return;
    }

    const addWatcher = (watchedPath, options, resolveChangedPath) => {
      const backendWatcher = watch(
        watchedPath,
        options,
        (_eventType, filename) => {
          const changedPath = resolveChangedPath(filename);
          if (changedPath) {
            changeBatcher.add(changedPath);
          }
        },
      );
      backendWatcher.on("error", (error) => {
        if (shuttingDown) {
          return;
        }
        void shutdownWithError(
          new Error(
            `Backend watcher failed for ${watchedPath}: ${error.message}`,
          ),
        );
      });
      backendWatchers.push(backendWatcher);
    };

    for (const relativePath of BACKEND_WATCH_DIRECTORIES) {
      const watchedPath = path.join(TAURI_DIR, relativePath);
      if (!existsSync(watchedPath)) {
        continue;
      }
      if (!statSync(watchedPath).isDirectory()) {
        throw new Error(
          `Backend watch path is not a directory: ${watchedPath}`,
        );
      }
      addWatcher(watchedPath, { recursive: true }, (filename) =>
        filename ? path.join(relativePath, filename.toString()) : null,
      );
    }

    addWatcher(TAURI_DIR, { recursive: false }, resolveTauriRootBackendInput);
    addWatcher(REPO_ROOT, { recursive: false }, resolveRepoRootBackendInput);
    addWatcher(
      path.join(REPO_ROOT, "contracts"),
      { recursive: false },
      (filename) =>
        filename
          ? resolveRepoRootBackendInput(
              path.join("contracts", filename.toString()),
            )
          : null,
    );
    console.log("[dev] Backend watcher armed.");
  };

  const startTauri = async () => {
    let outputTail = "";
    let cargoStderrTail = "";
    let appStarted = false;
    const sessionStartedAt = Date.now();
    const devUrl = `http://localhost:${frontendPort}`;
    const inputs = snapshotBackendFileFingerprints({
      includeBuildOptions: useBuildRecovery,
    });
    backendContentTracker.beginBuild(inputs);
    const startRevision = backendContentRevision;
    const buildFingerprint = useBuildRecovery
      ? devBuildFingerprint(inputs, { devUrl })
      : null;
    const attemptId = useBuildRecovery ? randomUUID() : null;
    const stableBuildInputs = () => {
      try {
        return (
          startRevision === backendContentRevision &&
          buildFingerprint ===
            devBuildFingerprint(
              snapshotBackendFileFingerprints({ includeBuildOptions: true }),
              { devUrl },
            )
        );
      } catch {
        return false;
      }
    };
    if (
      attemptId &&
      !(await exchangeDevBuildMessage(process, {
        type: "dev-build-start",
        attemptId,
        buildFingerprint,
      }))
    )
      throw new Error("Could not establish owned development build inputs");
    if (shuttingDown) return;
    let observedAppProcess;
    let processQueryFailed = false;
    let artifactId;
    let readyFingerprint;
    let exitProbe;
    let terminalRecoveryStarted = false;
    const child = startProcess(
      process.execPath,
      [
        "./node_modules/@tauri-apps/cli/tauri.js",
        "dev",
        "--no-watch",
        "--config",
        JSON.stringify({
          build: {
            beforeDevCommand: "",
            devUrl,
          },
        }),
      ],
      {
        stdio: ["inherit", "pipe", "pipe"],
        windowsHide: true,
        env: {
          ...process.env,
          CARGO_INCREMENTAL: DEV_CARGO_INCREMENTAL,
          // In a `pnpm dev` session this Node process owns the Tauri child.
          // The Rust supervisor stays disabled here so both layers cannot
          // relaunch the same app after one crash.
          [DEV_SUPERVISOR_ENV]: "1",
        },
      },
    );
    tauri = child;
    sendDevRoot("tauri", child);
    child.once("error", (error) => {
      if (!shuttingDown && tauri === child) {
        void shutdownWithError(
          new Error(`Could not start the Tauri backend: ${error.message}`),
        );
      }
    });

    const packetReader = createDevWatchdogOutputReader(
      (packet) => {
        if (tauri !== child || shuttingDown) {
          return;
        }
        if (
          packet.event === "ready" &&
          Number.isInteger(packet.pid) &&
          packet.pid > 0 &&
          typeof packet.executablePath === "string" &&
          isPathInside(path.join(TAURI_DIR, "target"), packet.executablePath) &&
          validDevFiletime(packet.processStartedAtTicks) &&
          typeof packet.markerPath === "string"
        ) {
          if (process.platform === "win32") {
            try {
              const processes = queryWindowsProcesses();
              const root = createDevRootRecord(
                {
                  type: "dev-root",
                  role: "tauri",
                  pid: child.pid,
                  appIdentity: packet,
                },
                processes,
              );
              if (root?.appIdentity) {
                appIdentitiesByTauri.set(child, root.appIdentity);
                observedAppProcess = processes.find(
                  (candidate) => Number(candidate.ProcessId) === packet.pid,
                );
                sendDevRoot("tauri", child, root.appIdentity);
                if (attemptId && !exitProbe) {
                  exitProbe = observeDevNativeExit(root.appIdentity);
                  nativeExitObserver = exitProbe;
                  try {
                    if (stableBuildInputs()) {
                      artifactId = devBuildArtifactId(
                        root.appIdentity,
                        statSync(root.appIdentity.executablePath, {
                          bigint: true,
                        }),
                      );
                      readyFingerprint = buildFingerprint;
                    }
                  } catch {
                    // Missing proof leaves the artifact unassociated with these inputs.
                  }
                  void exchangeDevBuildMessage(process, {
                    type: "dev-build-ready",
                    attemptId,
                    appPid: root.appIdentity.pid,
                    processStartedAtTicks:
                      root.appIdentity.processStartedAtTicks,
                    buildFingerprint: readyFingerprint,
                    artifactId,
                  });
                }
              }
            } catch {
              // A failed OS query is not proof that the app crashed and cannot
              // authorize a planned stop against a guessed config directory.
            }
          } else {
            appIdentitiesByTauri.set(child, packet);
          }
        }
      },
      { parsePacket: parseGuardianJson },
    );

    const backendProcessCrashed = () => {
      const appIdentity = appIdentitiesByTauri.get(child);
      if (process.platform !== "win32" || !observedAppProcess || !appIdentity) {
        return false;
      }
      const current = queryWindowsProcesses(appIdentity.pid).find(
        (candidate) => Number(candidate.ProcessId) === appIdentity.pid,
      );
      return windowsProcessObservationCrashed(observedAppProcess, current);
    };
    const recoverFromTauri = async (error, { code, uncleanExit } = {}) => {
      if (
        terminalRecoveryStarted ||
        shuttingDown ||
        tauri !== child ||
        restartInProgress
      )
        return;
      terminalRecoveryStarted = true;
      recoveringTauri = child;
      rebuildGate.cancel();
      try {
        let outcome;
        const appIdentity = appIdentitiesByTauri.get(child);
        let terminalStackOverflow = isNativeStackOverflowStatus(code);
        const terminalNativeCrash = devTerminalNativeCrashOutcome({
          attemptId,
          code,
          buildFingerprint,
          buildInputsStable: stableBuildInputs(),
          appIdentity,
        });
        terminalStackOverflow ||= Boolean(terminalNativeCrash);
        if (terminalNativeCrash) {
          outcome = terminalNativeCrash;
        } else if (attemptId && appIdentity && uncleanExit && exitProbe) {
          // Allow the retained handle's receipt to drain without waiting for an
          // app/probe that stayed alive after the CLI wrapper exited.
          let timeout;
          const native = await Promise.race([
            exitProbe.outcome,
            new Promise((resolve) => {
              timeout = setTimeout(resolve, 500);
            }),
          ]).finally(() => clearTimeout(timeout));
          if (native?.nativeStatus) {
            terminalStackOverflow ||= isNativeStackOverflowStatus(
              native.nativeStatus,
            );
            outcome = {
              kind: "native-crash",
              buildFingerprint: readyFingerprint,
              artifactId,
              appPid: appIdentity.pid,
              processStartedAtTicks: appIdentity.processStartedAtTicks,
              ...native,
            };
          }
        } else if (
          attemptId &&
          !appIdentity &&
          devCargoCompileFailure(cargoStderrTail, code, appStarted)
        ) {
          outcome = {
            kind: "compile-failure",
            buildFingerprint: stableBuildInputs() ? buildFingerprint : null,
          };
        }
        if (shuttingDown || tauri !== child || restartInProgress) return;
        if (outcome) {
          const accepted = await exchangeDevBuildMessage(process, {
            type: "dev-build-outcome",
            attemptId,
            ...outcome,
          });
          if (!accepted && !shuttingDown) {
            // An acknowledged outcome may be durable and the ACK itself lost.
            // The parent decides from its ledger, never from a fallback wrapper code alone.
            console.error(
              "[dev watchdog] Build outcome acknowledgement unavailable.",
            );
          }
        }
        if (terminalStackOverflow) {
          writeDevLifecycleEvent("dev-stack-overflow-paused", {
            workerPid: process.pid,
            appPid: appIdentity?.pid ?? null,
            exitCode: code ?? null,
            nativeStatus: outcome?.nativeStatus ?? null,
          });
          await shutdown(0);
          return;
        }
        if (!shuttingDown && tauri === child && !restartInProgress)
          await shutdownWithError(error);
      } finally {
        exitProbe?.cancel();
      }
    };
    const recovery = createDevWorkerRecovery({
      isCurrent: () => !shuttingDown && !restartInProgress && tauri === child,
      readMarkerPresent: () =>
        readDevRunMarkerPresent(
          process.env,
          readFileSync,
          appIdentitiesByTauri.get(child),
        ),
      isRecoveryNeeded: (reason) =>
        shouldEscalateDevWorkerRecovery(reason) && backendProcessCrashed(),
      recover: (reason) => {
        void recoverFromTauri(
          new Error(
            `${reason}; handing recovery to the complete pnpm dev session watchdog.`,
          ),
          { uncleanExit: reason === "backend-process-crashed" },
        );
      },
    });
    tauriRecovery = recovery;
    const reconnectTimer = setInterval(() => {
      if (!shuttingDown && process.platform === "win32" && observedAppProcess) {
        try {
          const crashed = backendProcessCrashed();
          processQueryFailed = false;
          if (
            crashed &&
            readDevRunMarkerPresent(
              process.env,
              readFileSync,
              appIdentitiesByTauri.get(child),
            )
          ) {
            recovery.request("backend-process-crashed");
          }
        } catch {
          if (!processQueryFailed) {
            console.warn(
              "[dev-watchdog] Process observation unavailable; recovery remains fail-closed.",
            );
            processQueryFailed = true;
          }
        }
      }
    }, 5_000);
    reconnectTimer.unref();
    child.once("exit", () => {
      clearInterval(reconnectTimer);
      recovery.cancel();
    });

    const observeOutput = (chunk, destination) => {
      destination.write(chunk);
      if (destination === process.stdout) {
        packetReader.push(chunk);
      } else if (attemptId && !appStarted) {
        cargoStderrTail = `${cargoStderrTail}${chunk.toString()}`.slice(-8_192);
      }
      if (appStarted || tauri !== child) {
        return;
      }

      outputTail = `${outputTail}${chunk.toString()}`.slice(-4_096);
      if (isTauriAppStartedOutput(outputTail)) {
        appStarted = true;
        const followUpRebuildQueued = rebuildGate.markReady();
        if (followUpRebuildQueued) {
          console.log(
            "[dev] Backend changed during the build; one follow-up rebuild remains queued.",
          );
        }
      }
    };
    child.stdout.on("data", (chunk) => observeOutput(chunk, process.stdout));
    child.stderr.on("data", (chunk) => observeOutput(chunk, process.stderr));

    observeDevChildTermination(child, (code, signal) => {
      if (expectedTauriExits.consume(child)) {
        exitProbe?.cancel();
        return;
      }
      if (!shuttingDown && tauri === child) {
        const appIdentity = appIdentitiesByTauri.get(child);
        const uncleanExit = appIdentity
          ? readDevRunMarkerPresent(process.env, readFileSync, appIdentity)
          : isDevCrashMarker(readDevRunMarker(), sessionStartedAt);
        const outcome = devAutoRestartDecision({
          appStarted,
          exitCode: code,
          signal,
          uncleanExit,
          // The outer supervisor reads the persisted toggle at the restart
          // boundary. Here we only classify the worker's exit as clean/crashed.
          watchdogEnabled: true,
        });
        if (outcome.reason === "clean-exit" || outcome.reason === "signal") {
          void shutdown(0);
          return;
        }
        // The backend cannot write its own exit code after a native crash.
        recordUnexpectedTauriExit({
          code,
          signal,
          uncleanExit,
          appPid: appIdentity?.pid,
          workerPid: process.pid,
        });
        void recoverFromTauri(
          new Error(
            `Tauri backend exited unexpectedly (${signal ?? `code ${code}`}${uncleanExit ? "; crash marker remains" : ""}); handing recovery to the pnpm dev watchdog.`,
          ),
          { code, uncleanExit },
        );
      }
    });
  };

  const restartTauri = async (reason = "backend-edit") => {
    if (
      restartInProgress ||
      shuttingDown ||
      (recoveringTauri && recoveringTauri === tauri)
    ) {
      return;
    }
    restartInProgress = true;
    tauriRecovery?.cancel();
    nativeExitObserver?.cancel();
    const rebuildStartedAt = new Date().toISOString();
    const triggeringPaths = lastBackendEditPaths;
    const triggeringSummary = triggeringPaths.slice(0, 8).join(", ");
    const extraCount = triggeringPaths.length - 8;
    const previousTauri = tauri;
    try {
      rebuildGate.markBuilding();
      logBackendEvent(
        `Backend rebuild triggered at ${rebuildStartedAt}; reason=${reason}; last edit detected at ${lastBackendEditAt ?? "unknown"}; paths: ${triggeringSummary || "unknown"}${extraCount > 0 ? ` (+${extraCount} more)` : ""}.`,
      );
      if (previousTauri) {
        expectedTauriExits.mark(previousTauri);
      }
      await runPlannedDevCleanup(
        (options) =>
          stopProcessTree(previousTauri, windowsDevDescendants, {
            ...options,
            appIdentities: [appIdentitiesByTauri.get(previousTauri)].filter(
              Boolean,
            ),
          }),
        "development_backend_reload",
      );
      // Detach only after verified cleanup. Until then shutdown must retain
      // the handle so it can retry cleanup after an intermediate failure.
      if (tauri === previousTauri) {
        tauri = undefined;
      }
      if (!shuttingDown) {
        await startTauri();
      }
    } catch (error) {
      if (previousTauri) {
        expectedTauriExits.unmark(previousTauri);
      }
      await shutdownWithError(
        new Error(
          `Could not safely restart the Tauri backend: ${error.message}`,
        ),
      );
    } finally {
      restartInProgress = false;
    }
  };

  const rebuildGate = createBackendRebuildGate(
    delayMs,
    () => {
      void restartTauri();
    },
    changeBatcher.flush,
  );

  const shutdown = (exitCode = 0) => {
    if (shutdownPromise) {
      return shutdownPromise;
    }
    shuttingDown = true;
    tauriRecovery?.cancel();
    nativeExitObserver?.cancel();
    rebuildGate.cancel();
    closeBackendWatchers();
    process.exitCode = exitCode;
    const stopBackend = (options) =>
      stopProcessTree(tauri, windowsDevDescendants, {
        ...options,
        appIdentities: [appIdentitiesByTauri.get(tauri)].filter(Boolean),
      });
    const intentional = [0, 130, 143].includes(exitCode);
    shutdownPromise = Promise.allSettled([
      intentional
        ? runPlannedDevCleanup(stopBackend, "development_requested_exit")
        : stopBackend(),
      stopProcessTree(vite, windowsFrontendDescendants),
    ]).then((results) => {
      const failures = results
        .filter((result) => result.status === "rejected")
        .map((result) => result.reason?.message ?? String(result.reason));
      if (failures.length > 0) {
        process.exitCode = 1;
        console.error(`[dev] Shutdown failed: ${failures.join("; ")}`);
      }
      if (process.connected) process.disconnect();
    });
    return shutdownPromise;
  };

  const shutdownWithError = async (error) => {
    console.error(`[dev] ${error.message}`);
    await shutdown(1);
  };

  const readWorkerSession = () => {
    if (process.platform !== "win32") return undefined;
    const markerPath = devSessionPath();
    return markerPath
      ? JSON.parse(readFileSync(markerPath, "utf8"))
      : undefined;
  };
  const retireMonitors = () => {
    shuttingDown = true;
    tauriRecovery?.cancel();
    nativeExitObserver?.cancel();
    rebuildGate.cancel();
    closeBackendWatchers();
    process.exitCode = 143;
  };

  process.once("SIGINT", () => void shutdown(130));
  process.once("SIGTERM", () => void shutdown(143));
  if (process.connected) {
    process.on("message", (message) => {
      if (message?.type === "dev-shutdown")
        void shutdown(message.exitCode ?? 0);
      if (message?.type === "dev-handoff" && !shutdownPromise) {
        if (!verifiedWorkerIdentity) {
          try {
            verifiedWorkerIdentity = queryWindowsProcesses(process.pid).find(
              (candidate) => Number(candidate.ProcessId) === process.pid,
            );
          } catch {}
        }
        const wasRetired = shuttingDown;
        const retired = retireDevWorkerForManualHandoff({
          readSession: readWorkerSession,
          context: {
            workerPid: process.pid,
            supervisorPid,
            workerIdentity: verifiedWorkerIdentity,
          },
          isRetired: () => shuttingDown,
          retireMonitors,
          acknowledge: (ack) => {
            if (process.connected) process.send(ack, () => {});
          },
        });
        if (retired && !wasRetired)
          writeDevLifecycleEvent("dev-live-owner-handoff", {
            worker_pid: process.pid,
            stage: "monitors_retired",
          });
      }
    });
    process.once("disconnect", () => {
      void handleDevWorkerDisconnect({
        isStopping: () => shuttingDown,
        workerPid: process.pid,
        supervisorPid,
        verifiedWorkerIdentity,
        readSession: readWorkerSession,
        queryWorkerIdentity: () =>
          process.platform === "win32"
            ? queryWindowsProcesses(process.pid).find(
                (candidate) => Number(candidate.ProcessId) === process.pid,
              )
            : undefined,
        retireMonitors,
        shutdown,
      });
    });
  }
  vite.once("error", (error) => {
    if (!shuttingDown) {
      void shutdownWithError(
        new Error(`Could not start Vite: ${error.message}`),
      );
    }
  });
  vite.once("exit", (code) => {
    if (!shuttingDown) {
      void shutdownWithError(
        new Error(`Vite exited unexpectedly with code ${code}.`),
      );
    }
  });

  try {
    await waitForPort(frontendPort, vite);
    startBackendWatchers();
    await startTauri();
  } catch (error) {
    await shutdown(1);
    throw error;
  }
}

const isMainModule =
  process.argv[1] &&
  pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url;
if (isMainModule) {
  const cliArgs = normalizeCliArgs(process.argv.slice(2));
  const isWorker = cliArgs[0] === DEV_WORKER_FLAG;
  const isDetachedWatchdog = cliArgs[0] === DEV_WATCHDOG_FLAG;
  const task = isDetachedWatchdog
    ? runDetachedDevWatchdog(Number(cliArgs[1]))
    : isWorker
      ? runDevWorker(cliArgs.slice(1))
      : cliArgs.includes("--help") || cliArgs.includes("-h")
        ? runDevWorker(cliArgs)
        : runDevSupervisor(cliArgs);
  task.catch((error) => {
    console.error(`[dev] ${error.message}`);
    process.exitCode = 1;
  });
}
