//! Live Codex Sub-Agent concurrency setting.
//!
//! The setting is intentionally kept in the user's Codex `config.toml` and
//! written through the existing format-preserving atomic writer. The legacy
//! `agents.max_threads` spelling is accepted while reading an old file and is
//! removed whenever this setting is written.

use serde::Serialize;

use crate::error::AppError;

pub const DEFAULT_MAX_CONCURRENT_THREADS: i64 = 2;
pub const MAX_CONCURRENT_THREADS: i64 = 6;
const CANONICAL_FIELD: &str = "max_concurrent_threads_per_session";
const LEGACY_FIELD: &str = "max_threads";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentConcurrency {
    pub effective: i64,
    pub configured: Option<i64>,
    pub defaulted: bool,
}

fn parse_config(config_text: &str) -> Result<toml_edit::DocumentMut, AppError> {
    if config_text.trim().is_empty() {
        Ok(toml_edit::DocumentMut::new())
    } else {
        config_text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| AppError::Message(format!("Invalid Codex config.toml: {error}")))
    }
}

fn configured_threads(agents: &toml_edit::Table) -> Option<i64> {
    agents
        .get(CANONICAL_FIELD)
        .and_then(toml_edit::Item::as_integer)
        .or_else(|| {
            agents
                .get(LEGACY_FIELD)
                .and_then(toml_edit::Item::as_integer)
        })
}

fn write_threads(agents: &mut toml_edit::Table, threads: i64) {
    agents.remove(LEGACY_FIELD);
    agents[CANONICAL_FIELD] = toml_edit::value(threads);
}

pub(crate) fn project_threads(agents: &mut toml_edit::Table, cap: Option<i64>) {
    let configured = configured_threads(agents);
    let current = configured.unwrap_or(DEFAULT_MAX_CONCURRENT_THREADS);
    let projected = cap.map_or(current, |limit| match configured {
        Some(value) if (1..=MAX_CONCURRENT_THREADS).contains(&value) => value,
        _ => current.min(limit),
    });
    write_threads(agents, projected);
}

pub fn read_config_text(config_text: &str) -> Result<CodexSubagentConcurrency, AppError> {
    let doc = parse_config(config_text)?;
    let configured = doc
        .get("agents")
        .and_then(toml_edit::Item::as_table)
        .and_then(configured_threads);
    let effective = configured.unwrap_or(DEFAULT_MAX_CONCURRENT_THREADS);
    Ok(CodexSubagentConcurrency {
        effective,
        configured,
        defaulted: configured.is_none(),
    })
}

pub fn set_config_text(config_text: &str, requested: i64) -> Result<String, AppError> {
    if !(1..=MAX_CONCURRENT_THREADS).contains(&requested) {
        return Err(AppError::Message(format!(
            "Sub-Agent concurrency must be between 1 and {MAX_CONCURRENT_THREADS}"
        )));
    }
    let mut doc = parse_config(config_text)?;
    if doc.get("agents").is_none() {
        doc["agents"] = toml_edit::table();
    }
    let agents = doc
        .get_mut("agents")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| AppError::Message("Codex agents must be a table".to_string()))?;
    write_threads(agents, requested);
    Ok(doc.to_string())
}

pub fn read_live() -> Result<CodexSubagentConcurrency, AppError> {
    read_config_text(&crate::codex_config::read_codex_config_text()?)
}

pub fn set_live(requested: i64) -> Result<CodexSubagentConcurrency, AppError> {
    let projected = set_config_text(&crate::codex_config::read_codex_config_text()?, requested)?;
    crate::codex_config::write_codex_live_config_atomic(Some(&projected))?;
    read_config_text(&projected)
}

#[tauri::command]
pub async fn get_codex_subagent_concurrency() -> Result<CodexSubagentConcurrency, String> {
    crate::commands::run_command_blocking(|| read_live().map_err(|error| error.to_string())).await
}

#[tauri::command]
pub async fn set_codex_subagent_concurrency(
    max_concurrent_threads: i64,
) -> Result<CodexSubagentConcurrency, String> {
    crate::commands::run_command_blocking(move || {
        set_live(max_concurrent_threads).map_err(|error| error.to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_setting_defaults_to_two() {
        let result = read_config_text("model = 'gpt-5'\n").unwrap();
        assert_eq!(result.effective, 2);
        assert!(result.defaulted);
        assert_eq!(result.configured, None);
    }

    #[test]
    fn legacy_alias_is_read_and_migrated_on_write() {
        let result = read_config_text("[agents]\nmax_threads = 4\n").unwrap();
        assert_eq!(result.effective, 4);
        let output = set_config_text("[agents]\nmax_threads = 4\n", 2).unwrap();
        assert!(!output.contains("max_threads"));
        assert!(output.contains("max_concurrent_threads_per_session = 2"));
    }

    #[test]
    fn two_is_valid() {
        let output = set_config_text("", 2).unwrap();
        assert!(output.contains("max_concurrent_threads_per_session = 2"));
    }

    #[test]
    fn values_above_cap_are_rejected() {
        let error = set_config_text("", 7).unwrap_err().to_string();
        assert!(error.contains("between 1 and 6"));
    }
}
