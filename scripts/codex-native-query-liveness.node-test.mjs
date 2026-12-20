import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import test from "node:test";

const root = new URL("../", import.meta.url);
const read = (name) => readFileSync(fileURLToPath(new URL(name, root)), "utf8");
const desktop = read("src-tauri/src/codex_desktop.rs");
const guardian = read("src-tauri/src/codex_guardian.rs");
const commands = read("src-tauri/src/commands/proxy.rs");
const section = (source, start, end) => {
  const from = source.indexOf(start);
  assert.notEqual(from, -1, `missing section: ${start}`);
  const to = source.indexOf(end, from + start.length);
  assert.notEqual(to, -1, `missing section end: ${end}`);
  return source.slice(from, to);
};

test("native process queries allow at least the monitor's eight-second budget", () => {
  const timeout = desktop.match(
    /(?:(#\[cfg\([^\]]+\)\])\s*)?pub\(crate\) const CODEX_NATIVE_QUERY_TIMEOUT: Duration = Duration::from_secs\((\d+)\);/,
  );
  assert.ok(timeout, "native queries must share an explicit timeout");
  const [, platformGate, seconds] = timeout;
  assert.ok(Number(seconds) >= 8);
  if (platformGate) {
    assert.match(platformGate, /#\[cfg\(\s*any\(/);
    for (const platform of ["windows", "macos", "linux"]) {
      assert.ok(
        platformGate.includes(`target_os = "${platform}"`),
        `the native query timeout must be available on ${platform}`,
      );
    }
  }
});

test("native main-process and listener authorities use the existing bounded runner", () => {
  const main = section(
    desktop,
    "pub(crate) fn detect_running_codex_main_process()",
    "/// List only verified Codex Desktop shells.",
  );
  const listener = section(
    desktop,
    "fn run_windows_cdp_listener_query(",
    "fn codex_debug_endpoint_has_verified_desktop_listener(",
  );
  for (const source of [main, listener]) {
    assert.doesNotMatch(source, /\.output\(\)/);
    assert.match(source, /command_output_with_timeout/);
    assert.match(source, /CODEX_NATIVE_QUERY_TIMEOUT/);
  }
});

test("the shared native process snapshot cannot outlive the same child deadline", () => {
  const snapshot = section(
    commands,
    "pub(crate) fn query_codex_processes()",
    '#[cfg(not(target_os = "windows"))]',
  );
  assert.doesNotMatch(snapshot, /\.output\(\)/);
  assert.match(snapshot, /command_output_with_timeout/);
  assert.match(snapshot, /CODEX_NATIVE_QUERY_TIMEOUT/);
  assert.match(snapshot, /is_official_codex_desktop_shell/);
  assert.match(snapshot, /is_codex_app_server/);
});

test("async guardian and picker discovery await off-worker native checks", () => {
  const guardianCycle = section(
    guardian,
    "async fn run_guardian_cycle(",
    "fn picker_readiness_signature(",
  );
  assert.match(
    guardianCycle,
    /discover_guardian_desktop\(\s*cfg!\(target_os = "windows"\),\s*discover_codex_page_targets,\s*detect_running_codex_main_process_for_guardian,\s*\)\s*\.await/,
  );
  const unlock = section(
    desktop,
    "pub(crate) async fn unlock_codex_model_picker_with_launch_port(",
    "pub(crate) async fn verified_codex_desktop_debug_port(",
  );
  assert.match(unlock, /discover_codex_page_targets\(\)\.await/);
  assert.match(unlock, /detect_running_codex_desktop\(\)\.await\?/);
  const scheduling = section(
    desktop,
    "async fn run_codex_native_query<",
    "async fn read_cdp_targets(",
  );
  assert.match(
    scheduling,
    /tokio::task::spawn_blocking\(query\)\.await\.ok\(\)/,
  );
  const windowsSnapshot = section(
    desktop,
    "async fn read_windows_cdp_listener_snapshot(",
    "fn run_windows_cdp_listener_query(",
  );
  assert.match(
    windowsSnapshot,
    /run_codex_native_query\(crate::commands::query_codex_processes\)/,
  );
  assert.match(
    windowsSnapshot,
    /run_codex_native_query\(move \|\| run_windows_cdp_listener_query/,
  );
  const discovery = section(
    desktop,
    "async fn discover_cdp_targets_with_snapshots<",
    "#[cfg(test)]\nfn cdp_websocket_url_is_local",
  );
  assert.match(
    discovery,
    /verification\.verified_owners\(port, endpoint\)\.is_some\(\)/,
  );
  assert.match(discovery, /if !verify_listener\(endpoint\)\.await/);
  assert.match(
    discovery,
    /after_http\.verified_owners\(\*port, endpoint\)\.as_ref\(\) == Some\(&owners\)/,
  );
});

test("startup offloads the native launch recheck and executable discovery", () => {
  const startup = read("src-tauri/src/codex_startup.rs");
  const launch = section(
    startup,
    "impl CodexStartupOperations for SystemCodexStartupOperations",
    "pub(crate) async fn launch_after_startup_reconciliation",
  );
  assert.match(
    launch,
    /tokio::task::spawn_blocking\(\|\|\s*\{?\s*crate::codex_desktop::launch_codex_desktop_with_ccswitch\(true\)/,
  );
});

test("optional Desktop readiness waits in a separate task from startup maintenance", () => {
  const startup = section(
    read("src-tauri/src/lib.rs"),
    "refresh_automatic_timezone_before_codex_launch()",
    "// Periodic maintenance timer",
  );
  const launch = section(
    startup,
    "tauri::async_runtime::spawn(async move {",
    "\n                });",
  );
  assert.match(launch, /codex_startup_runtime_ready\.notified\(\)\.await/);
  assert.match(launch, /launch_after_startup_reconciliation\(/);
  const maintenance = startup.slice(startup.indexOf(launch) + launch.length);
  assert.match(maintenance, /auto_update_other_clis_on_startup\(/);
  assert.match(maintenance, /restore_after_startup\(/);
  assert.match(maintenance, /periodic_backup_if_needed\(/);
});

test("Unix listener and process-owner queries share a bounded budget", () => {
  const probe = section(
    desktop,
    "fn probe_unix_cdp_listener(debug_port:",
    "fn probe_unix_cdp_listener(_debug_port:",
  );
  assert.doesNotMatch(probe, /\.output\(\)|command_stdout_trimmed/);
  assert.match(probe, /Instant::now\(\) \+ CODEX_NATIVE_QUERY_TIMEOUT/);
  assert.match(probe, /cfg!\(target_os = "macos"\)\s*\{\s*"\/usr\/sbin\/lsof"/);
  assert.match(probe, /command_output_with_timeout\(\s*Command::new\(lsof\)/);
  assert.match(probe, /command_output_with_timeout\(\s*Command::new\("ps"\)/);
  assert.match(
    desktop,
    /run_codex_native_query\(move \|\| probe_unix_cdp_listener\(port\)\)/,
  );
});

test("non-Windows runtime diagnostics supply typed process rows", () => {
  const diagnostics = section(
    commands,
    "async fn codex_desktop_runtime_diagnostics(",
    "fn codex_diagnostic_connection(",
  );
  const fallback = section(
    diagnostics,
    '#[cfg(not(target_os = "windows"))]',
    "let discovery",
  );
  assert.match(fallback, /Vec::<CodexAppServerProcessDiagnostics>::new\(\)/);
});
