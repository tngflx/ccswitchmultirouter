import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { EventEmitter, once } from "node:events";
import { PassThrough } from "node:stream";
import test from "node:test";
import { observeDevNativeExit } from "./dev-native-exit.mjs";
import {
  runWindowsJsonQuery,
  windowsJsonQueryCommand,
} from "./windows-json-query.mjs";

const identity = {
  pid: 42,
  executablePath: "C:\\repo fixture\\target\\cc-switch.exe",
  processStartedAtTicks: "134050000000000001",
};
const ready = {
  kind: "ready",
  pid: identity.pid,
  processStartedAtTicks: identity.processStartedAtTicks,
};
const exit = { kind: "exit", nativeStatus: 0xc00000fd, uptimeMs: 651 };
const send = (stdout, packet) => stdout.write(`${JSON.stringify(packet)}\n`);

function makeProbe(options) {
  const child = Object.assign(new EventEmitter(), {
    stdin: new PassThrough(),
    stdout: new PassThrough(),
    exitCode: null,
    signalCode: null,
    killCount: 0,
    kill() {
      this.killCount++;
    },
  });
  const calls = [];
  const probe = observeDevNativeExit(identity, {
    platform: "win32",
    spawnProcess: (...args) => {
      calls.push(args);
      return child;
    },
    ...options,
  });
  return { ...probe, child, calls };
}

test("reports only a retained app receipt from a clean observer exit", async () => {
  const { child, calls, outcome } = makeProbe();
  const [[executable, args, options]] = calls;
  assert.equal(executable, "pwsh.exe");
  assert.equal(options.windowsHide, true);
  assert.deepEqual(options.stdio, ["pipe", "pipe", "ignore"]);
  assert.ok(args.every((arg) => !arg.includes(identity.executablePath)));
  assert.deepEqual(JSON.parse(child.stdin.read()), identity);
  const entry = `${JSON.stringify(ready)}\r\n`;
  child.stdout.write(entry.slice(0, 20));
  child.stdout.write(entry.slice(20));
  send(child.stdout, exit);
  child.emit("close", 0, null);
  assert.deepEqual(await outcome, {
    nativeStatus: exit.nativeStatus,
    uptimeMs: exit.uptimeMs,
  });
  assert.equal(child.killCount, 0);
  assert.ok(child.stdin.destroyed);
});

test("PID reuse at one FILETIME tick cannot validate native exit evidence", async () => {
  const { child, outcome } = makeProbe();
  send(child.stdout, {
    ...ready,
    processStartedAtTicks: "134050000000000002",
  });
  send(child.stdout, exit);
  child.emit("close", 0, null);
  assert.equal(await outcome, null);
  assert.equal(child.killCount, 1);
});

test("a wrapper status, missing proof, or incomplete observer output is unknown", async () => {
  for (const [packets, trailer, status] of [
    [[], "", 0xc00000fd],
    [[exit], "", 0],
    [[ready, exit], "", 1],
    [[ready], JSON.stringify(exit), 0],
    [[ready, { ...exit, uptimeMs: -1 }], "", 0],
    [[ready, exit, exit], "", 0],
    [[ready], "x".repeat(1024), 0],
  ]) {
    const { child, outcome } = makeProbe();
    for (const packet of packets) send(child.stdout, packet);
    if (trailer) child.stdout.write(trailer);
    child.emit("close", status, null);
    assert.equal(await outcome, null);
  }
});

test("cancellation, a failed helper launch, and startup timeout are bounded", async () => {
  const running = makeProbe();
  send(running.child.stdout, ready);
  running.cancel();
  running.cancel();
  assert.equal(await running.outcome, null);
  assert.equal(running.child.killCount, 1);
  assert.ok(running.child.stdin.destroyed);

  const failed = makeProbe();
  failed.child.emit("error", new Error("fixture failure"));
  assert.equal(await failed.outcome, null);

  const stalled = makeProbe({ startupTimeoutMs: 1 });
  assert.equal(await stalled.outcome, null);
  assert.equal(stalled.child.killCount, 1);
});

test("unsupported platforms or invalid identities never start an observer", async () => {
  let spawnAttempts = 0;
  const spawnProcess = () => {
    spawnAttempts++;
    throw new Error("Unexpected probe attempt");
  };
  for (const [proof, platform] of [
    [identity, "linux"],
    [null, "win32"],
    [{ ...identity, pid: -1 }, "win32"],
    [{ ...identity, executablePath: "cc-switch.exe" }, "win32"],
    [{ ...identity, processStartedAtTicks: 134050000000000001 }, "win32"],
  ]) {
    const { outcome, cancel } = observeDevNativeExit(proof, {
      platform,
      spawnProcess,
    });
    assert.equal(await outcome, null);
    cancel();
  }
  assert.equal(spawnAttempts, 0);
  const helperUnavailable = observeDevNativeExit(identity, {
    platform: "win32",
    spawnProcess: () => {
      throw new Error("fixture helper unavailable");
    },
  });
  assert.equal(await helperUnavailable.outcome, null);
});

test(
  "Windows reports the exit code of an exact disposable process instance",
  { skip: process.platform !== "win32", timeout: 15_000 },
  async (t) => {
    const fixture = spawn(
      process.execPath,
      ["-e", "process.stdin.once('data', () => process.exit(73));"],
      { windowsHide: true, stdio: ["pipe", "ignore", "ignore"] },
    );
    const fixtureClosed = once(fixture, "close");
    t.after(async () => {
      fixture.stdin.destroy();
      if (fixture.exitCode === null && fixture.signalCode === null)
        fixture.kill();
      await fixtureClosed;
    });
    const proof = JSON.parse(
      runWindowsJsonQuery(
        windowsJsonQueryCommand(`
$p = Get-Process -Id ${fixture.pid} -ErrorAction Stop
try {
  [pscustomobject]@{
    pid=$p.Id; executablePath=$p.Path
    processStartedAtTicks=$p.StartTime.ToUniversalTime().ToFileTimeUtc().ToString([Globalization.CultureInfo]::InvariantCulture)
  } | ConvertTo-Json -Compress
} finally { $p.Dispose() }
`),
        "disposable development exit identity",
        { timeoutMs: 5_000 },
      ),
    );
    const wrongProof = observeDevNativeExit({
      ...proof,
      processStartedAtTicks: String(BigInt(proof.processStartedAtTicks) + 1n),
    });
    t.after(() => wrongProof.cancel());
    assert.equal(await wrongProof.outcome, null);
    assert.equal(fixture.exitCode, null);

    const nativeExit = observeDevNativeExit(proof, {
      spawnProcess: (...args) => {
        const child = spawn(...args);
        child.stdout.once("data", () => fixture.stdin.end("exit"));
        return child;
      },
    });
    t.after(() => nativeExit.cancel());
    const result = await nativeExit.outcome;
    assert.equal(result?.nativeStatus, 73);
    assert.ok(result.uptimeMs > 0);
    assert.deepEqual(await fixtureClosed, [73, null]);
  },
);
