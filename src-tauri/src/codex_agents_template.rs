//! Cockpit view of the user's global AGENTS.md coding template.
//!
//! The template asset is owned by the native `agents-md-template` skill under
//! `~/.agents/skills`, with a bundled fallback for new or incomplete installs.
//! This module previews a filled copy for a chosen folder, scans workspace
//! roots for repository folders, and only writes project `AGENTS.md` files on
//! an explicit command.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::AppError;

const SKILL_RELATIVE: &str = ".agents/skills/agents-md-template";
const TEMPLATE_RELATIVE: &str = "assets/template.md";
const GLOBAL_SECTION: &str = "# Personal coding agreements (all repositories)";
const BUNDLED_TEMPLATE: &str = include_str!("resources/agents_md_template.md");

const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    ".next",
    "artifacts",
    "tmp",
    ".cache",
    ".turbo",
    "playwright-report",
];

const MANIFESTS: &[&str] = &[
    "package.json",
    "Cargo.toml",
    "go.mod",
    "pyproject.toml",
    "requirements.txt",
    "CMakeLists.txt",
    "pom.xml",
    "build.gradle",
    "composer.json",
    "Gemfile",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsTemplateStatus {
    pub skill_installed: bool,
    pub template_path: String,
    pub template_bytes: u64,
    pub global_template_bytes: u64,
    pub global_section_present: bool,
    pub doc_max_bytes: Option<u64>,
    pub available: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsTemplateTarget {
    pub path: String,
    pub name: String,
    pub has_agents: bool,
    pub agents_bytes: Option<u64>,
    pub has_git: bool,
    pub looks_like_repository: bool,
    pub manifest: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsTemplateScan {
    pub root: String,
    pub targets: Vec<AgentsTemplateTarget>,
    pub repository_count: usize,
    pub missing_agents_count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsTemplateCreateReport {
    pub root: String,
    pub created: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub skipped_non_repositories: Vec<String>,
    pub errors: Vec<String>,
}

fn skill_dir() -> PathBuf {
    crate::config::get_home_dir().join(SKILL_RELATIVE)
}

fn template_path() -> PathBuf {
    skill_dir().join(TEMPLATE_RELATIVE)
}

fn global_agents_path() -> PathBuf {
    crate::codex_config::get_codex_config_dir().join("AGENTS.md")
}

fn read_bytes(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn agents_path(target: &Path) -> Option<PathBuf> {
    ["AGENTS.md", "agents.md"]
        .into_iter()
        .map(|name| target.join(name))
        .find(|path| path.is_file())
}

fn manifest_name(target: &Path) -> Option<String> {
    MANIFESTS
        .iter()
        .find(|manifest| target.join(manifest).is_file())
        .map(|manifest| (*manifest).to_string())
}

fn target_details(target: &Path) -> AgentsTemplateTarget {
    let agents = agents_path(target);
    let manifest = manifest_name(target);
    let has_git = target.join(".git").exists();
    let looks_like_repository = has_git || manifest.is_some() || target.join("README.md").is_file();
    AgentsTemplateTarget {
        path: target.to_string_lossy().to_string(),
        name: target
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| target.to_string_lossy().to_string()),
        has_agents: agents.is_some(),
        agents_bytes: agents.as_deref().map(read_bytes),
        has_git,
        looks_like_repository,
        manifest,
    }
}

fn is_excluded_dir(name: &str) -> bool {
    name.starts_with('.') || EXCLUDED_DIRS.contains(&name)
}

fn scan_targets(root: &Path) -> Result<Vec<AgentsTemplateTarget>, AppError> {
    if !root.is_dir() {
        return Err(AppError::Message(format!(
            "Target folder does not exist: {}",
            root.to_string_lossy()
        )));
    }

    let root_details = target_details(root);
    let mut targets = if root_details.looks_like_repository || root_details.has_agents {
        vec![root_details]
    } else {
        fs::read_dir(root)
            .map_err(|error| AppError::Message(format!("Failed to scan folder: {error}")))?
            .flatten()
            .filter_map(|entry| {
                let kind = entry.file_type().ok()?;
                if !kind.is_dir() {
                    return None;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                (!is_excluded_dir(&name)).then(|| target_details(&entry.path()))
            })
            .collect::<Vec<_>>()
    };
    targets.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(targets)
}

fn scan_for(root: &str) -> Result<AgentsTemplateScan, AppError> {
    let root_path = Path::new(root);
    let targets = scan_targets(root_path)?;
    let repository_count = targets
        .iter()
        .filter(|target| target.looks_like_repository)
        .count();
    let missing_agents_count = targets
        .iter()
        .filter(|target| target.looks_like_repository && !target.has_agents)
        .count();
    Ok(AgentsTemplateScan {
        root: root_path.to_string_lossy().to_string(),
        targets,
        repository_count,
        missing_agents_count,
    })
}

fn configured_doc_max_bytes() -> Option<u64> {
    let path = crate::codex_config::get_codex_config_path();
    let text = fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let line = line.trim();
        let value = line.strip_prefix("project_doc_max_bytes")?;
        let value = value.trim_start().strip_prefix('=')?;
        value.split('#').next()?.trim().parse::<u64>().ok()
    })
}

fn current_status() -> Result<AgentsTemplateStatus, AppError> {
    let template = template_path();
    let global = global_agents_path();
    let global_text = fs::read_to_string(&global).unwrap_or_default();
    let skill_installed = skill_dir().join("SKILL.md").is_file();
    let template_bytes = if template.is_file() {
        read_bytes(&template)
    } else {
        BUNDLED_TEMPLATE.len() as u64
    };
    Ok(AgentsTemplateStatus {
        skill_installed,
        template_path: template.to_string_lossy().to_string(),
        template_bytes,
        global_template_bytes: read_bytes(&global),
        global_section_present: global_text.contains(GLOBAL_SECTION),
        doc_max_bytes: configured_doc_max_bytes(),
        available: template.is_file() || !BUNDLED_TEMPLATE.trim().is_empty(),
    })
}

/// Replace a single `<<...>>` token whose contents contain `needle`.
fn fill_placeholder(text: &str, needle: &str, value: &str) -> String {
    let mut output = String::with_capacity(text.len() + value.len());
    let mut rest = text;
    while let Some(start) = rest.find("<<") {
        let after = &rest[start + 2..];
        let Some(relative_end) = after.find(">>") else {
            output.push_str(rest);
            return output;
        };
        let end = start + 2 + relative_end + 2;
        let token = &rest[start..end];
        let line_start = rest[..start].rfind('\n').map_or(0, |offset| offset + 1);
        let line_context = &rest[line_start..start];
        output.push_str(&rest[..start]);
        if token.contains(needle) || line_context.contains(needle) {
            output.push_str(value);
        } else {
            output.push_str(token);
        }
        rest = &rest[end..];
    }
    output.push_str(rest);
    output
}

fn describe_dir(name: &str) -> &'static str {
    match name {
        "src" => "Application source",
        "app" => "App router and pages",
        "components" => "Reusable UI components",
        "lib" => "Shared utilities and server code",
        "backend" => "API and server implementation",
        "scripts" => "Build and maintenance tooling",
        "tests" | "test" => "Test suites",
        "docs" => "Documentation",
        "packages" => "Monorepo packages",
        "pages" => "Extension pages",
        "chrome-extension" => "Browser extension",
        "backend-manager" => "Development process supervision",
        "cmd" => "Go command entry points",
        "internal" => "Internal Go packages",
        "storage" => "Persistence layer",
        "web" => "Web assets",
        "deploy" | "deplink" => "Deployment configuration",
        "docker" => "Container configuration",
        "data" => "Local data and fixtures",
        "e2e" => "End-to-end tests",
        "gen" | "generated" => "Generated code",
        "frontend" => "Frontend source",
        "xtask" => "Release automation",
        "assets" => "Static assets",
        ".github" => "CI workflows",
        "skills" => "Reusable agent skills",
        "contracts" => "Shared contracts",
        "TelegramLocumsOwnerEnrollment" => "Owner enrollment tooling",
        _ => "Project files",
    }
}

/// Pure projection of the template for a target folder. Does not write files.
pub fn fill_template(template: &str, target: &Path) -> Result<String, AppError> {
    if !target.is_dir() {
        return Err(AppError::Message(format!(
            "Target folder does not exist: {}",
            target.to_string_lossy()
        )));
    }
    let name = target
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".to_string());

    let mut dirs = Vec::new();
    if let Ok(entries) = fs::read_dir(target) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_string();
            if dir_name.starts_with('.') || EXCLUDED_DIRS.contains(&dir_name.as_str()) {
                continue;
            }
            let description = describe_dir(&dir_name);
            dirs.push((dir_name, description));
        }
    }
    dirs.sort_by(|left, right| left.0.cmp(&right.0));

    let mut filled = template.to_string();
    for (dir, description) in dirs.iter().take(6) {
        let line = "- `<<dir>>`: <<what lives here>>";
        let replacement = format!("- `{dir}`: {description}");
        filled = filled.replacen(line, &replacement, 1);
    }
    while let Some(start) = filled.find("- `<<dir>>`: <<what lives here>>") {
        let end = filled[start..]
            .find('\n')
            .map(|offset| start + offset + 1)
            .unwrap_or(filled.len());
        filled.replace_range(start..end, "");
    }
    if let Some((dir, description)) = dirs.first() {
        filled = fill_placeholder(
            &filled,
            "Canonical entry point",
            &format!("`{dir}/` (see README.md for the exact command)"),
        );
        let _ = description;
    } else {
        filled = fill_placeholder(&filled, "Canonical entry point", "see README.md");
    }

    let manifests = MANIFESTS
        .iter()
        .filter(|manifest| target.join(manifest).is_file())
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    filled = fill_placeholder(
        &filled,
        "Stack:",
        if manifests.is_empty() {
            "see package manifests"
        } else {
            &manifests
        },
    );
    filled = fill_placeholder(
        &filled,
        "one line:",
        &format!("{name} — see README.md for the full description"),
    );
    filled = fill_placeholder(
        &filled,
        "Generated / excluded",
        "node_modules, target, dist, .next, artifacts, tmp",
    );
    filled = fill_placeholder(&filled, "Tests:", "tests (or see the repository layout)");
    filled = fill_placeholder(&filled, "Fixtures:", "tests/fixtures (or see tests/)");
    filled = fill_placeholder(&filled, "Docs:", "docs (or see README.md)");
    filled = fill_placeholder(&filled, "Dev:", "see package.json / README.md");
    filled = fill_placeholder(&filled, "Test:", "see package.json / README.md");
    filled = fill_placeholder(&filled, "Lint / typecheck:", "see package.json / README.md");
    filled = fill_placeholder(
        &filled,
        "Build / release:",
        "see package.json / README.md; user-owned artifacts require explicit approval",
    );
    if let Some(start) = filled.find("<<") {
        let token = filled[start..]
            .split_once(">>")
            .map(|(value, _)| format!("{value}>>"))
            .unwrap_or_else(|| filled[start..].to_string());
        return Err(AppError::Message(format!(
            "Template contains unresolved placeholder: {token}"
        )));
    }
    Ok(filled)
}

