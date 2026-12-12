mod hooks;
mod scratch;
mod store;

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use serde_json::json;

use hooks::HookKind;

const MAX_HOOK_INPUT: u64 = 256 * 1024;
static CONFIG_WRITE: Mutex<()> = Mutex::new(());

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentActivityStatus {
    enabled: bool,
    hooks_configured: bool,
    window_hours: i64,
    scratch_command: Option<String>,
    #[serde(flatten)]
    activity: store::Activity,
}

fn hooks_path() -> PathBuf {
    crate::codex_config::get_codex_config_dir().join("hooks.json")
}

fn activity_path() -> Result<PathBuf, String> {
    // These short-lived handlers run without Tauri or its app-path store.
    let home = crate::config::get_home_dir();
    if !home.is_absolute() {
        return Err("The local agent activity directory is unavailable.".into());
    }
    Ok(home.join(".cc-switch").join("codex-agent-activity.db"))
}

fn executable_path() -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from) {
        if appimage.is_absolute() && appimage.is_file() {
            return Ok(appimage);
        }
    }
    std::env::current_exe()
}

fn current_status() -> Result<AgentActivityStatus, String> {
    let exe = executable_path().map_err(|error| error.to_string())?;
    let (enabled, hooks_configured) =
        hooks::configuration(&hooks_path(), &exe).map_err(|error| error.to_string())?;
    let activity = store::snapshot(&activity_path()?, chrono::Utc::now().timestamp())?;
    Ok(AgentActivityStatus {
        enabled,
        hooks_configured,
        window_hours: store::WINDOW_HOURS,
        scratch_command: hooks::scratch_command(&exe).ok(),
        activity,
    })
}

#[tauri::command]
pub(crate) async fn get_codex_agent_activity() -> Result<AgentActivityStatus, String> {
    crate::commands::run_command_blocking(current_status).await
}

#[tauri::command]
pub(crate) async fn set_codex_agent_activity_enabled(
    enabled: bool,
) -> Result<AgentActivityStatus, String> {
    crate::commands::run_command_blocking(move || {
        let _guard = CONFIG_WRITE
            .lock()
            .map_err(|_| "Could not lock the agent activity configuration.".to_string())?;
        let exe = executable_path().map_err(|error| error.to_string())?;
        hooks::configure(&hooks_path(), &exe, enabled).map_err(|error| error.to_string())?;
        current_status()
    })
    .await
}

fn record_hook() -> Result<(), String> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_HOOK_INPUT + 1)
        .read_to_end(&mut input)
        .map_err(|error| error.to_string())?;
    if input.len() as u64 > MAX_HOOK_INPUT {
        return Ok(());
    }
    let Some(event) = hooks::parse(&input) else {
        return Ok(());
    };
    let exe = executable_path().map_err(|error| error.to_string())?;
    if !hooks::configuration(&hooks_path(), &exe)
        .map_err(|error| error.to_string())?
        .1
    {
        return Ok(());
    }

    let receipt = store::record_hook(&activity_path()?, &event, chrono::Utc::now().timestamp());
    if let Some(output) = hook_guidance(event.kind, &exe) {
        println!("{output}");
    }
    receipt
}

fn hook_guidance(kind: HookKind, exe: &std::path::Path) -> Option<serde_json::Value> {
    let (event, message) = match kind {
        HookKind::Ready | HookKind::Started => {
            let command = hooks::scratch_command(exe).ok()?;
            let event = if kind == HookKind::Ready { "SessionStart" } else { "SubagentStart" };
            (event, format!(
                "Follow the repository's AGENTS.md and use fresh-context delegation unless the human requests inherited history. For a foreground diagnostic that needs scratch, use `{command} <executable> [args]` and set scratch outputs under CCSWITCH_SCRATCH_DIR. The helper removes the owned directory on exit. Report cleanup and side effects to the parent."
            ))
        }
        HookKind::HistoryFork => (
            "PreToolUse",
            "This spawn requests inherited history. Use a fresh bounded task packet unless the human asked for inherited history.".into(),
        ),
        HookKind::AppBuild => (
            "PreToolUse",
            "This command requests an app build or launch. Follow the repository instructions for user-owned builds and hand live verification back to the parent.".into(),
        ),
        HookKind::SharedCleanup => (
            "PreToolUse",
            "This command requests shared cleanup. Follow the task's cleanup authority and limit scratch removal to the exact directory owned by this run.".into(),
        ),
        HookKind::Stopped | HookKind::Spawn => return None,
    };
    let mut output =
        json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": message } });
    if event == "PreToolUse" {
        output["systemMessage"] = json!(message);
    }
    Some(output)
}

/// Headless commands share the installed binary and exit before Tauri setup.
/// The hook only reads stdin. The scratch helper requires an explicit command.
pub fn headless(mut args: impl Iterator<Item = OsString>) -> Option<i32> {
    match args.next()?.to_str()? {
        "--ccsm-agent-activity-hook" => Some(match record_hook() {
            Ok(()) => 0,
            Err(_) => {
                eprintln!("CCSwitchMulti could not record the agent activity event.");
                1
            }
        }),
        "--ccsm-agent-scratch" => {
            if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
                eprintln!("Expected --ccsm-agent-scratch -- <executable> [args].");
                return Some(2);
            }
            let Some(program) = args.next() else {
                eprintln!("Expected an executable after --ccsm-agent-scratch --.");
                return Some(2);
            };
            Some(scratch::run(activity_path(), program, args))
        }
        _ => None,
    }
}
