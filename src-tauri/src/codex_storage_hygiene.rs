//! Opt-in Codex storage hygiene exposed in the cockpit.
//!
//! The canonical preference lives in `~/.cc-switch/settings.json` through
//! `AppSettings::codex_storage_hygiene`. Enabling it writes a bounded,
//! format-preserving policy into Codex `config.toml` using the existing atomic
//! live-config writer. This module never deletes user data.

use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::codex_subagent_concurrency::{self, DEFAULT_MAX_CONCURRENT_THREADS};
use crate::error::AppError;

const HYGIENE_BEGIN: &str = "[CCSWITCHMULTI_STORAGE_HYGIENE_BEGIN]";
const HYGIENE_END: &str = "[CCSWITCHMULTI_STORAGE_HYGIENE_END]";
// Older CCSwitchMulti projections used these markers before the Cockpit
// preference was persisted. Treat a complete legacy block as the same active
// policy and remove it when the user turns the option off.
const LEGACY_HYGIENE_BEGIN: &str = "[CLEANUP_AND_STORAGE_POLICY_BEGIN]";
const LEGACY_HYGIENE_END: &str = "[CLEANUP_AND_STORAGE_POLICY_END]";

// Attributed to the bounded cache cleanup performed before this option
// existed. Seeding the baseline keeps that reclaimed space visible instead of
// resetting the metric to zero when the option is first enabled.
const LEGACY_RECLAIMED_BYTES: u64 = 94 * 1024 * 1024 * 1024;

const AGENTS_BEGIN: &str = "<!-- CCSWITCHMULTI_STORAGE_HYGIENE_BEGIN -->";
const AGENTS_END: &str = "<!-- CCSWITCHMULTI_STORAGE_HYGIENE_END -->";
const AGENTS_SECTION: &str = "## Storage hygiene\n\n- Put intermediates, fixtures, verification logs and temporary exports in one unique directory under `%TEMP%` per run; set output paths explicitly and remove that exact directory on success or failure.\n- Never run broad Temp sweeps, wildcard deletes, Docker prune, or package-cache purges. Cleanup authority covers only scratch this run created.\n- When spawning a Sub-Agent, use `fork_turns=none` (Multi-Agent V2) or `fork_context=false` (V1) unless the human user explicitly asked to inherit full parent history; pass a small bounded task packet instead of a full-history fork.\n- Report the scratch path and whether it was removed in the final summary.";

const POLICY: &str = "Storage hygiene applies to the main agent and every Sub-Agent. Delegation never grants authority to delete shared resources, project files, Codex sessions, logs, databases, caches, or another agent's work. Cleanup is limited to scratch this run created: put intermediates, fixtures, verification logs and temporary exports in one unique directory under %TEMP%; set output paths explicitly; remove that exact resolved directory on success or failure before reporting completion. Never run broad Temp sweeps, wildcard deletes, docker prune, or cache purges. When spawning any Sub-Agent, use fork_turns=none on Multi-Agent V2 or fork_context=false on V1 unless the human user explicitly asked to inherit full parent history; pass a small bounded task packet instead of a full-history fork. Report the scratch path and whether it was removed in the final summary.";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageHygieneStatus {
    pub enabled: bool,
    pub sessions_bytes: u64,
    pub archived_bytes: u64,
    pub databases_bytes: u64,
    pub visualizations_bytes: u64,
    pub caches_bytes: u64,
    pub total_bytes: u64,
    pub baseline_bytes: Option<u64>,
    pub saved_bytes: u64,
    pub growth_bytes: u64,
    pub agent_threads: Option<i64>,
    pub policy_applied: bool,
    pub available: bool,
}

fn strip_one_hygiene_block(text: &str) -> Option<String> {
    let (start, begin_marker, end_marker) = [
        (HYGIENE_BEGIN, HYGIENE_END),
        (LEGACY_HYGIENE_BEGIN, LEGACY_HYGIENE_END),
    ]
    .into_iter()
    .filter_map(|(begin, end)| {
        let start = text.find(begin)?;
        text[start + begin.len()..]
            .find(end)
            .map(|_| (start, begin, end))
    })
    .min_by_key(|(start, _, _)| *start)?;
    let after_begin = start + begin_marker.len();
    let relative_end = text[after_begin..].find(end_marker)?;
    let end = after_begin + relative_end + end_marker.len();
    let mut kept = String::with_capacity(text.len());
    kept.push_str(&text[..start]);
    kept.push_str(&text[end..]);
    Some(kept.trim().to_string())
}

