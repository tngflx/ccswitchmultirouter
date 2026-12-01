//! Repository-wide Git commit and push support.
//!
//! The action is intentionally repository-scoped. Session project directories
//! are only discovery hints. Multiple sessions that belong to one Git root are
//! collapsed into one repository operation, and the current checkout is always
//! considered so a repository with no indexed session is still visible.

use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_COMMIT_MESSAGE_PATH_CHARS: usize = 160;
const MAX_COMMIT_MESSAGE_PATHS: usize = 80;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryPushReport {
    pub repositories: Vec<RepositoryPushResult>,
    pub total_repositories: usize,
    pub total_changed_files: usize,
    pub committed: usize,
    pub pushed: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryPushResult {
    pub path: String,
    pub branch: Option<String>,
    pub remote: Option<String>,
    pub changed_files: usize,
    pub changed_file_paths: Vec<String>,
    pub commit_message: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug)]
struct RepositoryCandidate {
    root: PathBuf,
}

#[derive(Debug)]
enum ProjectResolution {
    Repository(RepositoryCandidate),
    Invalid { path: PathBuf, state: &'static str },
}

#[tauri::command]
pub async fn preview_repository_push() -> Result<RepositoryPushReport, String> {
    super::run_command_blocking(|| build_report(false)).await
}

#[tauri::command]
pub async fn execute_repository_push() -> Result<RepositoryPushReport, String> {
    super::run_command_blocking(|| build_report(true)).await
}

fn build_report(execute: bool) -> Result<RepositoryPushReport, String> {
    let resolutions = discover_repository_resolutions();
    let repositories = process_resolutions(resolutions, execute);
    let total_repositories = repositories
        .iter()
        .filter(|repository| repository.branch.is_some())
        .count();
    let total_changed_files = repositories
        .iter()
        .map(|repository| repository.changed_files)
        .sum();
    let committed = repositories
        .iter()
        .filter(|repository| repository.status == "committed" || repository.status == "pushed")
        .count();
    let pushed = repositories
        .iter()
        .filter(|repository| repository.status == "pushed")
        .count();

    Ok(RepositoryPushReport {
        repositories,
        total_repositories,
        total_changed_files,
        committed,
        pushed,
    })
}

fn discover_repository_resolutions() -> Vec<ProjectResolution> {
    let mut project_paths = Vec::new();
    if let Ok(current_dir) = std::env::current_dir() {
        project_paths.push(current_dir.to_string_lossy().to_string());
    }
    project_paths.extend(
        crate::session_manager::scan_sessions()
            .into_iter()
            .filter_map(|session| session.project_dir),
    );
    resolve_project_paths(project_paths)
}

fn resolve_project_paths(project_paths: Vec<String>) -> Vec<ProjectResolution> {
    let mut seen_roots = HashSet::new();
    let mut seen_invalid = HashSet::new();
    let mut resolutions = Vec::new();

    for raw_path in project_paths {
        let path = PathBuf::from(raw_path);
        let key = path_key(&path);
        match find_git_root(&path) {
            Ok(Some(root)) => {
                let root_key = path_key(&root);
                if seen_roots.insert(root_key) {
                    resolutions.push(ProjectResolution::Repository(RepositoryCandidate { root }));
                }
            }
            Ok(None) => {
                if seen_invalid.insert(key) {
                    resolutions.push(ProjectResolution::Invalid {
                        path,
                        state: "notGitRepository",
                    });
                }
            }
            Err(state) => {
                if seen_invalid.insert(key) {
                    resolutions.push(ProjectResolution::Invalid { path, state });
                }
            }
        }
    }

    resolutions.sort_by_key(resolution_path);
    resolutions
}

fn resolution_path(resolution: &ProjectResolution) -> String {
    match resolution {
        ProjectResolution::Repository(candidate) => candidate.root.to_string_lossy().to_string(),
        ProjectResolution::Invalid { path, .. } => path.to_string_lossy().to_string(),
    }
}

fn path_key(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        value.to_ascii_lowercase()
    } else {
        value
    }
}

