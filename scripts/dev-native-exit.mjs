import { spawn } from "node:child_process";
import path from "node:path";
import { windowsJsonQueryCommand } from "./windows-json-query.mjs";

const MAX_PROBE_OUTPUT_BYTES = 1024;
const PROBE_START_TIMEOUT_MS = 5_000;

// Retaining the Process handle keeps exit evidence tied to the instance we
// verified, even if the PID is later reused. Stdin is also a lifetime channel.
const exitProbe = windowsJsonQueryCommand(`
$ErrorActionPreference = 'Stop'
$reader = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.UTF8Encoding]::new($false))
try {
  $proof = $reader.ReadLine() | ConvertFrom-Json
  $parentGone = $reader.ReadAsync([char[]]::new(1), 0, 1)
  $app = Get-Process -Id $proof.pid -ErrorAction Stop
  try {
    $null = $app.Handle
    $started = $app.StartTime.ToUniversalTime()
    $filetime = $started.ToFileTimeUtc().ToString([Globalization.CultureInfo]::InvariantCulture)
    if ($filetime -cne $proof.processStartedAtTicks -or $app.Path -ine $proof.executablePath -or $app.HasExited) { return }
    $ready = [pscustomobject]@{ kind='ready'; pid=$app.Id; processStartedAtTicks=$filetime }
    [Console]::Out.WriteLine(($ready | ConvertTo-Json -Compress))
    [Console]::Out.Flush()
    $appExited = $app.WaitForExitAsync([Threading.CancellationToken]::None)
    $null = [Threading.Tasks.Task]::WaitAny([Threading.Tasks.Task[]]@($appExited, $parentGone))
    if ($parentGone.IsCompleted -or -not $appExited.IsCompletedSuccessfully) { return }
    $status = [int64]$app.ExitCode -band 4294967295L
    $uptimeMs = [int64][Math]::Floor(($app.ExitTime.ToUniversalTime() - $started).TotalMilliseconds)
    $exit = [pscustomobject]@{ kind='exit'; nativeStatus=$status; uptimeMs=$uptimeMs }
    [Console]::Out.WriteLine(($exit | ConvertTo-Json -Compress))
    [Console]::Out.Flush()
  } finally { $app.Dispose() }
} finally { $reader.Dispose() }
`);

/** The caller supplies the app identity verified against the owned Tauri tree. */
export function observeDevNativeExit(
  appIdentity,
  {
    platform = process.platform,
    spawnProcess = spawn,
    startupTimeoutMs = PROBE_START_TIMEOUT_MS,
  } = {},
) {
  const { pid, executablePath, processStartedAtTicks } = appIdentity ?? {};
  const unavailable = () => ({ outcome: Promise.resolve(null), cancel() {} });
  if (
    platform !== "win32" ||
    !Number.isSafeInteger(pid) ||
    pid < 1 ||
    pid > 0xffff_ffff ||
    typeof executablePath !== "string" ||
    !path.win32.isAbsolute(executablePath) ||
    typeof processStartedAtTicks !== "string" ||
    !/^[1-9]\d{0,19}$/.test(processStartedAtTicks) ||
    BigInt(processStartedAtTicks) > 18446744073709551615n ||
    !Number.isSafeInteger(startupTimeoutMs) ||
    startupTimeoutMs < 1 ||
    startupTimeoutMs > 30_000
  ) {
    return unavailable();
  }

  let child;
  try {
    child = spawnProcess(
      "pwsh.exe",
      ["-NoProfile", "-NonInteractive", "-Command", exitProbe],
      { windowsHide: true, stdio: ["pipe", "pipe", "ignore"] },
    );
  } catch {
    return unavailable();
  }

  let resolveOutcome;
  const outcome = new Promise((resolve) => {
    resolveOutcome = resolve;
  });
  let settled = false;
  let ready = false;
  let receipt = null;
  let outputBytes = 0;
  let pending = "";
  const settle = (result) => {
    if (settled) return;
    settled = true;
    clearTimeout(startupTimer);
    child.stdin.destroy();
    resolveOutcome(result);
  };
  const cancel = () => {
    if (settled) return;
    settle(null);
    if (child.exitCode === null && child.signalCode === null) child.kill();
  };
  const startupTimer = setTimeout(cancel, startupTimeoutMs);
  child.on("error", cancel);
  child.stdin.on("error", cancel);
  child.stdout.on("error", cancel);
  child.stdout.on("data", (chunk) => {
    if (settled) return;
    outputBytes += chunk.length;
    if (outputBytes > MAX_PROBE_OUTPUT_BYTES) return cancel();
    const lines = (pending + chunk.toString("utf8")).split("\n");
    pending = lines.pop();
    for (const line of lines) {
      let packet;
      try {
        packet = JSON.parse(line);
      } catch {
        return cancel();
      }
      if (
        !ready &&
        packet?.kind === "ready" &&
        packet.pid === pid &&
        packet.processStartedAtTicks === processStartedAtTicks
      ) {
        ready = true;
        clearTimeout(startupTimer);
      } else if (
        ready &&
        receipt === null &&
        packet?.kind === "exit" &&
        Number.isInteger(packet.nativeStatus) &&
        packet.nativeStatus >= 0 &&
        packet.nativeStatus <= 0xffff_ffff &&
        Number.isSafeInteger(packet.uptimeMs) &&
        packet.uptimeMs >= 0
      ) {
        receipt = {
          nativeStatus: packet.nativeStatus,
          uptimeMs: packet.uptimeMs,
        };
      } else {
        return cancel();
      }
    }
  });
  child.once("close", (code, signal) => {
    settle(
      code === 0 && signal === null && pending.length === 0 ? receipt : null,
    );
  });
  child.stdin.write(
    `${JSON.stringify({ pid, executablePath, processStartedAtTicks })}\n`,
  );
  return { outcome, cancel };
}
