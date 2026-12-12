//! An offline config-load fixture for an exact installed Codex runtime.

use super::{CheckStatus, RuntimeCheck, RuntimeKind};
use crate::codex_config::{
    CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME as CATALOG_FILENAME,
    CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID as PROVIDER,
};
use serde_json::{json, Value};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const MODEL: &str = "ccswitch-compatibility-fixture";
const MARKER: &str = "CCSwitch synthetic configuration check.";
const STARTUP_LIMIT: Duration = Duration::from_secs(8);
const VERSION_LIMIT: Duration = Duration::from_secs(3);
const MAX_STDOUT: u64 = 256 * 1024;
const MAX_STDERR: u64 = 16 * 1024;

const INITIALIZE: &[u8] = br#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"ccswitch_config_check","title":"CCSwitch compatibility check","version":"1"},"capabilities":{"experimentalApi":true}}}
"#;
const READ_CONFIG: &[u8] = br#"{"method":"initialized"}
{"id":2,"method":"config/read","params":{"includeLayers":false}}
"#;

#[derive(Debug, PartialEq, Eq)]
enum Evidence {
    Accepted,
    Rejected,
    Unavailable,
    Timeout,
}

impl Evidence {
    fn disposition(self) -> (CheckStatus, Option<&'static str>) {
        match self {
            Self::Accepted => (CheckStatus::Passed, None),
            Self::Rejected => (CheckStatus::Failed, Some("config_rejected")),
            Self::Unavailable => (CheckStatus::Unavailable, Some("probe_unavailable")),
            Self::Timeout => (CheckStatus::Unavailable, Some("probe_timeout")),
        }
    }
}

pub(super) async fn probe(kind: RuntimeKind, executable: Option<PathBuf>) -> RuntimeCheck {
    let Some(executable) = executable else {
        return RuntimeCheck {
            kind,
            version: None,
            status: CheckStatus::NotConfigured,
            reason: None,
        };
    };
    let mut report = RuntimeCheck {
        kind,
        version: None,
        status: CheckStatus::Unavailable,
        reason: Some("probe_unavailable"),
    };
    if !executable.is_absolute() {
        return report;
    }
    #[cfg(windows)]
    if !executable
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return report;
    }
    let Ok(home) = tempfile::Builder::new()
        .prefix("ccsm-codex-check-")
        .tempdir()
    else {
        return report;
    };
    report.version = read_version(&executable, home.path()).await;
    if report.version.is_some() && write_fixture(home.path()).is_ok() {
        (report.status, report.reason) = check_config(&executable, home.path()).await.disposition();
    }
    report
}

fn write_fixture(home: &Path) -> io::Result<()> {
    let config = format!(
        r#"model = "{MODEL}"
model_provider = "{PROVIDER}"
model_catalog_json = "{CATALOG_FILENAME}"
developer_instructions = "{MARKER}"
check_for_update_on_startup = false
cli_auth_credentials_store = "file"
openai_base_url = "http://127.0.0.1:1/v1"
chatgpt_base_url = "http://127.0.0.1:1"

[analytics]
enabled = false

[features]
plugins = false

[desktop]
composerPlainTextMode = true

[model_providers.{PROVIDER}]
name = "CCSwitch compatibility fixture"
base_url = "http://127.0.0.1:1/v1"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
"#
    );
    std::fs::write(home.join("config.toml"), config)?;
    std::fs::write(home.join(CATALOG_FILENAME), fixture_catalog()?.to_string())
}

fn fixture_catalog() -> io::Result<Value> {
    let mut model: Value = serde_json::from_str(include_str!("../resources/gpt5_5_template.json"))?;
    let model = model
        .as_object_mut()
        .ok_or_else(|| io::Error::other("Codex catalog template must be an object"))?;
    model.insert("slug".into(), json!(MODEL));
    model.insert("display_name".into(), json!("Compatibility fixture"));
    model.insert("description".into(), json!("Synthetic catalog entry."));
    model.insert("base_instructions".into(), json!(MARKER));
    model.insert("supported_reasoning_levels".into(), json!([]));
    for field in [
        "default_reasoning_level",
        "model_messages",
        "availability_nux",
        "upgrade",
    ] {
        model.remove(field);
    }
    Ok(json!({ "models": [model] }))
}