fn find_git_root(project_path: &Path) -> Result<Option<PathBuf>, &'static str> {
    if !project_path.exists() {
        return Err("missingProject");
    }
    if !project_path.is_dir() {
        return Err("projectPathIsNotDirectory");
    }

    let canonical = std::fs::canonicalize(project_path).map_err(|_| "projectPathUnreadable")?;
    for ancestor in canonical.ancestors() {
        if ancestor.join(".git").exists() {
            return Ok(Some(ancestor.to_path_buf()));
        }
    }
    Ok(None)
}

fn process_resolutions(
    resolutions: Vec<ProjectResolution>,
    execute: bool,
) -> Vec<RepositoryPushResult> {
    resolutions
        .into_iter()
        .map(|resolution| match resolution {
            ProjectResolution::Repository(candidate) => {
                process_repository(&candidate.root, execute)
            }
            ProjectResolution::Invalid { path, state } => RepositoryPushResult {
                path: path.to_string_lossy().to_string(),
                branch: None,
                remote: None,
                changed_files: 0,
                changed_file_paths: Vec::new(),
                commit_message: None,
                status: state.to_string(),
                error: None,
            },
        })
        .collect()
}

fn process_repository(root: &Path, execute: bool) -> RepositoryPushResult {
    let mut result = RepositoryPushResult {
        path: root.to_string_lossy().to_string(),
        branch: None,
        remote: None,
        changed_files: 0,
        changed_file_paths: Vec::new(),
        commit_message: None,
        status: "inspectionFailed".to_string(),
        error: None,
    };

    let branch = match git_stdout(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Ok(value) => {
            let branch = value.trim().to_string();
            if !is_safe_branch_name(&branch) {
                result.status = "detachedHead".to_string();
                return result;
            }
            branch
        }
        Err(_) => {
            result.status = "detachedHead".to_string();
            return result;
        }
    };
    result.branch = Some(branch.clone());

    let remote = match github_origin_url(root) {
        Ok(remote) => remote,
        Err((status, error)) => {
            result.status = status.to_string();
            result.error = Some(error.to_string());
            return result;
        }
    };
    result.remote = Some(remote);

    let changed_paths = match git_status_entries(root) {
        Ok(entries) => entries,
        Err(error) => {
            result.error = Some(error);
            return result;
        }
    };
    result.changed_files = changed_paths.len();
    result.changed_file_paths = changed_paths.clone();

    let message = if changed_paths.is_empty() {
        None
    } else {
        Some(generate_commit_message(root, &branch, &changed_paths))
    };
    result.commit_message = message.clone();

    let ahead = local_ahead_count(root, &branch).unwrap_or(0);
    if changed_paths.is_empty() && ahead == 0 {
        result.status = "clean".to_string();
        return result;
    }
    if changed_paths.is_empty() && ahead > 0 {
        result.status = "ahead".to_string();
        result.commit_message = Some(generate_publish_message(root, &branch, ahead));
    }

    if !execute {
        result.status = if changed_paths.is_empty() {
            "ahead".to_string()
        } else {
            "ready".to_string()
        };
        return result;
    }

    if let Err(error) = ensure_remote_ancestry(root, &branch) {
        result.status = "remoteDiverged".to_string();
        result.error = Some(error);
        return result;
    }

    if !changed_paths.is_empty() {
        if let Err(error) = git_run(root, &["add", "--all"]) {
            result.status = "stageFailed".to_string();
            result.error = Some(error);
            return result;
        }

        let commit_message = message
            .as_deref()
            .unwrap_or("chore(sync): update repository");
        if let Err(error) = git_run(root, &["commit", "-m", commit_message]) {
            result.status = "commitFailed".to_string();
            result.error = Some(error);
            return result;
        }
        result.status = "committed".to_string();
    }

    let refspec = format!("{branch}:{branch}");
    if let Err(error) = git_run(root, &["push", "origin", &refspec]) {
        result.status = "pushFailed".to_string();
        result.error = Some(error);
        return result;
    }

    result.status = "pushed".to_string();
    result
}