fn strip_hygiene_block(text: &str) -> String {
    let mut current = text.trim().to_string();
    while let Some(next) = strip_one_hygiene_block(&current) {
        current = next;
    }
    current
}

fn has_hygiene_policy(text: &str) -> bool {
    [
        (HYGIENE_BEGIN, HYGIENE_END),
        (LEGACY_HYGIENE_BEGIN, LEGACY_HYGIENE_END),
    ]
    .into_iter()
    .any(|(begin, end)| {
        text.find(begin)
            .and_then(|start| text[start + begin.len()..].find(end))
            .is_some()
    })
}

fn strip_agents_block(text: &str) -> String {
    let mut current = text.trim().to_string();
    while let Some(start) = current.find(AGENTS_BEGIN) {
        let after = start + AGENTS_BEGIN.len();
        let Some(relative_end) = current[after..].find(AGENTS_END) else {
            break;
        };
        let end = after + relative_end + AGENTS_END.len();
        let mut kept = String::with_capacity(current.len());
        kept.push_str(&current[..start]);
        kept.push_str(&current[end..]);
        current = kept.trim().to_string();
    }
    current
}

/// Project the user-global Codex `AGENTS.md`. `None` means the file has no
/// remaining owner content and should be removed.
pub fn project_agents_md(existing: &str, enabled: bool) -> Option<String> {
    let user = strip_agents_block(existing);
    if !enabled {
        return (!user.is_empty()).then(|| format!("{user}\n"));
    }
    // An earlier version wrote the heading without markers. Preserve that
    // file verbatim because the heading can belong to user-authored guidance.
    let projected = if user.is_empty() {
        format!("{AGENTS_BEGIN}\n{AGENTS_SECTION}\n{AGENTS_END}\n")
    } else {
        format!("{user}\n\n{AGENTS_BEGIN}\n{AGENTS_SECTION}\n{AGENTS_END}\n")
    };
    Some(projected)
}

fn read_optional_text(path: &Path) -> Result<Option<String>, AppError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::io(path, error)),
    }
}

fn apply_hygiene_files(enabled: bool) -> Result<(), AppError> {
    let config_path = crate::codex_config::get_codex_config_path();
    let agents_path = config_path.with_file_name("AGENTS.md");
    // Finish both reads and projections before changing either user file.
    let config = read_optional_text(&config_path)?.unwrap_or_default();
    let existing = read_optional_text(&agents_path)?;
    let projected = project_config_text(&config, enabled)?;
    let agents = project_agents_md(existing.as_deref().unwrap_or_default(), enabled);

    crate::codex_config::write_codex_live_config_atomic(Some(&projected))?;
    match agents {
        Some(text) => fs::write(&agents_path, text).map_err(|error| {
            AppError::Message(format!("Failed to write Codex AGENTS.md: {error}"))
        }),
        None if existing.is_some() => fs::remove_file(&agents_path).map_err(|error| {
            AppError::Message(format!("Failed to remove Codex AGENTS.md: {error}"))
        }),
        None => Ok(()),
    }
}