fn template_text() -> Result<String, AppError> {
    match fs::read_to_string(template_path()) {
        Ok(text) => Ok(text),
        Err(_) => Ok(BUNDLED_TEMPLATE.to_string()),
    }
}

fn preview_for(target: &str) -> Result<String, AppError> {
    fill_template(&template_text()?, Path::new(target))
}

fn create_missing_for(root: &str) -> Result<AgentsTemplateCreateReport, AppError> {
    let scan = scan_for(root)?;
    let template = template_text()?;
    let mut report = AgentsTemplateCreateReport {
        root: scan.root.clone(),
        created: Vec::new(),
        skipped_existing: Vec::new(),
        skipped_non_repositories: Vec::new(),
        errors: Vec::new(),
    };

    for target in scan.targets {
        if !target.looks_like_repository {
            report.skipped_non_repositories.push(target.path);
            continue;
        }
        let path = Path::new(&target.path);
        let destination = path.join("AGENTS.md");
        if target.has_agents || destination.exists() {
            report.skipped_existing.push(target.path);
            continue;
        }
        let content = match fill_template(&template, path) {
            Ok(content) => content,
            Err(error) => {
                report.errors.push(format!("{}: {error}", target.path));
                continue;
            }
        };
        let result = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .and_then(|mut file| {
                use std::io::Write;
                file.write_all(content.as_bytes())
            });
        match result {
            Ok(()) => report
                .created
                .push(destination.to_string_lossy().to_string()),
            Err(_error) if destination.is_file() => report.skipped_existing.push(target.path),
            Err(error) => report.errors.push(format!(
                "{}: failed to write AGENTS.md: {error}",
                target.path
            )),
        }
    }
    Ok(report)
}