fn github_origin_url(root: &Path) -> Result<String, (&'static str, &'static str)> {
    if git_stdout(root, &["config", "--get-all", "remote.origin.push"])
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return Err((
            "unsafePushConfiguration",
            "origin has a custom push refspec",
        ));
    }
    if git_stdout(root, &["config", "--get", "remote.origin.mirror"])
        .map(|value| matches!(value.trim(), "true" | "yes" | "on" | "1"))
        .unwrap_or(false)
    {
        return Err((
            "unsafePushConfiguration",
            "origin is configured as a mirror",
        ));
    }
    let fetch_urls = config_values(root, "remote.origin.url");
    let push_urls = config_values(root, "remote.origin.pushurl");
    let push_urls = if push_urls.is_empty() {
        fetch_urls.clone()
    } else {
        push_urls
    };
    if fetch_urls.is_empty()
        || push_urls.is_empty()
        || !fetch_urls.iter().all(|url| is_github_url(url))
        || !push_urls.iter().all(|url| is_github_url(url))
        || github_repository_key(&fetch_urls[0]) != github_repository_key(&push_urls[0])
    {
        return Err((
            "invalidOrigin",
            "origin must point to one matching GitHub repository",
        ));
    }
    Ok(redact_remote(&push_urls[0]))
}

fn config_values(root: &Path, key: &str) -> Vec<String> {
    let output = match git_stdout(root, &["config", "--get-all", key]) {
        Ok(output) => output,
        Err(_) => return Vec::new(),
    };
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn ensure_remote_ancestry(root: &Path, branch: &str) -> Result<(), String> {
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let remote_refspec = format!("refs/heads/{branch}:{remote_ref}");
    let remote_heads = git_stdout(root, &["ls-remote", "--heads", "origin", branch])?;
    if remote_heads.trim().is_empty() {
        return Ok(());
    }

    git_run(root, &["fetch", "--no-tags", "origin", &remote_refspec])?;
    let remote_oid = git_stdout(root, &["rev-parse", &remote_ref])?;
    let expected_oid = remote_heads
        .split_whitespace()
        .next()
        .ok_or_else(|| "origin branch information was incomplete".to_string())?;
    if remote_oid.trim() != expected_oid {
        return Err("origin branch changed while it was being inspected".to_string());
    }

    let status = git_command(root, &["merge-base", "--is-ancestor", &remote_ref, "HEAD"])
        .status()
        .map_err(|_| "Git could not verify the origin branch ancestry".to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("origin contains commits that are not ancestors of the local branch".to_string())
    }
}

fn local_ahead_count(root: &Path, branch: &str) -> Option<usize> {
    let remote_ref = format!("origin/{branch}");
    if git_stdout(root, &["rev-parse", "--verify", &remote_ref]).is_ok() {
        return git_stdout(
            root,
            &["rev-list", "--count", &format!("{remote_ref}..HEAD")],
        )
        .ok()?
        .trim()
        .parse()
        .ok();
    }

    let remote_heads = git_stdout(root, &["ls-remote", "--heads", "origin", branch]).ok()?;
    let remote_oid = remote_heads.split_whitespace().next();
    let count = match remote_oid {
        Some(oid) => git_stdout(root, &["rev-list", "--count", &format!("{oid}..HEAD")]),
        None => git_stdout(root, &["rev-list", "--count", "HEAD"]),
    };
    count.ok()?.trim().parse().ok()
}

fn git_status_entries(root: &Path) -> Result<Vec<String>, String> {
    let output = git_stdout(root, &["status", "--porcelain=v1", "--untracked-files=all"])?;
    Ok(output
        .lines()
        .filter_map(parse_status_entry)
        .map(str::to_string)
        .collect())
}

fn parse_status_entry(line: &str) -> Option<&str> {
    if line.len() < 3 {
        return None;
    }
    let path = line[3..].trim();
    (!path.is_empty()).then_some(path)
}

fn generate_commit_message(root: &Path, branch: &str, changed_files: &[String]) -> String {
    let repository_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("repository");
    let mut message = format!(
        "chore(sync): update {repository_name} on {branch}\n\nChanges detected by CCSwitch:\n"
    );
    for path in changed_files.iter().take(MAX_COMMIT_MESSAGE_PATHS) {
        message.push_str("- ");
        message.push_str(&truncate_message_path(path));
        message.push('\n');
    }
    if changed_files.len() > MAX_COMMIT_MESSAGE_PATHS {
        message.push_str(&format!(
            "- … {} additional files\n",
            changed_files.len() - MAX_COMMIT_MESSAGE_PATHS
        ));
    }
    message
}

fn generate_publish_message(root: &Path, branch: &str, ahead: usize) -> String {
    let repository_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("repository");
    format!("chore(sync): publish {ahead} local commit(s) from {repository_name} on {branch}")
}

fn truncate_message_path(path: &str) -> String {
    let chars = path.chars().collect::<Vec<_>>();
    if chars.len() <= MAX_COMMIT_MESSAGE_PATH_CHARS {
        return path.to_string();
    }
    let prefix = chars[..MAX_COMMIT_MESSAGE_PATH_CHARS - 1]
        .iter()
        .collect::<String>();
    format!("{prefix}…")
}

fn is_safe_branch_name(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.contains([' ', '\t', '\r', '\n', ':', '~', '^', '?', '*', '[', '\\'])
        && !branch.contains("..")
        && !branch.contains("@{")
}

fn is_github_url(remote: &str) -> bool {
    if remote.is_empty() || remote.chars().any(char::is_whitespace) {
        return false;
    }
    let normalized = remote.strip_suffix('/').unwrap_or(remote);
    let path = if let Some(path) = normalized.strip_prefix("https://github.com/") {
        path
    } else if let Some(path) = normalized.strip_prefix("ssh://git@github.com/") {
        path
    } else if let Some(path) = normalized.strip_prefix("git@github.com:") {
        path
    } else {
        return false;
    };
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(repository), None)
            if !owner.is_empty()
                && !repository.is_empty()
                && !owner.contains(['@', ':'])
                && !repository.contains(['?', '#', ':'])
    )
}