/// Format-preserving, pure projection of the Codex config for this option.
pub fn project_config_text(config_text: &str, enabled: bool) -> Result<String, AppError> {
    let mut doc = if config_text.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        config_text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| AppError::Message(format!("Invalid Codex config.toml: {error}")))?
    };

    let existing = match doc.get("developer_instructions") {
        Some(item) => item.as_str().ok_or_else(|| {
            AppError::Message(
                "Invalid Codex config.toml: developer_instructions must be a string".to_string(),
            )
        })?,
        None => "",
    };
    let user_instructions = strip_hygiene_block(existing);
    let projected = if enabled {
        if user_instructions.is_empty() {
            format!("{HYGIENE_BEGIN}\n{POLICY}\n{HYGIENE_END}")
        } else {
            format!("{user_instructions}\n\n{HYGIENE_BEGIN}\n{POLICY}\n{HYGIENE_END}")
        }
    } else {
        user_instructions
    };

    if doc.get("agents").is_none() {
        doc["agents"] = toml_edit::table();
    }
    if let Some(agents) = doc.get_mut("agents").and_then(|item| item.as_table_mut()) {
        let cap = enabled.then_some(DEFAULT_MAX_CONCURRENT_THREADS);
        codex_subagent_concurrency::project_threads(agents, cap);
    }

    if projected.is_empty() {
        doc.as_table_mut().remove("developer_instructions");
    } else {
        let encoded = serde_json::to_string(&projected).map_err(|error| {
            AppError::Message(format!("Failed to encode instructions: {error}"))
        })?;
        let value = encoded.parse::<toml_edit::Value>().map_err(|error| {
            AppError::Message(format!("Failed to encode instructions: {error}"))
        })?;
        doc.as_table_mut().remove("developer_instructions");
        doc["developer_instructions"] = toml_edit::Item::Value(value);
    }
    Ok(doc.to_string())
}

fn directory_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return total;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            total = total.saturating_add(directory_bytes(&path));
        } else if kind.is_file() {
            if let Ok(metadata) = entry.metadata() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

fn collect_bytes(paths: &[&Path]) -> u64 {
    paths
        .iter()
        .map(|path| directory_bytes(path))
        .fold(0u64, |total, size| total.saturating_add(size))
}

fn config_thread_count(config_text: &str) -> Option<i64> {
    codex_subagent_concurrency::read_config_text(config_text)
        .ok()?
        .configured
}

fn current_status() -> Result<StorageHygieneStatus, AppError> {
    let preference = crate::settings::get_settings()
        .codex_storage_hygiene
        .clone();
    let codex_home = crate::codex_config::get_codex_config_dir();
    let sessions = codex_home.join("sessions");
    let archived = codex_home.join("archived_sessions");
    let visualizations = codex_home.join("visualizations");
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    let cache_paths: Vec<std::path::PathBuf> = local_app_data
        .as_ref()
        .map(|root| {
            ["go-build", "pnpm", "pnpm-cache", "npm-cache"]
                .iter()
                .map(|name| root.join(name))
                .collect()
        })
        .unwrap_or_default();
    let cache_refs: Vec<&Path> = cache_paths.iter().map(|path| path.as_path()).collect();

    let sessions_bytes = collect_bytes(&[sessions.as_path()]);
    let archived_bytes = collect_bytes(&[archived.as_path()]);
    let visualizations_bytes = collect_bytes(&[visualizations.as_path()]);
    let databases_bytes = fs::read_dir(&codex_home)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().contains(".sqlite"))
                .filter_map(|entry| entry.metadata().ok())
                .filter(|metadata| metadata.is_file())
                .map(|metadata| metadata.len())
                .sum::<u64>()
        })
        .unwrap_or(0);
    let caches_bytes = collect_bytes(&cache_refs);
    let total_bytes = sessions_bytes
        .saturating_add(archived_bytes)
        .saturating_add(databases_bytes)
        .saturating_add(visualizations_bytes)
        .saturating_add(caches_bytes);

    let config_text =
        read_optional_text(&crate::codex_config::get_codex_config_path())?.unwrap_or_default();
    let agent_threads = config_thread_count(&config_text);
    let policy_applied = has_hygiene_policy(&config_text);
    let baseline_bytes = preference.baseline_bytes.or_else(|| {
        (preference.enabled || policy_applied)
            .then(|| total_bytes.saturating_add(LEGACY_RECLAIMED_BYTES))
    });
    let (saved_bytes, growth_bytes) = match baseline_bytes {
        Some(baseline) if baseline >= total_bytes => (baseline - total_bytes, 0),
        Some(baseline) => (0, total_bytes - baseline),
        None => (0, 0),
    };

    Ok(StorageHygieneStatus {
        // The config projection is the runtime effect that the user sees. It
        // also lets older installs with the legacy marker recover after the
        // new settings field was introduced.
        enabled: preference.enabled || policy_applied,
        sessions_bytes,
        archived_bytes,
        databases_bytes,
        visualizations_bytes,
        caches_bytes,
        total_bytes,
        baseline_bytes,
        saved_bytes,
        growth_bytes,
        agent_threads,
        policy_applied,
        available: !config_text.is_empty(),
    })
}