fn isolated_command(executable: &Path, home: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .current_dir(home)
        .env_clear()
        .env("CODEX_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home)
        .env("LOCALAPPDATA", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_STATE_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CACHE_HOME", home)
        .env("TEMP", home)
        .env("TMP", home)
        .env("TMPDIR", home)
        .env("RUST_LOG", "off")
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.creation_flags(0x0800_0000);
    }
    command
}

async fn read_version(executable: &Path, home: &Path) -> Option<String> {
    let mut child = isolated_command(executable, home)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?.take(129);
    let mut output = Vec::new();
    let result = timeout(VERSION_LIMIT, async {
        stdout.read_to_end(&mut output).await?;
        child.wait().await
    })
    .await;
    if !result.is_ok_and(|result| result.is_ok_and(|status| status.success())) {
        reap_child(&mut child).await;
        return None;
    }
    decode_version(&output)
}

fn decode_version(output: &[u8]) -> Option<String> {
    if output.len() > 128 {
        return None;
    }
    let version = std::str::from_utf8(output)
        .ok()?
        .trim()
        .strip_prefix("codex-cli ")?;
    if version.len() > 64 {
        return None;
    }
    semver::Version::parse(version)
        .ok()
        .map(|version| version.to_string())
}

async fn check_config(executable: &Path, home: &Path) -> Evidence {
    let Ok(mut child) = isolated_command(executable, home)
        .args(["--strict-config", "app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return Evidence::Unavailable;
    };
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        reap_child(&mut child).await;
        return Evidence::Unavailable;
    };

    let mut stderr_bytes = Vec::new();
    let result = timeout(STARTUP_LIMIT, async {
        let capture_stderr = async {
            let _ = stderr.take(MAX_STDERR).read_to_end(&mut stderr_bytes).await;
        };
        let exchange = async {
            let evidence = exchange(stdin, stdout).await;
            // A complete reply is sufficient even if this version keeps running
            // after stdin closes.
            let _ = child.start_kill();
            evidence
        };
        let (evidence, ()) = tokio::join!(exchange, capture_stderr);
        let _ = child.wait().await;
        evidence
    })
    .await;
    let evidence = match result {
        Ok(evidence) => evidence,
        Err(_) => {
            reap_child(&mut child).await;
            Evidence::Timeout
        }
    };
    match evidence {
        Evidence::Unavailable | Evidence::Timeout if describes_config_rejection(&stderr_bytes) => {
            Evidence::Rejected
        }
        _ => evidence,
    }
}

async fn reap_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
}

async fn exchange(mut stdin: ChildStdin, stdout: ChildStdout) -> Evidence {
    let mut stdout = BufReader::new(stdout.take(MAX_STDOUT + 1));
    if stdin.write_all(INITIALIZE).await.is_err() {
        return Evidence::Unavailable;
    }
    let Some(initialize) = read_reply(&mut stdout, 1).await else {
        return Evidence::Unavailable;
    };
    if initialize.get("result").is_none() {
        return classify_config_reply(&initialize);
    }

    if stdin.write_all(READ_CONFIG).await.is_err() {
        return Evidence::Unavailable;
    }
    match read_reply(&mut stdout, 2).await {
        Some(reply) => classify_config_reply(&reply),
        None => Evidence::Unavailable,
    }
}

async fn read_reply(reader: &mut (impl tokio::io::AsyncBufRead + Unpin), id: u64) -> Option<Value> {
    let mut line = Vec::new();
    let mut total = 0_u64;
    loop {
        line.clear();
        let length = reader.read_until(b'\n', &mut line).await.ok()?;
        total += length as u64;
        if length == 0 || total > MAX_STDOUT {
            return None;
        }
        if let Ok(reply) = serde_json::from_slice::<Value>(&line) {
            if reply.get("id").and_then(Value::as_u64) == Some(id) {
                return Some(reply);
            }
        }
    }
}

fn classify_config_reply(reply: &Value) -> Evidence {
    if let Some(error) = reply.get("error") {
        if error.get("code").and_then(Value::as_i64) != Some(-32601)
            && error
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| describes_config_rejection(message.as_bytes()))
        {
            return Evidence::Rejected;
        }
        return Evidence::Unavailable;
    }
    let Some(config) = reply.pointer("/result/config") else {
        return Evidence::Unavailable;
    };
    // The effective-config response omits internal fields on some versions.
    // These public fields confirm it loaded the fixture rather than defaults.
    if config.get("model").and_then(Value::as_str) == Some(MODEL)
        && config.get("model_provider").and_then(Value::as_str) == Some(PROVIDER)
        && config.get("developer_instructions").and_then(Value::as_str) == Some(MARKER)
        && config
            .pointer("/desktop/composerPlainTextMode")
            .and_then(Value::as_bool)
            == Some(true)
    {
        Evidence::Accepted
    } else {
        Evidence::Unavailable
    }
}