fn github_repository_key(remote: &str) -> String {
    let normalized = remote.trim_end_matches('/').trim_end_matches(".git");
    let path = normalized
        .strip_prefix("https://github.com/")
        .or_else(|| normalized.strip_prefix("ssh://git@github.com/"))
        .or_else(|| normalized.strip_prefix("git@github.com:"))
        .unwrap_or(normalized);
    path.to_ascii_lowercase()
}

fn redact_remote(remote: &str) -> String {
    if let Some(path) = remote.strip_prefix("https://github.com/") {
        return format!("https://github.com/{}", path.trim_end_matches('/'));
    }
    if let Some(path) = remote.strip_prefix("ssh://git@github.com/") {
        return format!("github.com/{}", path.trim_end_matches('/'));
    }
    if let Some(path) = remote.strip_prefix("git@github.com:") {
        return format!("github.com/{}", path.trim_end_matches('/'));
    }
    "GitHub repository".to_string()
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_command(root, args)
        .output()
        .map_err(|_| "Git could not be started".to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err("Git command failed".to_string())
    }
}

fn git_run(root: &Path, args: &[&str]) -> Result<(), String> {
    let output = git_command(root, args)
        .output()
        .map_err(|_| "Git could not be started".to_string())?;
    output
        .status
        .success()
        .then_some(())
        .ok_or_else(|| "Git command failed".to_string())
}