#[tauri::command]
pub async fn get_agents_template_status() -> Result<AgentsTemplateStatus, String> {
    crate::commands::run_command_blocking(|| current_status().map_err(|error| error.to_string()))
        .await
}

#[tauri::command]
pub async fn preview_agents_template(target_dir: String) -> Result<String, String> {
    crate::commands::run_command_blocking(move || {
        preview_for(&target_dir).map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn scan_agents_templates(root_dir: String) -> Result<AgentsTemplateScan, String> {
    crate::commands::run_command_blocking(move || {
        scan_for(&root_dir).map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn create_missing_agents_templates(
    root_dir: String,
) -> Result<AgentsTemplateCreateReport, String> {
    crate::commands::run_command_blocking(move || {
        create_missing_for(&root_dir).map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn write_agents_template(
    target_dir: String,
    content: String,
    overwrite: bool,
) -> Result<String, String> {
    crate::commands::run_command_blocking(move || {
        let target = Path::new(&target_dir);
        if !target.is_dir() {
            return Err("Target folder does not exist".to_string());
        }
        let destination = target.join("AGENTS.md");
        if destination.exists() && !overwrite {
            return Err("AGENTS.md already exists; confirm overwrite".to_string());
        }
        crate::config::write_text_file(&destination, &content)
            .map_err(|error| format!("Failed to write AGENTS.md: {error}"))?;
        Ok(destination.to_string_lossy().to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_fill_replaces_only_matching_token() {
        let input = "A <<one line: purpose>> and <<dir>> and <<Test: exact>>";
        let output = fill_placeholder(input, "Test:", "pnpm test");
        assert!(output.contains("pnpm test"));
        assert!(output.contains("<<one line: purpose>>"));
        assert!(output.contains("<<dir>>"));
    }

    #[test]
    fn template_fill_uses_real_folders() {
        let target =
            std::env::temp_dir().join(format!("agents-template-test-{}", std::process::id()));
        let _ = fs::create_dir_all(target.join("src"));
        let _ = fs::create_dir_all(target.join("tests"));
        let template = "# AGENTS.md\n\n## Project\n\n- Purpose: <<one line: what this project does>>\n- Stack: <<framework / language / runtime, exact versions if pinned>>\n- Canonical entry point: <<file or command that starts the product>>\n\n## Layout\n\n- `<<dir>>`: <<what lives here>>\n- `<<dir>>`: <<what lives here>>\n";
        let output = fill_template(template, &target).expect("fill succeeds");
        assert!(output.contains("`src`: Application source"));
        assert!(output.contains("`tests`: Test suites"));
        assert!(!output.contains("<<dir>>"));
        let _ = fs::remove_dir_all(target);
    }

    #[test]
    fn template_fill_rejects_unresolved_placeholders() {
        let target = tempfile::tempdir().expect("tempdir");
        let error = fill_template("# AGENTS.md\n\n<<unknown>>", target.path())
            .expect_err("unresolved placeholder must fail");
        assert!(error.to_string().contains("unresolved placeholder"));
    }

    #[test]
    fn scan_reports_repositories_and_existing_agents() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = root.path().join("repo");
        let folder = root.path().join("folder");
        fs::create_dir_all(&repo).expect("repo");
        fs::create_dir_all(&folder).expect("folder");
        fs::write(repo.join("package.json"), "{}\n").expect("manifest");
        fs::write(repo.join("AGENTS.md"), "# repo\n").expect("agents");
        fs::create_dir_all(root.path().join("node_modules")).expect("excluded");

        let scan = scan_for(root.path().to_string_lossy().as_ref()).expect("scan");
        assert_eq!(scan.targets.len(), 2);
        assert_eq!(scan.repository_count, 1);
        assert_eq!(scan.missing_agents_count, 0);
        assert!(scan
            .targets
            .iter()
            .any(|target| target.name == "repo" && target.has_agents));
        assert!(!scan
            .targets
            .iter()
            .any(|target| target.name == "node_modules"));
    }

    #[test]
    fn creates_missing_agents_only_for_repository_targets() {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = root.path().join("repo");
        let existing = root.path().join("existing");
        let folder = root.path().join("folder");
        fs::create_dir_all(&repo).expect("repo");
        fs::create_dir_all(&existing).expect("existing");
        fs::create_dir_all(&folder).expect("folder");
        fs::write(repo.join("package.json"), "{}\n").expect("manifest");
        fs::write(existing.join("Cargo.toml"), "[package]\n").expect("manifest");
        fs::write(existing.join("agents.md"), "# existing\n").expect("agents");

        let report = create_missing_for(root.path().to_string_lossy().as_ref()).expect("create");
        assert_eq!(report.created.len(), 1);
        assert!(repo.join("AGENTS.md").is_file());
        assert!(!fs::read_to_string(repo.join("AGENTS.md"))
            .unwrap()
            .contains("<<"));
        assert_eq!(report.skipped_existing.len(), 1);
        assert_eq!(report.skipped_non_repositories.len(), 1);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn bundled_template_has_no_unresolved_tokens() {
        let target = tempfile::tempdir().expect("tempdir");
        let output = fill_template(BUNDLED_TEMPLATE, target.path()).expect("fill bundled");
        assert!(!output.contains("<<"));
        assert!(output.contains("## Shared defaults"));
    }
}