#[tauri::command]
pub async fn get_codex_storage_hygiene_status() -> Result<StorageHygieneStatus, String> {
    crate::commands::run_command_blocking(|| current_status().map_err(|error| error.to_string()))
        .await
}

#[tauri::command]
pub async fn set_codex_storage_hygiene_enabled(
    enabled: bool,
) -> Result<StorageHygieneStatus, String> {
    crate::commands::run_command_blocking(move || {
        let previous_baseline = crate::settings::get_settings()
            .codex_storage_hygiene
            .baseline_bytes;
        let baseline = if enabled {
            let current = current_status()
                .map_err(|error| error.to_string())?
                .total_bytes;
            Some(
                previous_baseline.unwrap_or_else(|| current.saturating_add(LEGACY_RECLAIMED_BYTES)),
            )
        } else {
            previous_baseline
        };
        apply_hygiene_files(enabled).map_err(|error| error.to_string())?;
        let enabled_at = enabled.then(|| chrono::Utc::now().to_rfc3339());
        crate::settings::mutate_settings(|settings| {
            settings.codex_storage_hygiene.enabled = enabled;
            settings.codex_storage_hygiene.baseline_bytes = baseline;
            if let Some(stamp) = enabled_at {
                settings.codex_storage_hygiene.enabled_at = Some(stamp);
            }
            false
        })
        .map_err(|error| error.to_string())?;
        current_status().map_err(|error| error.to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn invalid_utf8_in_either_file_aborts_both_hygiene_writes() {
        let home = crate::config::TestHomeGuard::new();
        let codex = home.path().join(".codex");
        fs::create_dir_all(&codex).unwrap();
        let config = codex.join("config.toml");
        let agents = codex.join("AGENTS.md");
        assert_eq!(crate::codex_config::get_codex_config_path(), config);

        for enabled in [true, false] {
            for invalid in [&config, &agents] {
                fs::write(&config, "model = \"test\"\n").unwrap();
                fs::write(&agents, "# My rules\n").unwrap();
                fs::write(invalid, b"user content\xff").unwrap();
                let config_before = fs::read(&config).unwrap();
                let agents_before = fs::read(&agents).unwrap();

                let AppError::Io { path, source } = apply_hygiene_files(enabled).unwrap_err()
                else {
                    panic!("expected a file read error");
                };
                assert_eq!(Path::new(&path), invalid);
                assert_eq!(source.kind(), std::io::ErrorKind::InvalidData);
                assert_eq!(fs::read(&config).unwrap(), config_before);
                assert_eq!(fs::read(&agents).unwrap(), agents_before);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn enabling_hygiene_creates_missing_files() {
        let home = crate::config::TestHomeGuard::new();
        let codex = home.path().join(".codex");
        let config = codex.join("config.toml");
        let agents = codex.join("AGENTS.md");
        assert_eq!(crate::codex_config::get_codex_config_path(), config);
        assert!(!config.exists() && !agents.exists());

        apply_hygiene_files(true).unwrap();
        assert!(has_hygiene_policy(&fs::read_to_string(config).unwrap()));
        assert!(fs::read_to_string(agents).unwrap().contains(AGENTS_BEGIN));
    }

    #[test]
    fn enabling_writes_bounded_policy_and_thread_cap() {
        let input = "model = \"test\"\n\n[agents]\nmax_concurrent_threads_per_session = 10\n";
        let output = project_config_text(input, true).expect("projection succeeds");
        assert!(output.contains(HYGIENE_BEGIN));
        assert!(output.contains("fork_turns=none"));
        assert!(output.contains("max_concurrent_threads_per_session = 2"));
        assert!(output.parse::<toml_edit::DocumentMut>().is_ok());
    }

    #[test]
    fn disabling_removes_only_the_managed_block() {
        let input = "developer_instructions = \"user rules\"\n[agents]\nmax_concurrent_threads_per_session = 2\n";
        let enabled = project_config_text(input, true).expect("enable succeeds");
        let disabled = project_config_text(&enabled, false).expect("disable succeeds");
        assert!(!disabled.contains(HYGIENE_BEGIN));
        assert!(disabled.contains("user rules"));
        assert!(config_thread_count(&disabled).is_some_and(|threads| threads == 2));
    }

    #[test]
    fn toggling_hygiene_preserves_a_stricter_thread_limit() {
        for key in ["max_concurrent_threads_per_session", "max_threads"] {
            let input = format!("[agents]\n{key} = 1\n");
            assert_eq!(config_thread_count(&input), Some(1));
            let enabled = project_config_text(&input, true).unwrap();
            assert_eq!(config_thread_count(&enabled), Some(1));
            let disabled = project_config_text(&enabled, false).unwrap();
            assert_eq!(config_thread_count(&disabled), Some(1));
            assert!(!disabled.contains("max_threads"));
        }
    }

    #[test]
    fn hygiene_and_switch_repair_preserve_supported_limits_and_depth() {
        for key in ["max_concurrent_threads_per_session", "max_threads"] {
            for threads in 1..=codex_subagent_concurrency::MAX_CONCURRENT_THREADS {
                let input = format!("[agents]\n{key} = {threads}\nmax_depth = 1\n");
                let enabled = project_config_text(&input, true).unwrap();
                let repaired =
                    crate::codex_config::repair_codex_live_config_text_for_force_switch(&enabled)
                        .unwrap();
                let disabled = project_config_text(&repaired.config_text, false).unwrap();
                for text in [&enabled, &repaired.config_text, &disabled] {
                    assert_eq!(config_thread_count(text), Some(threads));
                    assert!(!text.contains("max_threads"));
                    let config = text.parse::<toml_edit::DocumentMut>().unwrap();
                    assert_eq!(config["agents"]["max_depth"].as_integer(), Some(1));
                }
            }
        }
    }

    #[test]
    fn legacy_policy_marker_is_active_and_removed_by_disable_projection() {
        let input = format!(
            "developer_instructions = \"before\\n{LEGACY_HYGIENE_BEGIN}\\nold policy\\n{LEGACY_HYGIENE_END}\\nafter\"\n"
        );
        assert!(has_hygiene_policy(&input));
        let disabled = project_config_text(&input, false).expect("disable succeeds");
        assert!(!disabled.contains(LEGACY_HYGIENE_BEGIN));
        assert!(!disabled.contains(LEGACY_HYGIENE_END));
        assert!(disabled.contains("before"));
        assert!(disabled.contains("after"));
    }

    #[test]
    fn incomplete_legacy_policy_is_not_reported_as_active_or_removed() {
        let input =
            format!("developer_instructions = \"before\\n{LEGACY_HYGIENE_BEGIN}\\nold policy\"\n");
        assert!(!has_hygiene_policy(&input));
        let disabled = project_config_text(&input, false).expect("disable succeeds");
        assert!(disabled.contains(LEGACY_HYGIENE_BEGIN));
    }

    #[test]
    fn agents_projection_preserves_user_content_and_is_idempotent() {
        let user = "# My rules\n\n- Keep it simple.\n";
        let enabled = project_agents_md(user, true).expect("enabled projection");
        assert!(enabled.contains("# My rules"));
        assert!(enabled.contains(AGENTS_BEGIN));
        assert_eq!(project_agents_md(&enabled, true), Some(enabled.clone()));
        let disabled = project_agents_md(&enabled, false).expect("disabled projection");
        assert!(!disabled.contains(AGENTS_BEGIN));
        assert!(disabled.contains("# My rules"));
    }

    #[test]
    fn legacy_agents_heading_is_preserved_as_user_content() {
        let legacy = "# Global working agreements (Codex)\n\n- old rule\n";
        let enabled = project_agents_md(&legacy, true).expect("enabled projection");
        assert!(enabled.contains(AGENTS_BEGIN));
        assert!(enabled.contains("- old rule"));
        let disabled = project_agents_md(&enabled, false).expect("disabled projection");
        assert!(disabled.contains("- old rule"));
    }

    #[test]
    fn reprojecting_is_idempotent() {
        let once = project_config_text("[agents]\nmax_concurrent_threads_per_session = 10\n", true)
            .expect("first projection succeeds");
        let twice = project_config_text(&once, true).expect("second projection succeeds");
        assert_eq!(once.matches(HYGIENE_BEGIN).count(), 1);
        assert_eq!(once, twice);
    }
}
