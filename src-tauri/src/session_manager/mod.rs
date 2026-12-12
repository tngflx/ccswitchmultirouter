pub(crate) mod codex_backup;
pub mod providers;
pub mod terminal;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use providers::{claude, codex, gemini, grokbuild, hermes, openclaw, opencode, pi};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    pub provider_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_active_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionRequest {
    pub provider_id: String,
    pub session_id: String,
    pub source_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionOutcome {
    pub provider_id: String,
    pub session_id: String,
    pub source_path: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PurgeArchivedSessionsOutcome {
    pub attempted: usize,
    pub deleted: usize,
    pub failed: usize,
    /// Retained for IPC compatibility. Native deletion failures are reported
    /// through `failed` and `errors` and never trigger local cleanup.
    pub index_cleanup_warnings: usize,
    pub errors: Vec<String>,
}

pub fn scan_sessions() -> Vec<SessionMeta> {
    let (r1, r2, r3, r4, r5, r6, r7, r8) = std::thread::scope(|s| {
        let h1 = s.spawn(codex::scan_sessions);
        let h2 = s.spawn(claude::scan_sessions);
        let h3 = s.spawn(opencode::scan_sessions);
        let h4 = s.spawn(openclaw::scan_sessions);
        let h5 = s.spawn(gemini::scan_sessions);
        let h6 = s.spawn(hermes::scan_sessions);
        let h7 = s.spawn(grokbuild::scan_sessions);
        let h8 = s.spawn(pi::scan_sessions);
        (
            h1.join().unwrap_or_default(),
            h2.join().unwrap_or_default(),
            h3.join().unwrap_or_default(),
            h4.join().unwrap_or_default(),
            h5.join().unwrap_or_default(),
            h6.join().unwrap_or_default(),
            h7.join().unwrap_or_default(),
            h8.join().unwrap_or_default(),
        )
    });

    let mut sessions = Vec::new();
    sessions.extend(r1);
    sessions.extend(r2);
    sessions.extend(r3);
    sessions.extend(r4);
    sessions.extend(r5);
    sessions.extend(r6);
    sessions.extend(r7);
    sessions.extend(r8);

    sessions.sort_by(|a, b| {
        let a_ts = a.last_active_at.or(a.created_at).unwrap_or(0);
        let b_ts = b.last_active_at.or(b.created_at).unwrap_or(0);
        b_ts.cmp(&a_ts)
    });

    sessions
}

pub fn load_messages(provider_id: &str, source_path: &str) -> Result<Vec<SessionMessage>, String> {
    // SQLite sessions use a "sqlite:" prefixed source_path
    if provider_id == "opencode" && source_path.starts_with("sqlite:") {
        return opencode::load_messages_sqlite(source_path);
    }
    if provider_id == "hermes" && source_path.starts_with("sqlite:") {
        return hermes::load_messages_sqlite(source_path);
    }

    let path = Path::new(source_path);
    match provider_id {
        "codex" => codex::load_messages(path),
        "claude" => claude::load_messages(path),
        "opencode" => opencode::load_messages(path),
        "openclaw" => openclaw::load_messages(path),
        "gemini" => gemini::load_messages(path),
        "grokbuild" => grokbuild::load_messages(path),
        "hermes" => hermes::load_messages(path),
        "pi" => pi::load_messages(path),
        _ => Err(format!("Unsupported provider: {provider_id}")),
    }
}

pub fn delete_session(
    provider_id: &str,
    session_id: &str,
    source_path: &str,
) -> Result<bool, String> {
    // SQLite sessions bypass the file-based deletion path
    if provider_id == "opencode" && source_path.starts_with("sqlite:") {
        return opencode::delete_session_sqlite(session_id, source_path);
    }
    if provider_id == "hermes" && source_path.starts_with("sqlite:") {
        return hermes::delete_session_sqlite(session_id, source_path);
    }

    let codex_home = crate::codex_config::get_codex_config_dir();
    let roots = provider_roots(provider_id, &codex_home)?;
    delete_session_with_roots(
        provider_id,
        session_id,
        Path::new(source_path),
        &roots,
        |ids| crate::codex_session_coordination::delete_threads_blocking(&codex_home, ids),
    )
}

pub fn delete_sessions(requests: &[DeleteSessionRequest]) -> Vec<DeleteSessionOutcome> {
    collect_delete_session_outcomes(requests, |request| {
        delete_session(
            &request.provider_id,
            &request.session_id,
            &request.source_path,
        )
    })
}

fn delete_session_with_roots(
    provider_id: &str,
    session_id: &str,
    source_path: &Path,
    roots: &[PathBuf],
    delete_codex_threads: impl FnOnce(&[String]) -> Vec<Result<(), String>>,
) -> Result<bool, String> {
    let validated_source = canonicalize_existing_path(source_path, "session source")?;

    let mut saw_existing_root = false;
    for root in roots {
        if !root.exists() {
            continue;
        }

        saw_existing_root = true;
        let validated_root = canonicalize_existing_path(root, "session root")?;
        if validated_source.starts_with(&validated_root) {
            return match provider_id {
                "codex" => {
                    codex::validate_session_id(&validated_source, session_id)?;
                    let mut results = delete_codex_threads(&[session_id.to_string()]).into_iter();
                    results.next().ok_or_else(missing_codex_delete_result)??;
                    confirm_codex_rollout_removed(&validated_source)?;
                    Ok(true)
                }
                "claude" => claude::delete_session(&validated_root, &validated_source, session_id),
                "opencode" => {
                    opencode::delete_session(&validated_root, &validated_source, session_id)
                }
                "openclaw" => {
                    openclaw::delete_session(&validated_root, &validated_source, session_id)
                }
                "gemini" => gemini::delete_session(&validated_root, &validated_source, session_id),
                "grokbuild" => {
                    grokbuild::delete_session(&validated_root, &validated_source, session_id)
                }
                "hermes" => hermes::delete_session(&validated_root, &validated_source, session_id),
                "pi" => pi::delete_session(&validated_root, &validated_source, session_id),
                _ => Err(format!("Unsupported provider: {provider_id}")),
            };
        }
    }

    if !saw_existing_root {
        return Err(format!(
            "Session root not found for provider {provider_id}: {}",
            roots
                .first()
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| "<none>".to_string())
        ));
    }

    Err(format!(
        "Session source path is outside provider roots: {}",
        source_path.display()
    ))
}

fn missing_codex_delete_result() -> String {
    "Codex app-server omitted a thread/delete result".to_string()
}

fn confirm_codex_rollout_removed(path: &Path) -> Result<(), String> {
    match path.try_exists() {
        Ok(false) => Ok(()),
        Ok(true) => Err(format!("Codex did not remove rollout {}", path.display())),
        Err(error) => Err(format!(
            "Could not verify Codex rollout removal at {}: {error}",
            path.display()
        )),
    }
}

pub fn purge_archived_sessions(provider_id: &str) -> Result<PurgeArchivedSessionsOutcome, String> {
    if provider_id != "codex" {
        return Err(format!(
            "Archived-session purge is not supported for provider {provider_id}"
        ));
    }

    let codex_home = crate::codex_config::get_codex_config_dir();
    let files = codex::archived_session_files(&codex_home);
    Ok(purge_codex_archived_files_with(&files, |ids| {
        crate::codex_session_coordination::delete_threads_blocking(&codex_home, ids)
    }))
}

fn purge_codex_archived_files_with(
    files: &[PathBuf],
    delete_threads: impl FnOnce(&[String]) -> Vec<Result<(), String>>,
) -> PurgeArchivedSessionsOutcome {
    let mut outcome = PurgeArchivedSessionsOutcome {
        attempted: files.len(),
        deleted: 0,
        failed: 0,
        index_cleanup_warnings: 0,
        errors: Vec::new(),
    };
    // Capture logical IDs before native deletion can remove any rollout. Codex
    // checks fork references and owns the deletion of all files for each ID.
    let mut rollouts_by_thread = BTreeMap::<String, Vec<&Path>>::new();
    for path in files {
        if let Some(thread_id) = codex::session_id_for_delete(path) {
            rollouts_by_thread.entry(thread_id).or_default().push(path);
        } else {
            outcome.failed += 1;
            outcome.errors.push(format!(
                "Could not identify the Codex chat for archived rollout {}",
                path.display()
            ));
        }
    }

    let thread_ids: Vec<_> = rollouts_by_thread.keys().cloned().collect();
    let mut results = delete_threads(&thread_ids).into_iter();
    for (thread_id, paths) in rollouts_by_thread {
        if let Err(error) = results
            .next()
            .unwrap_or_else(|| Err(missing_codex_delete_result()))
        {
            outcome.failed += paths.len();
            outcome.errors.push(format!(
                "Codex thread/delete failed for archived chat {thread_id}: {error}"
            ));
            continue;
        }
        for path in paths {
            match confirm_codex_rollout_removed(path) {
                Ok(()) => outcome.deleted += 1,
                Err(error) => {
                    outcome.failed += 1;
                    outcome.errors.push(error);
                }
            }
        }
    }
    outcome
}

fn provider_roots(provider_id: &str, codex_home: &Path) -> Result<Vec<PathBuf>, String> {
    let roots = match provider_id {
        "codex" => codex::session_roots(codex_home),
        "claude" => vec![crate::config::get_claude_config_dir().join("projects")],
        "opencode" => vec![opencode::get_opencode_data_dir()],
        "openclaw" => vec![crate::openclaw_config::get_openclaw_dir().join("agents")],
        "gemini" => vec![crate::gemini_config::get_gemini_dir().join("tmp")],
        "grokbuild" => grokbuild::session_roots(),
        "hermes" => vec![crate::hermes_config::get_hermes_dir().join("sessions")],
        "pi" => pi::session_roots(),
        _ => return Err(format!("Unsupported provider: {provider_id}")),
    };

    Ok(roots)
}

fn canonicalize_existing_path(path: &Path, label: &str) -> Result<PathBuf, String> {
    if !path.exists() {
        return Err(format!("{label} not found: {}", path.display()));
    }

    path.canonicalize()
        .map_err(|e| format!("Failed to resolve {label} {}: {e}", path.display()))
}

fn collect_delete_session_outcomes<F>(
    requests: &[DeleteSessionRequest],
    mut deleter: F,
) -> Vec<DeleteSessionOutcome>
where
    F: FnMut(&DeleteSessionRequest) -> Result<bool, String>,
{
    requests
        .iter()
        .map(|request| match deleter(request) {
            Ok(true) => DeleteSessionOutcome {
                provider_id: request.provider_id.clone(),
                session_id: request.session_id.clone(),
                source_path: request.source_path.clone(),
                success: true,
                error: None,
            },
            Ok(false) => DeleteSessionOutcome {
                provider_id: request.provider_id.clone(),
                session_id: request.session_id.clone(),
                source_path: request.source_path.clone(),
                success: false,
                error: Some("Session was not deleted".to_string()),
            },
            Err(error) => DeleteSessionOutcome {
                provider_id: request.provider_id.clone(),
                session_id: request.session_id.clone(),
                source_path: request.source_path.clone(),
                success: false,
                error: Some(error),
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_codex_session(path: &Path, session_id: &str) {
        std::fs::write(
            path,
            format!(
                "{{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\",\"cwd\":\"/tmp/project\"}}}}\n\
                 {{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}}}\n",
            ),
        )
        .expect("write source");
    }

    #[test]
    fn accepts_source_path_under_any_allowed_provider_root() {
        let active_root = tempdir().expect("active root");
        let archived_root = tempdir().expect("archived root");
        let source = archived_root.path().join("session.jsonl");
        write_codex_session(&source, "archived-session");

        let deleted = delete_session_with_roots(
            "codex",
            "archived-session",
            &source,
            &[
                active_root.path().to_path_buf(),
                archived_root.path().to_path_buf(),
            ],
            |ids| {
                assert_eq!(ids, ["archived-session"]);
                assert!(source.is_file());
                std::fs::remove_file(&source).expect("simulate native deletion");
                vec![Ok(())]
            },
        )
        .expect("delete archived session");

        assert!(deleted);
        assert!(!source.exists());
    }

    #[test]
    fn rejects_source_path_outside_provider_root() {
        let root = tempdir().expect("tempdir");
        let outside = tempdir().expect("tempdir");
        let source = outside.path().join("session.jsonl");
        std::fs::write(&source, "{}").expect("write source");

        let err = delete_session_with_roots(
            "codex",
            "session-1",
            &source,
            &[root.path().to_path_buf()],
            |_| panic!("source validation must run before native deletion"),
        )
        .expect_err("expected outside-root path to be rejected");

        assert!(err.contains("outside provider roots"));
    }

    #[test]
    fn rejects_missing_source_path() {
        let root = tempdir().expect("tempdir");
        let missing = root.path().join("missing.jsonl");

        let err = delete_session_with_roots(
            "codex",
            "session-1",
            &missing,
            &[root.path().to_path_buf()],
            |_| panic!("source validation must run before native deletion"),
        )
        .expect_err("expected missing source path to fail");

        assert!(err.contains("session source not found"));
    }

    #[test]
    fn single_codex_delete_preserves_rollout_on_native_refusal() {
        let root = tempdir().expect("session root");
        let source = root.path().join("session.jsonl");
        write_codex_session(&source, "session-1");
        let roots = [root.path().to_path_buf()];
        let original = std::fs::read(&source).expect("read fixture");

        let error = delete_session_with_roots("codex", "other-id", &source, &roots, |_| {
            panic!("the selected ID does not own the rollout")
        })
        .expect_err("reject mismatched identity");
        assert!(error.contains("Codex session ID mismatch"));

        let refusal = "forked history still references it";
        let error = delete_session_with_roots("codex", "session-1", &source, &roots, |ids| {
            assert_eq!(ids, ["session-1"]);
            assert!(source.is_file());
            vec![Err(refusal.to_string())]
        })
        .expect_err("surface the native refusal");
        assert_eq!(error, refusal);
        assert_eq!(std::fs::read(&source).expect("retained rollout"), original);
    }

    #[test]
    fn batch_delete_collects_successes_and_failures_in_order() {
        let requests = vec![
            DeleteSessionRequest {
                provider_id: "codex".to_string(),
                session_id: "s1".to_string(),
                source_path: "/tmp/s1".to_string(),
            },
            DeleteSessionRequest {
                provider_id: "claude".to_string(),
                session_id: "s2".to_string(),
                source_path: "/tmp/s2".to_string(),
            },
            DeleteSessionRequest {
                provider_id: "gemini".to_string(),
                session_id: "s3".to_string(),
                source_path: "/tmp/s3".to_string(),
            },
        ];

        let outcomes = collect_delete_session_outcomes(&requests, |request| {
            match request.session_id.as_str() {
                "s1" => Ok(true),
                "s2" => Err("boom".to_string()),
                _ => Ok(false),
            }
        });

        assert_eq!(outcomes.len(), 3);
        assert!(outcomes[0].success);
        assert_eq!(outcomes[0].error, None);
        assert!(!outcomes[1].success);
        assert_eq!(outcomes[1].error.as_deref(), Some("boom"));
        assert!(!outcomes[2].success);
        assert_eq!(
            outcomes[2].error.as_deref(),
            Some("Session was not deleted")
        );
    }

    #[test]
    fn archived_purge_keeps_all_rollouts_of_a_refused_chat_and_continues() {
        let root = tempdir().expect("archive root");
        let parent_id = "00000000-0000-0000-0000-000000000001";
        let other_id = "00000000-0000-0000-0000-000000000002";
        let page_id = "00000000-0000-0000-0000-000000000003";
        let parent = root
            .path()
            .join(format!("rollout-2026-08-31T00-00-00-{parent_id}.jsonl"));
        let page = root.path().join(format!(
            "rollout-2026-08-31T01-00-00-{parent_id}_{page_id}.jsonl"
        ));
        let other = root
            .path()
            .join(format!("rollout-2026-08-31T02-00-00-{other_id}.jsonl"));
        write_codex_session(&parent, parent_id);
        write_codex_session(&page, parent_id);
        write_codex_session(&other, other_id);

        let refusal = "forked history still references it";
        let outcome = purge_codex_archived_files_with(
            &[parent.clone(), page.clone(), other.clone()],
            |thread_ids| {
                assert_eq!(thread_ids, [parent_id, other_id]);
                std::fs::remove_file(&other).expect("simulate native deletion");
                vec![Err(refusal.to_string()), Ok(())]
            },
        );

        assert_eq!(outcome.attempted, 3);
        assert_eq!(outcome.deleted, 1);
        assert_eq!(outcome.failed, 2);
        assert_eq!(outcome.errors.len(), 1);
        assert!(outcome.errors[0].contains(refusal));
        assert_eq!(outcome.index_cleanup_warnings, 0);
        assert!(parent.is_file());
        assert!(page.is_file());
        assert!(!other.exists());
    }

    #[test]
    fn archived_purge_preserves_rollouts_without_a_verified_header() {
        let root = tempdir().expect("archive root");
        let malformed = root
            .path()
            .join("rollout-2026-08-31T00-00-00-00000000-0000-0000-0000-000000000001.jsonl");
        std::fs::write(&malformed, "not-json\n").expect("write malformed rollout");

        let outcome = purge_codex_archived_files_with(&[malformed.clone()], |thread_ids| {
            assert!(thread_ids.is_empty());
            Vec::new()
        });

        assert_eq!(outcome.deleted, 0);
        assert_eq!(outcome.failed, 1);
        assert!(outcome.errors[0].contains("Could not identify the Codex chat"));
        assert_eq!(outcome.index_cleanup_warnings, 0);
        assert!(malformed.is_file());
    }

    #[test]
    fn archived_purge_preserves_rollouts_when_native_deletion_is_unconfirmed() {
        let root = tempdir().expect("archive root");
        let source = root.path().join("session.jsonl");
        write_codex_session(&source, "session-1");

        for (results, expected_error) in [
            (Vec::new(), "omitted a thread/delete result"),
            (vec![Ok(())], "Codex did not remove rollout"),
        ] {
            let outcome =
                purge_codex_archived_files_with(std::slice::from_ref(&source), |_| results);
            assert_eq!(outcome.attempted, 1);
            assert_eq!(outcome.failed, 1);
            assert_eq!(outcome.deleted, 0);
            assert!(outcome.errors[0].contains(expected_error));
            assert!(source.is_file());
        }
    }

    #[test]
    fn archived_purge_keeps_captured_thread_id_when_app_server_removes_file_first() {
        let root = tempdir().expect("archive root");
        let rollout = root
            .path()
            .join("rollout-2026-08-31T00-00-00-00000000-0000-0000-0000-000000000003.jsonl");
        write_codex_session(&rollout, "00000000-0000-0000-0000-000000000003");

        let rollout_for_rpc = rollout.clone();
        let outcome = purge_codex_archived_files_with(&[rollout.clone()], |thread_ids| {
            assert_eq!(
                thread_ids,
                &["00000000-0000-0000-0000-000000000003".to_string()]
            );
            std::fs::remove_file(&rollout_for_rpc).expect("simulate app-server removal");
            vec![Ok(())]
        });

        assert_eq!(outcome.deleted, 1);
        assert_eq!(outcome.index_cleanup_warnings, 0);
        assert!(!rollout.exists());
    }
}