fn describes_config_rejection(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    [
        "invalid config",
        "error loading config",
        "error loading configuration",
        "failed to load config",
        "failed to parse config",
        "failed to load model catalog",
        "failed to parse model catalog",
        "model_catalog_json path",
        "error parsing config",
        "error reading config",
        "unsupported wire_api",
        "unknown field",
        "missing field",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn native_probe_version_is_a_public_codex_semver() {
        assert_eq!(
            decode_version(b"codex-cli 0.176.0-alpha.28\r\n").as_deref(),
            Some("0.176.0-alpha.28"),
        );
        for bad in [
            b"/private/path".as_slice(),
            b"codex-cli 0.174.0\nsecret",
            b"codex-cli 0..174",
            b"codex-cli 0.174.0 /private/path",
            b"codex-cli 0.174.0.1",
        ] {
            assert_eq!(decode_version(bad), None);
        }
    }

    #[test]
    fn native_probe_requires_effective_config_from_the_fixture() {
        let mut reply = json!({
            "result": {
                "config": {
                    "model": MODEL,
                    "model_provider": PROVIDER,
                    "developer_instructions": MARKER,
                    "desktop": { "composerPlainTextMode": true }
                }
            }
        });
        assert_eq!(classify_config_reply(&reply), Evidence::Accepted);
        reply["result"]["config"]["model"] = json!("other-model");
        assert_eq!(classify_config_reply(&reply), Evidence::Unavailable);
        let rejected = json!({"error":{"code":-32602,"message":"Failed to load model catalog"}});
        assert_eq!(classify_config_reply(&rejected), Evidence::Rejected);
        let unsupported = json!({"error":{"code":-32601,"message":"Method not found"}});
        assert_eq!(classify_config_reply(&unsupported), Evidence::Unavailable);
    }

    #[test]
    fn native_probe_catalog_preserves_required_empty_reasoning_levels() {
        let catalog = fixture_catalog().unwrap();
        assert_eq!(catalog["models"][0]["slug"], MODEL);
        assert_eq!(
            catalog["models"][0]["supported_reasoning_levels"],
            json!([])
        );
        assert!(catalog["models"][0]
            .get("default_reasoning_level")
            .is_none());
        assert!(catalog["models"][0].get("model_messages").is_none());
    }

    #[test]
    fn native_probe_recognizes_catalog_rejection_before_json_rpc_starts() {
        for stderr in [
            "failed to parse model_catalog_json path fixture-models.json",
            "model_catalog_json path fixture-models.json must contain at least one model",
        ] {
            assert!(describes_config_rejection(stderr.as_bytes()), "{stderr}");
        }
        assert!(!describes_config_rejection(
            b"app-server executable unavailable"
        ));
    }

    #[test]
    fn native_probe_command_only_supplies_synthetic_home_and_os_basics() {
        let home = std::env::temp_dir().join("ccsm-synthetic-home-test");
        let bin = home.join("codex.exe");
        let command = isolated_command(&bin, &home);
        let command = command.as_std();
        assert_eq!(command.get_program(), OsStr::new(&bin));
        assert_eq!(command.get_current_dir(), Some(home.as_path()));
        for (key, value) in command.get_envs() {
            match key.to_str().unwrap() {
                "CODEX_HOME" | "HOME" | "USERPROFILE" | "APPDATA" | "LOCALAPPDATA"
                | "XDG_CONFIG_HOME" | "XDG_STATE_HOME" | "XDG_DATA_HOME" | "XDG_CACHE_HOME"
                | "TEMP" | "TMP" | "TMPDIR" => {
                    assert_eq!(value, Some(home.as_os_str()));
                }
                "RUST_LOG" => assert_eq!(value, Some(OsStr::new("off"))),
                "SystemRoot" | "WINDIR" => {}
                _ => panic!("Unexpected inherited fixture environment entry"),
            }
        }
    }
}