fn git_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::{
        generate_commit_message, generate_publish_message, is_github_url, parse_status_entry,
        process_repository, resolve_project_paths, ProjectResolution,
    };
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use tempfile::tempdir;

    const TEST_GITHUB_URL: &str = "https://github.com/acme/example.git";

    fn run_test_git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn resolves_nested_projects_to_one_git_root() {
        let directory = tempdir().unwrap();
        fs::create_dir(directory.path().join(".git")).unwrap();
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).unwrap();

        let resolutions = resolve_project_paths(vec![
            directory.path().to_string_lossy().to_string(),
            nested.to_string_lossy().to_string(),
        ]);
        assert_eq!(resolutions.len(), 1);
        assert!(matches!(resolutions[0], ProjectResolution::Repository(_)));
    }

    #[test]
    fn status_parser_removes_porcelain_prefix() {
        assert_eq!(parse_status_entry(" M src/main.rs"), Some("src/main.rs"));
        assert_eq!(parse_status_entry("?? new file.md"), Some("new file.md"));
        assert_eq!(parse_status_entry(""), None);
    }

    #[test]
    fn commit_message_lists_changed_paths_and_branch() {
        let message = generate_commit_message(
            std::path::Path::new("C:/repo"),
            "main",
            &["src/main.rs".to_string(), "README.md".to_string()],
        );
        assert!(message.contains("chore(sync): update repo on main"));
        assert!(message.contains("- src/main.rs"));
        assert!(message.contains("- README.md"));
    }

    #[test]
    fn publish_message_describes_existing_local_commits() {
        let message = generate_publish_message(std::path::Path::new("C:/repo"), "main", 2);
        assert_eq!(
            message,
            "chore(sync): publish 2 local commit(s) from repo on main"
        );
    }

    #[test]
    fn github_remote_validation_accepts_matching_repositories_and_rejects_credentials() {
        assert!(is_github_url(
            "https://github.com/tngflx/ccswitchmultirouter.git"
        ));
        assert!(is_github_url("git@github.com:acme/project"));
        assert!(!is_github_url("https://example.com/acme/project.git"));
        assert!(!is_github_url(
            "https://user:secret@github.com/tngflx/ccswitchmultirouter.git"
        ));
    }

    #[test]
    fn executes_commit_and_push_against_a_local_rewrite_target() {
        let directory = tempdir().unwrap();
        let remote = directory.path().join("remote.git");
        let work = directory.path().join("work");
        fs::create_dir(&work).unwrap();

        run_test_git(
            directory.path(),
            &["init", "--bare", remote.to_str().unwrap()],
        );
        run_test_git(&work, &["init"]);
        run_test_git(&work, &["config", "user.name", "CCSwitch Test"]);
        run_test_git(
            &work,
            &["config", "user.email", "ccswitch-test@example.invalid"],
        );
        fs::write(work.join("README.md"), "initial\n").unwrap();
        run_test_git(&work, &["add", "--all"]);
        run_test_git(&work, &["commit", "-m", "initial"]);
        run_test_git(&work, &["branch", "-M", "main"]);

        let file_remote = format!("file:///{}", remote.to_string_lossy().replace('\\', "/"));
        run_test_git(&work, &["remote", "add", "origin", file_remote.as_str()]);
        run_test_git(&work, &["push", "origin", "main:main"]);
        run_test_git(&work, &["remote", "set-url", "origin", TEST_GITHUB_URL]);
        run_test_git(
            &work,
            &["remote", "set-url", "--push", "origin", TEST_GITHUB_URL],
        );
        run_test_git(
            &work,
            &[
                "config",
                &format!("url.{file_remote}.insteadOf"),
                TEST_GITHUB_URL,
            ],
        );

        fs::write(work.join("change.txt"), "repository-wide change\n").unwrap();
        let preview = process_repository(&work, false);
        assert_eq!(preview.status, "ready");
        assert_eq!(preview.changed_files, 1);
        assert!(preview
            .commit_message
            .as_deref()
            .is_some_and(|message| message.contains("- change.txt")));

        let execution = process_repository(&work, true);
        assert_eq!(execution.status, "pushed");
        let remote_message = run_test_git(
            directory.path(),
            &[
                "--git-dir",
                remote.to_str().unwrap(),
                "log",
                "-1",
                "--format=%s",
                "main",
            ],
        );
        assert_eq!(remote_message, "chore(sync): update work on main");
    }
}
