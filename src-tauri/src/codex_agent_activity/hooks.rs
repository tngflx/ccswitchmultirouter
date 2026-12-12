use crate::config::atomic_write;
use crate::error::AppError;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use std::io::ErrorKind;
use std::path::Path;
use std::{fmt, fs};

const HOOK_FLAG: &str = "--ccsm-agent-activity-hook";
const STATUS: &str = "CC Switch Multi agent activity";
const HOOKS: [(&str, Option<&str>); 4] = [
    ("SessionStart", None),
    ("SubagentStart", None),
    ("SubagentStop", None),
    (
        "PreToolUse",
        Some("^(spawn_agent|Agent|Bash|exec_command)$"),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HookKind {
    Ready,
    Started,
    Stopped,
    Spawn,
    HistoryFork,
    AppBuild,
    SharedCleanup,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct HookEvent {
    pub kind: HookKind,
    pub id: String,
    pub session: String,
    pub role: Option<String>,
}

fn shell_invocation(exe: &Path) -> Result<String, AppError> {
    let path = exe
        .to_str()
        .filter(|path| exe.is_absolute() && !path.chars().any(char::is_control))
        .ok_or_else(|| {
            AppError::Config("Agent activity requires an absolute UTF-8 executable path".into())
        })?;
    Ok(quote_shell_path(path, cfg!(windows)))
}

fn quote_shell_path(path: &str, powershell: bool) -> String {
    if powershell {
        // PowerShell also recognizes typographic single quotes as string delimiters.
        let mut invocation = String::from("& '");
        for character in path.chars() {
            invocation.push(character);
            if powershell_quote(character) {
                invocation.push(character);
            }
        }
        invocation.push('\'');
        invocation
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

fn powershell_quote(character: char) -> bool {
    matches!(
        character,
        '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}'
    )
}

pub(super) fn scratch_command(exe: &Path) -> Result<String, AppError> {
    Ok(format!(
        "{} --ccsm-agent-scratch --",
        shell_invocation(exe)?
    ))
}

fn handler(exe: &Path) -> Result<Value, AppError> {
    Ok(json!({
        "type": "command",
        "command": format!("{} {HOOK_FLAG}", shell_invocation(exe)?),
        "timeout": 5,
        "statusMessage": STATUS,
    }))
}

fn managed_handler(handler: &Value) -> bool {
    if handler.get("type").and_then(Value::as_str) != Some("command")
        || handler.get("statusMessage").and_then(Value::as_str) != Some(STATUS)
    {
        return false;
    }
    let Some(invocation) = handler
        .get("command")
        .and_then(Value::as_str)
        .and_then(|command| command.strip_suffix(" --ccsm-agent-activity-hook"))
    else {
        return false;
    };
    let powershell = cfg!(windows);
    let prefix = if powershell { "& '" } else { "'" };
    let Some(quoted_path) = invocation
        .strip_prefix(prefix)
        .and_then(|path| path.strip_suffix('\''))
    else {
        return false;
    };
    let path = if powershell {
        let mut path = String::new();
        let mut characters = quoted_path.chars();
        while let Some(character) = characters.next() {
            if powershell_quote(character) && characters.next() != Some(character) {
                return false;
            }
            path.push(character);
        }
        path
    } else {
        quoted_path.replace("'\\''", "'")
    };
    shell_invocation(Path::new(&path)).is_ok_and(|expected| expected == invocation)
}

fn read_config(path: &Path) -> Result<Option<Vec<u8>>, AppError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::io(path, error)),
    }
}

// Deserialize without letting a repeated member silently hide a user entry.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueJsonVisitor;

        impl<'de> Visitor<'de> for UniqueJsonVisitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON with unique object keys")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
                let mut object = Map::new();
                while let Some((key, UniqueJson(value))) = input.next_entry()? {
                    if object.insert(key, value).is_some() {
                        return Err(de::Error::custom("Duplicate key in Codex hooks.json"));
                    }
                }
                Ok(Value::Object(object))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
                let mut array = Vec::new();
                while let Some(UniqueJson(value)) = input.next_element()? {
                    array.push(value);
                }
                Ok(Value::Array(array))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
                Ok(Value::from(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
                Ok(Value::from(value))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
                Ok(Value::from(value))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
                Ok(Value::from(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
                Ok(Value::from(value))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
        }

        deserializer.deserialize_any(UniqueJsonVisitor).map(Self)
    }
}

fn read_document(path: &Path, bytes: Option<&[u8]>) -> Result<Map<String, Value>, AppError> {
    let Some(bytes) = bytes else {
        return Ok(Map::new());
    };
    // A Windows editor may add a UTF-8 BOM. Keep accepting the same document.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let UniqueJson(root) = serde_json::from_slice(bytes).map_err(|error| {
        AppError::Config(format!(
            "Invalid Codex hooks.json at line {}, column {} ({})",
            error.line(),
            error.column(),
            path.display()
        ))
    })?;
    let Value::Object(document) = root else {
        return Err(AppError::Config(
            "Codex hooks.json must contain an object".into(),
        ));
    };
    let invalid = || AppError::Config("Invalid matcher groups in Codex hooks.json".into());
    if let Some(hooks) = document.get("hooks") {
        for groups in hooks.as_object().ok_or_else(invalid)?.values() {
            for group in groups.as_array().ok_or_else(invalid)? {
                let group = group.as_object().ok_or_else(invalid)?;
                if group
                    .get("matcher")
                    .is_some_and(|matcher| !matcher.is_null() && !matcher.is_string())
                {
                    return Err(invalid());
                }
                let handlers = group
                    .get("hooks")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?;
                if handlers.iter().any(|handler| {
                    let kind = handler.get("type").and_then(Value::as_str);
                    kind.is_none_or(str::is_empty)
                        || (kind == Some("command")
                            && handler.get("command").and_then(Value::as_str).is_none())
                }) {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(document)
}

fn current_group(group: &Value, matcher: Option<&str>, handler: &Value) -> bool {
    group.get("matcher").and_then(Value::as_str) == matcher
        && group["hooks"]
            .as_array()
            .is_some_and(|handlers| handlers.contains(handler))
}

fn registration(document: &Map<String, Value>, handler: &Value) -> (usize, bool) {
    let Some(hooks) = document.get("hooks").and_then(Value::as_object) else {
        return (0, false);
    };
    let managed = hooks
        .values()
        .flat_map(|groups| groups.as_array().into_iter().flatten())
        .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
        .filter(|handler| managed_handler(handler))
        .count();
    let current = HOOKS.iter().all(|(event, matcher)| {
        hooks
            .get(*event)
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups
                    .iter()
                    .any(|group| current_group(group, *matcher, handler))
            })
    });
    (managed, current)
}

pub(super) fn configuration(path: &Path, exe: &Path) -> Result<(bool, bool), AppError> {
    let bytes = read_config(path)?;
    let document = read_document(path, bytes.as_deref())?;
    let (managed, current) = registration(&document, &handler(exe)?);
    Ok((managed != 0, current))
}

pub(super) fn configure(path: &Path, exe: &Path, enabled: bool) -> Result<(), AppError> {
    // Resolve a user-created symlink before atomic replacement so the link survives.
    let resolved;
    let path = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => {
            resolved = fs::canonicalize(path).map_err(|error| AppError::io(path, error))?;
            resolved.as_path()
        }
        Ok(_) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => path,
        Err(error) => return Err(AppError::io(path, error)),
    };
    let original = read_config(path)?;
    let mut document = read_document(path, original.as_deref())?;
    let handler = handler(exe)?;
    let (managed, current) = registration(&document, &handler);
    if (enabled && current && managed == HOOKS.len()) || (!enabled && managed == 0) {
        return Ok(());
    }

    let events = document
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("validated event map");
    events.retain(|_, groups| {
        let groups = groups.as_array_mut().expect("validated matcher groups");
        let previous_count = groups.len();
        groups.retain_mut(|group| {
            let handlers = group["hooks"].as_array_mut().expect("validated handlers");
            let previous_count = handlers.len();
            handlers.retain(|handler| !managed_handler(handler));
            !handlers.is_empty()
                || previous_count == 0
                || group.as_object().is_some_and(|group| {
                    group
                        .keys()
                        .any(|key| !matches!(key.as_str(), "hooks" | "matcher"))
                })
        });
        !groups.is_empty() || previous_count == 0
    });
    if enabled {
        for (event, matcher) in HOOKS {
            let mut group = json!({ "hooks": [&handler] });
            if let Some(matcher) = matcher {
                group["matcher"] = json!(matcher);
            }
            events
                .entry(event)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("validated matcher groups")
                .push(group);
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&document)
        .map_err(|source| AppError::JsonSerialize { source })?;
    bytes.push(b'\n');
    if read_config(path)? != original {
        return Err(AppError::Conflict(
            "Codex hooks.json changed during the update".into(),
        ));
    }
    atomic_write(path, &bytes)
}

pub(super) fn parse(input: &[u8]) -> Option<HookEvent> {
    let input: Value = serde_json::from_slice(input).ok()?;
    let session = identifier(input.get("session_id")?, 128)?;
    let (kind, id, role) = match input.get("hook_event_name")?.as_str()? {
        "SessionStart" => (HookKind::Ready, session, None),
        "SubagentStart" | "SubagentStop" => {
            let kind = if input["hook_event_name"] == "SubagentStart" {
                HookKind::Started
            } else {
                HookKind::Stopped
            };
            let id = identifier(input.get("agent_id")?, 128)?;
            let role = input
                .get("agent_type")
                .and_then(|value| identifier(value, 64));
            (kind, id, role)
        }
        "PreToolUse" => {
            let id = identifier(input.get("tool_use_id")?, 128)?;
            let tool_input = input.get("tool_input")?.as_object()?;
            let kind = match input.get("tool_name")?.as_str()? {
                "spawn_agent" | "Agent" => {
                    let fork_turns = tool_input.get("fork_turns");
                    if matches!(fork_turns, Some(Value::Bool(true)))
                        || fork_turns.and_then(Value::as_str) == Some("all")
                        || tool_input.get("fork_context").and_then(Value::as_bool) == Some(true)
                    {
                        HookKind::HistoryFork
                    } else {
                        HookKind::Spawn
                    }
                }
                "Bash" | "exec_command" => {
                    let command = tool_input.get("command")?.as_str()?;
                    let cwd = input.get("cwd").and_then(Value::as_str);
                    classify_command(command, cwd)?
                }
                _ => return None,
            };
            (kind, id, None)
        }
        _ => return None,
    };
    Some(HookEvent {
        kind,
        id: id.into(),
        session: session.into(),
        role: role.map(str::to_owned),
    })
}

fn identifier(value: &Value, max_length: usize) -> Option<&str> {
    let value = value.as_str()?;
    let mut bytes = value.bytes();
    (value.len() <= max_length
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')))
    .then_some(value)
}

fn classify_command(command: &str, cwd: Option<&str>) -> Option<HookKind> {
    // Recognize straightforward literal invocations. Never interpret shell syntax.
    let command = command.trim_matches([' ', '\t']);
    if command.len() > 4096
        || command.bytes().any(|byte| {
            (byte.is_ascii_control() && byte != b'\t') || b";&|<>`$#()\"'".contains(&byte)
        })
    {
        return None;
    }
    let words: Vec<_> = command.split_ascii_whitespace().collect();
    if words
        .iter()
        .any(|word| matches!(*word, "--help" | "-h" | "--version" | "-V" | "--dry-run"))
    {
        return None;
    }
    if matches!(
        words.as_slice(),
        [
            "docker" | "docker.exe",
            "system" | "container" | "image" | "volume" | "network" | "builder" | "buildx",
            "prune",
            ..
        ] | ["pnpm" | "pnpm.cmd", "store", "prune", ..]
            | ["npm" | "npm.cmd", "cache", "clean", ..]
            | [
                "go",
                "clean",
                "-cache" | "-modcache" | "-testcache" | "-fuzzcache",
                ..
            ]
    ) {
        return Some(HookKind::SharedCleanup);
    }
    let build = match words.as_slice() {
        ["pnpm" | "pnpm.cmd", "tauri", "build" | "dev", ..]
        | ["pnpm" | "pnpm.cmd", "run", "tauri", "build" | "dev", ..]
        | ["node" | "node.exe", "scripts/local-build-pipeline.mjs"
        | "scripts/build-renderer.mjs"
        | "scripts/dev-tauri-delayed.mjs"
        | "scripts/local-release-pipeline.mjs"
        | "scripts/export-latest-ccswitchmulti.mjs", ..] => true,
        ["pnpm" | "pnpm.cmd", "run", script, ..] | ["pnpm" | "pnpm.cmd", script, ..] => matches!(
            *script,
            "build"
                | "build:renderer"
                | "dev"
                | "dev:renderer"
                | "dev:delayed"
                | "dev:immediate"
                | "release:local"
                | "release:local:skip-build"
                | "release:export"
        ),
        _ => false,
    };
    (build && cwd.is_some_and(in_app_checkout)).then_some(HookKind::AppBuild)
}

fn in_app_checkout(cwd: &str) -> bool {
    let cwd = Path::new(cwd);
    if !cwd.is_absolute() {
        return false;
    }
    cwd.ancestors().take(12).any(|directory| {
        if !directory.join("src-tauri/Cargo.toml").is_file() {
            return false;
        }
        let package = directory.join("package.json");
        if !fs::metadata(&package)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() < 65536)
        {
            return false;
        }
        fs::read(package)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|package| package["name"] == "cc-switch-multi")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(value: Value) -> Option<HookEvent> {
        parse(&serde_json::to_vec(&value).unwrap())
    }

    fn exe(file: &str) -> std::path::PathBuf {
        if cfg!(windows) {
            Path::new(r"C:\Sample 'app'").join(file)
        } else {
            Path::new("/sample 'app'").join(file)
        }
    }

    #[test]
    fn shell_quoting_keeps_metacharacters_inside_the_literal_path() {
        assert_eq!(
            quote_shell_path(r"C:\Apps & Co\O'Brien’s $app.exe", true),
            r"& 'C:\Apps & Co\O''Brien’’s $app.exe'"
        );
        assert_eq!(
            quote_shell_path("/Apps & Co/O'Brien’s $app", false),
            "'/Apps & Co/O'\\''Brien’s $app'"
        );
        assert!(scratch_command(Path::new("relative.exe")).is_err());
        assert!(scratch_command(&exe("cc-switch.exe"))
            .unwrap()
            .ends_with(" --ccsm-agent-scratch --"));
    }

    #[test]
    fn config_installs_refreshes_and_removes_only_managed_handlers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_exe = exe("old-installed.exe");
        let new_exe = exe("installed.exe");
        let user_document = json!({
            "description": "Local hooks",
            "customMetadata": { "selected": true },
            "hooks": {
                "SessionStart": [{
                    "matcher": "startup",
                    "hooks": [{ "type": "command", "command": "echo custom session" }]
                }],
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": "echo --ccsm-agent-activity-hook",
                        "statusMessage": STATUS
                    }]
                }],
                "Stop": []
            }
        });
        fs::write(&path, serde_json::to_vec(&user_document).unwrap()).unwrap();
        assert_eq!(configuration(&path, &old_exe).unwrap(), (false, false));
        configure(&path, &old_exe, true).unwrap();
        let installed = fs::read(&path).unwrap();
        configure(&path, &old_exe, true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), installed);
        assert_eq!(configuration(&path, &old_exe).unwrap(), (true, true));
        assert_eq!(configuration(&path, &new_exe).unwrap(), (true, false));
        configure(&path, &new_exe, true).unwrap();
        assert_eq!(configuration(&path, &new_exe).unwrap(), (true, true));
        assert_eq!(configuration(&path, &old_exe).unwrap(), (true, false));
        configure(&path, &new_exe, false).unwrap();
        assert_eq!(configuration(&path, &new_exe).unwrap(), (false, false));
        let remaining: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(remaining, user_document);
    }

    #[test]
    fn malformed_matcher_groups_leave_the_existing_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let exe = exe("installed.exe");
        for input in [
            "{",
            r#"{"hooks":{"SessionStart":[{"hooks":42}]}}"#,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command"}]}]}}"#,
            r#"{"hooks":{"SessionStart":[],"SessionStart":[]}}"#,
        ] {
            fs::write(&path, input).unwrap();
            assert!(configure(&path, &exe, true).is_err());
            assert!(configure(&path, &exe, false).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), input);
        }
    }

    #[test]
    fn lifecycle_events_use_only_validated_protocol_ids_and_roles() {
        let start = event(json!({
            "hook_event_name": "SubagentStart",
            "session_id": "thread-parent",
            "agent_id": "thread-child",
            "agent_type": "reviewer.v2",
            "cwd": "/workspace/example",
            "transcript_path": "/workspace/example/rollout.jsonl"
        }));
        assert_eq!(
            start,
            Some(HookEvent {
                kind: HookKind::Started,
                id: "thread-child".into(),
                session: "thread-parent".into(),
                role: Some("reviewer.v2".into()),
            })
        );
        let stop = event(json!({
            "hook_event_name": "SubagentStop",
            "session_id": "thread-parent",
            "agent_id": "thread-child",
            "agent_type": "../workspace/example"
        }))
        .unwrap();
        assert_eq!(stop.kind, HookKind::Stopped);
        assert_eq!(stop.role, None);
        assert!(event(json!({
            "hook_event_name": "SessionStart",
            "session_id": "https://example.invalid/path"
        }))
        .is_none());
        assert!(event(json!({
            "hook_event_name": "SessionStart",
            "session_id": "a".repeat(129)
        }))
        .is_none());
        let ready = event(json!({
            "hook_event_name": "SessionStart",
            "session_id": "thread-parent"
        }))
        .unwrap();
        assert_eq!(ready.kind, HookKind::Ready);
        assert_eq!(ready.id, ready.session);
    }

    #[test]
    fn pre_tool_events_distinguish_history_fork_requests_and_ignore_prompts() {
        for (arguments, expected) in [
            (json!({ "fork_turns": "all" }), HookKind::HistoryFork),
            (json!({ "fork_context": true }), HookKind::HistoryFork),
            (json!({ "fork_turns": true }), HookKind::HistoryFork),
            (
                json!({ "fork_turns": "none", "fork_context": false }),
                HookKind::Spawn,
            ),
            (
                json!({ "message": "fork_context true", "fork_turns": "true" }),
                HookKind::Spawn,
            ),
        ] {
            let result = event(json!({
                "hook_event_name": "PreToolUse",
                "session_id": "thread-caller",
                "tool_name": "spawn_agent",
                "tool_use_id": "call_42",
                "tool_input": arguments
            }))
            .unwrap();
            assert_eq!(
                result,
                HookEvent {
                    kind: expected,
                    id: "call_42".into(),
                    session: "thread-caller".into(),
                    role: None,
                }
            );
        }
    }

    #[test]
    fn shell_signals_require_literal_commands_and_scope_builds_to_this_app() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let tauri = root.join("src-tauri");
        fs::create_dir(&tauri).unwrap();
        fs::write(tauri.join("Cargo.toml"), "").unwrap();
        fs::write(root.join("package.json"), r#"{"name":"cc-switch-multi"}"#).unwrap();
        let cwd = tauri.to_str();
        for command in [
            "pnpm build",
            "pnpm run build:renderer",
            "pnpm.cmd tauri dev",
            "pnpm release:export",
        ] {
            assert_eq!(classify_command(command, cwd), Some(HookKind::AppBuild));
            assert_eq!(classify_command(command, None), None);
        }
        for command in [
            "docker system prune -f",
            "pnpm store prune",
            "npm cache clean --force",
            "go clean -cache",
        ] {
            assert_eq!(
                classify_command(command, None),
                Some(HookKind::SharedCleanup)
            );
        }
        for command in [
            "echo 'pnpm build'",
            "pnpm build && echo done",
            "pnpm build --help",
            "npm cache verify",
            "docker system df",
            "cargo test",
            "pnpm typecheck",
        ] {
            assert_eq!(classify_command(command, cwd), None);
        }
        let bash = event(json!({
            "hook_event_name": "PreToolUse",
            "session_id": "thread-caller",
            "tool_name": "Bash",
            "tool_use_id": "call_42",
            "cwd": cwd,
            "tool_input": { "command": "pnpm build" }
        }))
        .unwrap();
        assert_eq!(bash.kind, HookKind::AppBuild);
    }
}
