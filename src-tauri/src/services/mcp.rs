use indexmap::IndexMap;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::app_config::{AppType, McpServer, MultiAppConfig};
use crate::error::AppError;
use crate::mcp;
use crate::store::AppState;

static MCP_PROJECTION_LOCK: Mutex<()> = Mutex::new(());

type McpImporter = fn(&mut MultiAppConfig) -> Result<usize, AppError>;

#[derive(Serialize)]
pub struct McpBulkToggleResult {
    succeeded: Vec<String>,
    failed: Vec<McpToggleFailure>,
}

#[derive(Serialize)]
struct McpToggleFailure {
    item: String,
    error: String,
}

enum McpSelection<'a> {
    Profile {
        target_ids: &'a [String],
        project_after_provider_switch: bool,
    },
    Toggle {
        server_ids: &'a [String],
        enabled: bool,
    },
}

enum McpSelectionWarning {
    Toggle(McpToggleFailure),
    Projection(String),
}

impl McpSelectionWarning {
    fn into_message(self) -> String {
        match self {
            Self::Toggle(failure) => failure.error,
            Self::Projection(message) => message,
        }
    }
}

/// MCP 相关业务逻辑（v3.7.0 统一结构）
pub struct McpService;

impl McpService {
    /// 获取所有 MCP 服务器（统一结构）
    pub fn get_all_servers(state: &AppState) -> Result<IndexMap<String, McpServer>, AppError> {
        state.db.get_all_mcp_servers()
    }

    /// 添加或更新 MCP 服务器
    pub fn upsert_server(state: &AppState, server: McpServer) -> Result<(), AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let previous = Self::get_all_servers(state)?;
        let disabled_apps = previous
            .get(&server.id)
            .into_iter()
            .flat_map(|previous| previous.apps.enabled_apps())
            .filter(|app| !server.apps.is_enabled_for(app));
        let apps = disabled_apps.chain(server.apps.enabled_apps());
        Self::apply_server_change(state, &previous, &server.id, Some(&server), apps, || {
            state.db.save_mcp_server(&server)
        })
    }

    /// 删除 MCP 服务器
    pub fn delete_server(state: &AppState, id: &str) -> Result<bool, AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let previous = Self::get_all_servers(state)?;
        let Some(server) = previous.get(id) else {
            return Ok(false);
        };
        let apps = server.apps.enabled_apps();
        Self::apply_server_change(state, &previous, id, None, apps, || {
            state.db.delete_mcp_server(id)
        })?;
        Ok(true)
    }

    /// 切换指定应用的启用状态
    pub fn toggle_app(
        state: &AppState,
        server_id: &str,
        app: AppType,
        enabled: bool,
    ) -> Result<(), AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let previous = Self::get_all_servers(state)?;
        let Some(mut server) = previous.get(server_id).cloned() else {
            return Ok(());
        };
        server.apps.set_enabled_for(&app, enabled);
        Self::apply_server_change(
            state,
            &previous,
            server_id,
            Some(&server),
            [app.clone()],
            || {
                state
                    .db
                    .update_mcp_server_app_enabled(server_id, &app, enabled)
                    .map(|_| ())
            },
        )
    }

    /// Toggle the requested servers from one inventory snapshot.
    pub fn bulk_toggle_app(
        state: &AppState,
        server_ids: Vec<String>,
        app: AppType,
        enabled: bool,
    ) -> Result<McpBulkToggleResult, AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let warnings = Self::apply_selection(
            state,
            &app,
            McpSelection::Toggle {
                server_ids: &server_ids,
                enabled,
            },
        )?;
        Ok(Self::bulk_toggle_result(server_ids, warnings))
    }

    fn bulk_toggle_result(
        mut server_ids: Vec<String>,
        warnings: Vec<McpSelectionWarning>,
    ) -> McpBulkToggleResult {
        let mut failed = Vec::new();
        for warning in warnings {
            match warning {
                McpSelectionWarning::Toggle(failure) => failed.push(failure),
                McpSelectionWarning::Projection(message) => log::error!("{message}"),
            }
        }
        let failed_ids = failed
            .iter()
            .map(|failure| failure.item.as_str())
            .collect::<HashSet<_>>();
        server_ids.retain(|id| !failed_ids.contains(id.as_str()));
        McpBulkToggleResult {
            succeeded: server_ids,
            failed,
        }
    }

    /// Apply one profile's MCP selection using a single snapshot under the projection lock.
    pub(crate) fn apply_profile_servers(
        state: &AppState,
        app: &AppType,
        target_ids: &[String],
        project_after_provider_switch: bool,
    ) -> Result<Vec<String>, AppError> {
        let _guard = match MCP_PROJECTION_LOCK.lock() {
            Ok(guard) => guard,
            Err(error) => {
                return Ok(vec![format!(
                    "[{}] apply MCP profile failed: {error}",
                    app.as_str()
                )]);
            }
        };
        Self::apply_selection(
            state,
            app,
            McpSelection::Profile {
                target_ids,
                project_after_provider_switch,
            },
        )
        .map(|warnings| {
            warnings
                .into_iter()
                .map(McpSelectionWarning::into_message)
                .collect()
        })
    }

    fn apply_selection(
        state: &AppState,
        app: &AppType,
        selection: McpSelection<'_>,
    ) -> Result<Vec<McpSelectionWarning>, AppError> {
        Self::apply_selection_with(
            app,
            selection,
            || Self::get_all_servers(state),
            |servers, id| match id {
                Some(id) => Self::project_server_change(state, servers, id, app),
                None => Self::project_servers_to_app(state, servers, app),
            },
            |id, enabled| {
                state
                    .db
                    .update_mcp_server_app_enabled(id, app, enabled)?
                    .ok_or_else(|| AppError::Database(format!("MCP server '{id}' was removed")))?;
                Ok(())
            },
        )
    }

    fn apply_selection_with(
        app: &AppType,
        selection: McpSelection<'_>,
        load: impl FnOnce() -> Result<IndexMap<String, McpServer>, AppError>,
        mut project: impl FnMut(&IndexMap<String, McpServer>, Option<&str>) -> Result<(), AppError>,
        mut commit: impl FnMut(&str, bool) -> Result<(), AppError>,
    ) -> Result<Vec<McpSelectionWarning>, AppError> {
        let mut servers = load()?;
        let app_name = app.as_str();
        let mut warnings = Vec::new();
        let (changes, project_after_provider_switch) = match selection {
            McpSelection::Profile {
                target_ids,
                project_after_provider_switch,
            } => {
                warnings.extend(
                    target_ids
                        .iter()
                        .filter(|id| !servers.contains_key(id.as_str()))
                        .map(|id| {
                            McpSelectionWarning::Projection(format!(
                                "[{app_name}] MCP '{id}' no longer exists, skipped"
                            ))
                        }),
                );
                let enabled_ids = target_ids
                    .iter()
                    .map(String::as_str)
                    .collect::<HashSet<_>>();
                let changes = servers
                    .iter()
                    .filter_map(|(id, server)| {
                        let enabled = enabled_ids.contains(id.as_str());
                        if enabled == server.apps.is_enabled_for(app) {
                            return None;
                        }
                        Some((id.clone(), enabled))
                    })
                    .collect::<Vec<_>>();
                (changes, project_after_provider_switch)
            }
            McpSelection::Toggle {
                server_ids,
                enabled,
            } => {
                let mut seen = HashSet::new();
                let changes = server_ids
                    .iter()
                    .filter(|id| seen.insert(id.as_str()))
                    .filter(|&id| {
                        servers
                            .get(id)
                            .is_some_and(|server| enabled != server.apps.is_enabled_for(app))
                    })
                    .map(|id| (id.clone(), enabled))
                    .collect();
                (changes, false)
            }
        };
        let toggle_failed = |id: String, enabled, error| {
            let error = format!("[{app_name}] toggle MCP '{id}' -> {enabled} failed: {error}");
            McpSelectionWarning::Toggle(McpToggleFailure { item: id, error })
        };
        if changes.is_empty() {
            if project_after_provider_switch {
                if let Err(error) = project(&servers, None) {
                    warnings.push(McpSelectionWarning::Projection(format!(
                        "[{app_name}] MCP projection failed: {error}"
                    )));
                }
            }
            return Ok(warnings);
        }

        if matches!(app, AppType::Codex) {
            for (id, enabled) in &changes {
                servers[id].apps.set_enabled_for(app, *enabled);
            }
            if project(&servers, None).is_ok() {
                let mut failed_write = false;
                for (id, enabled) in changes {
                    if let Err(error) = commit(&id, enabled) {
                        servers[&id].apps.set_enabled_for(app, !enabled);
                        warnings.push(toggle_failed(id, enabled, error));
                        failed_write = true;
                    }
                }
                if failed_write {
                    if let Err(error) = project(&servers, None) {
                        warnings.push(McpSelectionWarning::Projection(format!(
                            "[{app_name}] Failed to restore MCP projection: {error}"
                        )));
                    }
                }
                return Ok(warnings);
            }

            // A single conflicting server can reject the entire Codex table.
            // Retry changes independently to preserve successful toggles.
            for (id, enabled) in &changes {
                servers[id].apps.set_enabled_for(app, !enabled);
            }
        }

        let mut projected = false;
        for (id, enabled) in changes {
            servers[&id].apps.set_enabled_for(app, enabled);
            if let Err(error) = project(&servers, Some(&id)) {
                servers[&id].apps.set_enabled_for(app, !enabled);
                warnings.push(toggle_failed(id, enabled, error));
                continue;
            }
            projected = true;
            if let Err(error) = commit(&id, enabled) {
                servers[&id].apps.set_enabled_for(app, !enabled);
                let restoration = project(&servers, Some(&id));
                warnings.push(toggle_failed(id, enabled, error));
                if let Err(restore_error) = restoration {
                    projected = false;
                    warnings.push(McpSelectionWarning::Projection(format!(
                        "[{app_name}] Failed to restore MCP projection: {restore_error}"
                    )));
                }
            }
        }
        if project_after_provider_switch && !projected {
            if let Err(error) = project(&servers, None) {
                warnings.push(McpSelectionWarning::Projection(format!(
                    "[{app_name}] MCP projection failed: {error}"
                )));
            }
        }
        Ok(warnings)
    }

    fn apply_server_change(
        state: &AppState,
        previous: &IndexMap<String, McpServer>,
        id: &str,
        next: Option<&McpServer>,
        apps: impl IntoIterator<Item = AppType>,
        commit: impl FnOnce() -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let mut desired = previous.clone();
        if let Some(server) = next {
            desired.insert(id.to_string(), server.clone());
        } else {
            desired.shift_remove(id);
        }

        // The database remains the last committed state until every live write succeeds.
        let mut applied = Vec::new();
        let result = (|| {
            for app in apps {
                Self::project_server_change(state, &desired, id, &app)?;
                applied.push(app);
            }
            commit()
        })();

        if let Err(error) = result {
            let mut failed_to_restore = Vec::new();
            for app in applied.into_iter().rev() {
                if let Err(restore_error) = Self::project_server_change(state, previous, id, &app) {
                    log::error!(
                        "MCP projection restore failed for {}: {restore_error}",
                        app.as_str()
                    );
                    failed_to_restore.push(app);
                }
            }
            if !failed_to_restore.is_empty() {
                let apps = failed_to_restore
                    .iter()
                    .map(AppType::as_str)
                    .collect::<Vec<_>>();
                return Err(AppError::Message(format!(
                    "{error}. Failed to restore MCP projection for {}",
                    apps.join(", ")
                )));
            }
            return Err(error);
        }

        Ok(())
    }

    fn project_server_change(
        state: &AppState,
        servers: &IndexMap<String, McpServer>,
        id: &str,
        app: &AppType,
    ) -> Result<(), AppError> {
        if matches!(app, AppType::Codex) {
            return Self::project_servers_to_app(state, servers, app);
        }
        match servers
            .get(id)
            .filter(|server| server.apps.is_enabled_for(app))
        {
            Some(server) => Self::sync_server_to_app_no_config(server, app),
            None => Self::remove_server_from_app(id, app),
        }
    }

    fn sync_server_to_app_no_config(server: &McpServer, app: &AppType) -> Result<(), AppError> {
        match app {
            AppType::Claude => {
                mcp::sync_single_server_to_claude(&Default::default(), &server.id, &server.server)?;
            }
            AppType::ClaudeDesktop => {
                log::debug!("Claude Desktop 3P profiles do not use CC Switch MCP sync, skipping");
            }
            AppType::Codex => unreachable!("Codex MCP sync requires database ownership context"),
            AppType::Gemini => {
                mcp::sync_single_server_to_gemini(&Default::default(), &server.id, &server.server)?;
            }
            AppType::GrokBuild => {
                mcp::sync_single_server_to_grokbuild(
                    &Default::default(),
                    &server.id,
                    &server.server,
                )?;
            }
            AppType::OpenCode => {
                mcp::sync_single_server_to_opencode(
                    &Default::default(),
                    &server.id,
                    &server.server,
                )?;
            }
            AppType::OpenClaw => {
                // OpenClaw MCP support is still in development (Issue #4834)
                // Skip for now
                log::debug!("OpenClaw MCP support is still in development, skipping sync");
            }
            AppType::Hermes => {
                mcp::sync_single_server_to_hermes(&Default::default(), &server.id, &server.server)?;
            }
            AppType::Pi => {}
        }
        Ok(())
    }

    fn remove_server_from_app(id: &str, app: &AppType) -> Result<(), AppError> {
        match app {
            AppType::Claude => mcp::remove_server_from_claude(id)?,
            AppType::ClaudeDesktop => {
                log::debug!("Claude Desktop 3P profiles do not use CC Switch MCP sync, skipping");
            }
            AppType::Codex => unreachable!("Codex MCP sync requires database ownership context"),
            AppType::Gemini => mcp::remove_server_from_gemini(id)?,
            AppType::GrokBuild => mcp::remove_server_from_grokbuild(id)?,
            AppType::OpenCode => {
                mcp::remove_server_from_opencode(id)?;
            }
            AppType::OpenClaw => {
                // OpenClaw MCP support is still in development
                log::debug!("OpenClaw MCP support is still in development, skipping remove");
            }
            AppType::Hermes => {
                mcp::remove_server_from_hermes(id)?;
            }
            AppType::Pi => {}
        }
        Ok(())
    }

    /// 手动同步所有启用的 MCP 服务器到对应的应用。
    ///
    /// Best-effort：单个应用投影失败（如 ~/.claude.json 坏 JSON）不阻断
    /// 其余应用——各应用的 live 文件互相独立，一处损坏没有理由让其他
    /// 应用的 MCP 状态陈旧。全部跑完后若有失败，聚合成一个错误上报，
    /// 保留调用方的可见性。
    pub fn sync_all_enabled(state: &AppState) -> Result<(), AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let servers = Self::get_all_servers(state)?;

        let mut failures: Vec<String> = Vec::new();
        for app in AppType::all() {
            if let Err(err) = Self::project_servers_to_app(state, &servers, &app) {
                log::warn!("同步 MCP 到 {app:?} 失败: {err}");
                failures.push(format!("{}: {err}", app.as_str()));
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::Message(format!(
                "部分应用 MCP 同步失败: {}",
                failures.join("; ")
            )))
        }
    }

    /// 只把启用状态投影到单个应用。某个应用的 live 被整体重写后用它做
    /// 定向重投影，避免把无关应用的失败面（如 ~/.claude.json 坏 JSON）
    /// 牵连进目标应用的关键路径。
    pub fn sync_enabled_for_app(state: &AppState, app: &AppType) -> Result<(), AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let servers = Self::get_all_servers(state)?;
        Self::project_servers_to_app(state, &servers, app)
    }

    fn project_servers_to_app(
        state: &AppState,
        servers: &IndexMap<String, McpServer>,
        app: &AppType,
    ) -> Result<(), AppError> {
        if matches!(app, AppType::OpenClaw | AppType::ClaudeDesktop) {
            return Ok(());
        }

        // Codex keeps every MCP entry in one managed TOML table. Project the
        // complete DB snapshot so an empty enabled set also removes stale live
        // entries, including the legacy [mcp.servers] form. Per-entry updates
        // cannot do that when the DB itself contains no rows to iterate.
        if matches!(app, AppType::Codex) {
            let enabled = servers
                .values()
                .filter(|server| server.apps.codex)
                .map(|server| (server.id.clone(), server.server.clone()))
                .collect::<HashMap<_, _>>();
            return mcp::sync_enabled_to_codex_with_ownership(state.db.as_ref(), &enabled);
        }

        for id in servers.keys() {
            Self::project_server_change(state, servers, id, app)?;
        }

        Ok(())
    }

    // ========================================================================
    // 兼容层：支持旧的 v3.6.x 命令（已废弃，将在 v4.0 移除）
    // ========================================================================

    /// [已废弃] 获取指定应用的 MCP 服务器（兼容旧 API）
    #[deprecated(since = "3.7.0", note = "Use get_all_servers instead")]
    pub fn get_servers(
        state: &AppState,
        app: AppType,
    ) -> Result<HashMap<String, serde_json::Value>, AppError> {
        let all_servers = Self::get_all_servers(state)?;
        let mut result = HashMap::new();

        for (id, server) in all_servers {
            if server.apps.is_enabled_for(&app) {
                result.insert(id, server.server);
            }
        }

        Ok(result)
    }

    /// [已废弃] 设置 MCP 服务器在指定应用的启用状态（兼容旧 API）
    #[deprecated(since = "3.7.0", note = "Use toggle_app instead")]
    pub fn set_enabled(
        state: &AppState,
        app: AppType,
        id: &str,
        enabled: bool,
    ) -> Result<bool, AppError> {
        Self::toggle_app(state, id, app, enabled)?;
        Ok(true)
    }

    /// [已废弃] 同步启用的 MCP 到指定应用（兼容旧 API）
    #[deprecated(since = "3.7.0", note = "Use sync_all_enabled instead")]
    pub fn sync_enabled(state: &AppState, app: AppType) -> Result<(), AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let servers = Self::get_all_servers(state)?;

        if matches!(app, AppType::Codex) {
            return Self::project_servers_to_app(state, &servers, &app);
        }

        for server in servers.values() {
            if server.apps.is_enabled_for(&app) {
                Self::sync_server_to_app_no_config(server, &app)?;
            }
        }

        Ok(())
    }

    pub fn import_from_claude(state: &AppState) -> Result<usize, AppError> {
        Self::import_one(state, AppType::Claude, mcp::import_from_claude)
    }

    pub fn import_from_codex(state: &AppState) -> Result<usize, AppError> {
        Self::import_one(state, AppType::Codex, mcp::import_from_codex)
    }

    pub fn import_from_gemini(state: &AppState) -> Result<usize, AppError> {
        Self::import_one(state, AppType::Gemini, mcp::import_from_gemini)
    }

    pub fn import_from_grokbuild(state: &AppState) -> Result<usize, AppError> {
        Self::import_one(state, AppType::GrokBuild, mcp::import_from_grokbuild)
    }

    pub fn import_from_opencode(state: &AppState) -> Result<usize, AppError> {
        Self::import_one(state, AppType::OpenCode, mcp::import_from_opencode)
    }

    pub fn import_from_hermes(state: &AppState) -> Result<usize, AppError> {
        Self::import_one(state, AppType::Hermes, mcp::import_from_hermes)
    }

    fn import_one(
        state: &AppState,
        app: AppType,
        importer: McpImporter,
    ) -> Result<usize, AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        Self::import_from_app(state, &app, importer, &mut None)
    }

    fn import_from_app(
        state: &AppState,
        app: &AppType,
        importer: McpImporter,
        inventory: &mut Option<IndexMap<String, McpServer>>,
    ) -> Result<usize, AppError> {
        let mut config = MultiAppConfig::default();
        if importer(&mut config)? == 0 {
            return Ok(0);
        }
        let Some(discovered) = config.mcp.servers else {
            return Ok(0);
        };
        let inventory = match inventory {
            Some(servers) => servers,
            None => inventory.insert(Self::get_all_servers(state)?),
        };

        let mut new_count = 0;
        for imported in discovered.into_values() {
            let (server, is_new) = match inventory.get(&imported.id) {
                Some(existing) => {
                    if existing.apps.is_enabled_for(app) {
                        continue;
                    }
                    let mut merged = existing.clone();
                    merged.apps.set_enabled_for(app, true);
                    (merged, false)
                }
                None => (imported, true),
            };

            // Import merges into the inventory. The native configs are only sources here.
            state.db.save_mcp_server(&server)?;
            inventory.insert(server.id.clone(), server);
            new_count += usize::from(is_new);
        }

        Ok(new_count)
    }

    /// 从所有支持 MCP 的应用导入服务器，返回新导入的数量。
    ///
    /// Best-effort：单个应用导入失败（如坏 config.toml）不阻断其余应用；
    /// 全部跑完后若有失败，聚合成一个错误上报——历史实现逐应用
    /// `unwrap_or(0)` 吞错，坏文件只会表现为"导入成功 0 个"，用户
    /// 无从得知哪个应用出了问题。
    pub fn import_from_all_apps(state: &AppState) -> Result<usize, AppError> {
        let _guard = MCP_PROJECTION_LOCK.lock()?;
        let mut inventory = None;
        let mut total = 0;
        let mut failures: Vec<String> = Vec::new();

        let importers: [(AppType, McpImporter); 6] = [
            (AppType::Claude, mcp::import_from_claude),
            (AppType::Codex, mcp::import_from_codex),
            (AppType::Gemini, mcp::import_from_gemini),
            (AppType::GrokBuild, mcp::import_from_grokbuild),
            (AppType::OpenCode, mcp::import_from_opencode),
            (AppType::Hermes, mcp::import_from_hermes),
        ];
        for (app, importer) in importers {
            match Self::import_from_app(state, &app, importer, &mut inventory) {
                Ok(count) => total += count,
                Err(err) => {
                    let app = app.as_str();
                    log::warn!("从 {app} 导入 MCP 失败: {err}");
                    failures.push(format!("{app}: {err}"));
                }
            }
        }

        if failures.is_empty() {
            Ok(total)
        } else {
            Err(AppError::Message(format!(
                "已导入 {total} 个，部分应用导入失败: {}",
                failures.join("; ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_config::McpApps;
    use crate::config::TestHomeGuard;
    use serial_test::serial;
    use std::sync::Arc;

    fn write_malformed_claude_config() {
        std::fs::create_dir_all(crate::config::get_claude_config_dir())
            .expect("create Claude config directory");
        std::fs::write(crate::config::get_claude_mcp_path(), b"{")
            .expect("write malformed Claude config");
    }

    fn server(apps: McpApps) -> McpServer {
        McpServer {
            id: "broken-live".to_string(),
            name: "Broken live config test server".to_string(),
            server: serde_json::json!({"command": "echo", "args": ["hello"]}),
            apps,
            description: None,
            homepage: None,
            docs: None,
            tags: Vec::new(),
        }
    }

    fn state() -> AppState {
        AppState::new(Arc::new(
            crate::database::Database::memory().expect("memory database"),
        ))
    }

    #[test]
    #[serial]
    fn import_all_reads_inventory_once_and_skips_unchanged_writes() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _home = TestHomeGuard::new();
        let claude_path = crate::config::get_claude_mcp_path();
        let codex_path = crate::codex_config::get_codex_config_path();
        let claude = r#"{"mcpServers":{"shared":{"type":"stdio","command":"from-claude"}}}"#;
        let codex = "[mcp_servers.shared]\ncommand = 'from-codex'\n";
        for (path, contents) in [(&claude_path, claude), (&codex_path, codex)] {
            std::fs::create_dir_all(path.parent().unwrap()).expect("create config directory");
            std::fs::write(path, contents).expect("seed native MCP config");
        }

        let state = state();
        let reads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        state
            .db
            .conn
            .lock()
            .unwrap()
            .authorizer(Some(move |context: AuthContext<'_>| {
                if matches!(
                    context.action,
                    AuthAction::Read {
                        table_name: "mcp_servers",
                        column_name: "server_config",
                    }
                ) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                Authorization::Allow
            }));
        let changes = || {
            state
                .db
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .expect("read SQLite write count")
        };

        assert_eq!(McpService::import_from_all_apps(&state).unwrap(), 1);
        assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
        let after_import = changes();
        assert_eq!(McpService::import_from_all_apps(&state).unwrap(), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(changes(), after_import);

        let inventory = McpService::get_all_servers(&state).unwrap();
        let shared = &inventory["shared"];
        assert_eq!(inventory.len(), 1);
        assert_eq!(shared.server["command"], "from-claude");
        assert!(shared.apps.claude && shared.apps.codex);
        assert_eq!(std::fs::read_to_string(claude_path).unwrap(), claude);
        assert_eq!(std::fs::read_to_string(codex_path).unwrap(), codex);
    }

    fn seed_profile_server(state: &AppState, id: &str, enabled: bool) {
        let mut row = server(McpApps {
            claude: true,
            codex: enabled,
            ..McpApps::default()
        });
        row.id = id.into();
        state.db.save_mcp_server(&row).expect("seed server");
    }

    fn enabled_codex_servers(servers: &IndexMap<String, McpServer>) -> Vec<String> {
        servers
            .values()
            .filter(|server| server.apps.codex)
            .map(|server| server.id.clone())
            .collect()
    }

    #[test]
    #[serial]
    fn codex_profile_restores_live_if_mcp_receipt_publication_fails() {
        let _home = TestHomeGuard::new();
        std::fs::create_dir_all(crate::codex_config::get_codex_config_dir())
            .expect("create Codex home");
        let path = crate::codex_config::get_codex_config_path();
        std::fs::write(&path, "[mcp_servers.user]\ncommand = 'user'\n")
            .expect("seed Codex Live config");
        let state = state();
        seed_profile_server(&state, "old", true);
        seed_profile_server(&state, "new", false);
        McpService::sync_enabled_for_app(&state, &AppType::Codex).expect("project old selection");
        let before_config = std::fs::read(&path).expect("capture Live config");
        let receipt_key = "codex_mcp_ownership_receipts_v1";
        let before_receipt = state.db.get_setting(receipt_key).expect("read old receipt");
        let target = ["new".into()];

        // The first trigger fails while staging the receipt. The second allows the
        // receipt and Live writes, then fails when SQLite commits the transaction.
        for (trigger, expected) in [
            (
                "CREATE TRIGGER fail_mcp_receipt BEFORE INSERT ON settings
                 WHEN NEW.key = 'codex_mcp_ownership_receipts_v1'
                 BEGIN SELECT RAISE(ABORT, 'fixture receipt write failure'); END;",
                "fixture receipt write failure",
            ),
            (
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE receipt_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE deferred_receipt_failure (
                     parent_id INTEGER REFERENCES receipt_parent(id) DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER fail_mcp_receipt AFTER INSERT ON settings
                 WHEN NEW.key = 'codex_mcp_ownership_receipts_v1'
                 BEGIN INSERT INTO deferred_receipt_failure VALUES (1); END;",
                "FOREIGN KEY constraint failed",
            ),
        ] {
            state
                .db
                .conn
                .lock()
                .unwrap()
                .execute_batch(trigger)
                .unwrap();
            let warnings =
                McpService::apply_profile_servers(&state, &AppType::Codex, &target, false)
                    .expect("apply profile with receipt failure");
            assert_eq!(warnings.len(), 2);
            assert!(
                warnings.iter().all(|warning| warning.contains(expected)),
                "{warnings:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before_config);
            assert_eq!(state.db.get_setting(receipt_key).unwrap(), before_receipt);
            let saved = state.db.get_all_mcp_servers().expect("read MCP flags");
            assert_eq!(enabled_codex_servers(&saved), ["old"]);
            state
                .db
                .conn
                .lock()
                .unwrap()
                .execute_batch("DROP TRIGGER fail_mcp_receipt;")
                .unwrap();
        }

        let warnings = McpService::apply_profile_servers(&state, &AppType::Codex, &target, false)
            .expect("retry profile");
        assert!(warnings.is_empty(), "{warnings:?}");
        let saved = state.db.get_all_mcp_servers().expect("read MCP flags");
        assert_eq!(enabled_codex_servers(&saved), ["new"]);
        let config = std::fs::read_to_string(&path).expect("read Live config after retry");
        assert!(config.contains("[mcp_servers.user]"));
        assert!(config.contains("[mcp_servers.new]"));
        assert!(!config.contains("[mcp_servers.old]"));
        let receipt = state.db.get_setting(receipt_key).unwrap().unwrap();
        assert!(receipt.contains("new"));
        assert!(!receipt.contains("old"));
    }

    #[test]
    fn codex_profile_projects_once_for_any_number_of_changes() {
        for row_count in [2, 64] {
            let state = state();
            let desired_ids = (0..row_count)
                .filter(|index| index % 2 == 0)
                .map(|index| format!("server-{index:03}"))
                .collect::<Vec<_>>();
            for index in 0..row_count {
                seed_profile_server(&state, &format!("server-{index:03}"), index % 2 == 1);
            }

            for (expected_projections, expected_commits) in [(1, row_count), (0, 0)] {
                let mut snapshots = 0;
                let mut projections = 0;
                let mut commits = 0;
                let warnings = McpService::apply_selection_with(
                    &AppType::Codex,
                    McpSelection::Profile {
                        target_ids: &desired_ids,
                        project_after_provider_switch: false,
                    },
                    || {
                        snapshots += 1;
                        state.db.get_all_mcp_servers()
                    },
                    |servers, id| {
                        assert!(id.is_none());
                        assert_eq!(enabled_codex_servers(servers), desired_ids);
                        projections += 1;
                        Ok(())
                    },
                    |id, enabled| {
                        commits += 1;
                        state
                            .db
                            .update_mcp_server_app_enabled(id, &AppType::Codex, enabled)
                            .map(|_| ())
                    },
                )
                .expect("apply profile");

                assert!(warnings.is_empty());
                assert_eq!(snapshots, 1);
                assert_eq!(projections, expected_projections);
                assert_eq!(commits, expected_commits);
                let saved = state.db.get_all_mcp_servers().expect("read saved flags");
                assert_eq!(enabled_codex_servers(&saved), desired_ids);
                assert!(saved.values().all(|server| server.apps.claude));
            }
        }
    }

    #[test]
    fn codex_profile_reverts_only_failed_writes_in_its_projection() {
        let state = state();
        seed_profile_server(&state, "broken", true);
        seed_profile_server(&state, "healthy", false);
        let mut projections = Vec::new();
        let warnings = McpService::apply_selection_with(
            &AppType::Codex,
            McpSelection::Profile {
                target_ids: &["healthy".into(), "missing".into()],
                project_after_provider_switch: false,
            },
            || state.db.get_all_mcp_servers(),
            |servers, id| {
                assert!(id.is_none());
                projections.push(enabled_codex_servers(servers));
                Ok(())
            },
            |id, enabled| {
                if id == "broken" {
                    return Err(AppError::Database("simulated write failure".into()));
                }
                state
                    .db
                    .update_mcp_server_app_enabled(id, &AppType::Codex, enabled)
                    .map(|_| ())
            },
        )
        .expect("apply profile")
        .into_iter()
        .map(McpSelectionWarning::into_message)
        .collect::<Vec<_>>();

        let saved = state.db.get_all_mcp_servers().expect("read saved flags");
        assert_eq!(projections[0], ["healthy"]);
        assert_eq!(projections.len(), 2);
        assert_eq!(projections[1], ["broken", "healthy"]);
        assert_eq!(projections[1], enabled_codex_servers(&saved));
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("MCP 'missing' no longer exists"));
        assert!(warnings[1].contains("toggle MCP 'broken' -> false failed"));
    }

    #[test]
    fn codex_profile_recovers_valid_changes_after_a_projection_conflict() {
        let state = state();
        seed_profile_server(&state, "broken", false);
        seed_profile_server(&state, "healthy", false);
        let mut snapshots = 0;
        let mut projections = Vec::new();
        let warnings = McpService::apply_selection_with(
            &AppType::Codex,
            McpSelection::Profile {
                target_ids: &["broken".into(), "healthy".into()],
                project_after_provider_switch: false,
            },
            || {
                snapshots += 1;
                state.db.get_all_mcp_servers()
            },
            |servers, id| {
                projections.push(id.map(str::to_owned));
                if servers["broken"].apps.codex {
                    return Err(AppError::McpValidation(
                        "simulated ownership conflict".into(),
                    ));
                }
                assert_eq!(enabled_codex_servers(servers), ["healthy"]);
                Ok(())
            },
            |id, enabled| {
                assert_eq!(id, "healthy");
                state
                    .db
                    .update_mcp_server_app_enabled(id, &AppType::Codex, enabled)
                    .map(|_| ())
            },
        )
        .expect("apply profile")
        .into_iter()
        .map(McpSelectionWarning::into_message)
        .collect::<Vec<_>>();

        assert_eq!(snapshots, 1);
        assert_eq!(
            projections,
            [None, Some("broken".into()), Some("healthy".into())]
        );
        let saved = state.db.get_all_mcp_servers().expect("read saved flags");
        assert_eq!(enabled_codex_servers(&saved), ["healthy"]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("toggle MCP 'broken' -> true failed"));
    }

    #[test]
    fn codex_bulk_toggle_loads_and_projects_once_for_many_requested_servers() {
        for row_count in [2, 64] {
            let state = state();
            let server_ids = (0..row_count)
                .map(|index| format!("server-{index:03}"))
                .collect::<Vec<_>>();
            for id in &server_ids {
                seed_profile_server(&state, id, false);
            }
            seed_profile_server(&state, "untouched", true);

            for enabled in [true, false] {
                let mut snapshots = 0;
                let mut projections = 0;
                let mut commits = 0;
                let mut expected = if enabled {
                    server_ids.clone()
                } else {
                    Vec::new()
                };
                expected.push("untouched".to_string());

                let warnings = McpService::apply_selection_with(
                    &AppType::Codex,
                    McpSelection::Toggle {
                        server_ids: &server_ids,
                        enabled,
                    },
                    || {
                        snapshots += 1;
                        state.db.get_all_mcp_servers()
                    },
                    |servers, id| {
                        projections += 1;
                        assert!(id.is_none());
                        assert_eq!(enabled_codex_servers(servers), expected);
                        Ok(())
                    },
                    |id, enabled| {
                        commits += 1;
                        state
                            .db
                            .update_mcp_server_app_enabled(id, &AppType::Codex, enabled)
                            .map(|_| ())
                    },
                )
                .expect("bulk toggle");
                let result = McpService::bulk_toggle_result(server_ids.clone(), warnings);
                assert_eq!(result.succeeded, server_ids);
                assert!(result.failed.is_empty());
                assert_eq!(snapshots, 1);
                assert_eq!(projections, 1);
                assert_eq!(commits, row_count);
                let saved = state.db.get_all_mcp_servers().expect("read saved flags");
                assert_eq!(enabled_codex_servers(&saved), expected);
                assert!(saved.values().all(|server| server.apps.claude));
            }
        }
    }

    #[test]
    fn codex_bulk_toggle_reports_only_the_conflicting_server() {
        let state = state();
        seed_profile_server(&state, "broken", false);
        seed_profile_server(&state, "healthy", false);
        let server_ids = vec!["broken".to_string(), "healthy".to_string()];
        let warnings = McpService::apply_selection_with(
            &AppType::Codex,
            McpSelection::Toggle {
                server_ids: &server_ids,
                enabled: true,
            },
            || state.db.get_all_mcp_servers(),
            |servers, _| {
                if servers["broken"].apps.codex {
                    return Err(AppError::McpValidation("MCP ownership conflict".into()));
                }
                assert_eq!(enabled_codex_servers(servers), ["healthy"]);
                Ok(())
            },
            |id, enabled| {
                assert_eq!(id, "healthy");
                state
                    .db
                    .update_mcp_server_app_enabled(id, &AppType::Codex, enabled)
                    .map(|_| ())
            },
        )
        .expect("bulk toggle");
        let result = McpService::bulk_toggle_result(server_ids, warnings);

        assert_eq!(result.succeeded, ["healthy"]);
        assert_eq!(result.failed.len(), 1);
        assert_eq!(result.failed[0].item, "broken");
        assert!(result.failed[0].error.contains("MCP ownership conflict"));
        let saved = state.db.get_all_mcp_servers().expect("read saved flags");
        assert_eq!(enabled_codex_servers(&saved), ["healthy"]);
    }

    #[test]
    #[serial]
    fn failed_upsert_preserves_the_database_row_and_restores_codex_projection() {
        let _home = TestHomeGuard::new();
        write_malformed_claude_config();
        std::fs::create_dir_all(crate::codex_config::get_codex_config_dir())
            .expect("create Codex config directory");
        let state = state();
        let previous = server(McpApps {
            codex: true,
            ..McpApps::default()
        });
        state.db.save_mcp_server(&previous).expect("seed server");
        McpService::sync_enabled_for_app(&state, &AppType::Codex).expect("seed Codex projection");

        let mut attempted = previous.clone();
        attempted.name = "new name".to_string();
        attempted.apps.codex = false;
        attempted.apps.claude = true;
        assert!(McpService::upsert_server(&state, attempted).is_err());

        assert_eq!(
            state
                .db
                .get_all_mcp_servers()
                .expect("read servers")
                .get(&previous.id)
                .map(|server| (&server.name, &server.server, &server.apps)),
            Some((&previous.name, &previous.server, &previous.apps))
        );
        let live = crate::codex_config::read_and_validate_codex_config_text()
            .expect("read restored Codex config")
            .parse::<toml::Table>()
            .expect("parse restored Codex config");
        let servers = live
            .get("mcp_servers")
            .and_then(toml::Value::as_table)
            .expect("restored MCP server table");
        assert_eq!(
            servers
                .get(&previous.id)
                .and_then(|server| server.get("command"))
                .and_then(toml::Value::as_str),
            Some("echo")
        );
    }

    #[test]
    #[serial]
    fn failed_delete_restores_the_deleted_database_row() {
        let _home = TestHomeGuard::new();
        write_malformed_claude_config();
        let state = state();
        let previous = server(McpApps {
            claude: true,
            ..McpApps::default()
        });
        state.db.save_mcp_server(&previous).expect("seed server");

        assert!(McpService::delete_server(&state, &previous.id).is_err());
        assert_eq!(
            state
                .db
                .get_all_mcp_servers()
                .expect("read servers")
                .get(&previous.id)
                .map(|server| &server.apps),
            Some(&previous.apps)
        );
    }

    #[test]
    #[serial]
    fn failed_toggle_restores_the_previous_app_flag() {
        let _home = TestHomeGuard::new();
        write_malformed_claude_config();
        let state = state();
        let previous = server(McpApps::default());
        state.db.save_mcp_server(&previous).expect("seed server");

        assert!(McpService::toggle_app(&state, &previous.id, AppType::Claude, true).is_err());
        assert_eq!(
            state
                .db
                .get_all_mcp_servers()
                .expect("read servers")
                .get(&previous.id)
                .map(|server| server.apps.claude),
            Some(false)
        );
    }

    #[test]
    #[serial]
    #[allow(deprecated)]
    fn deprecated_codex_sync_removes_managed_entries_when_no_rows_are_enabled() {
        let _home = TestHomeGuard::new();
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create Codex config directory");
        let config_path = crate::codex_config::get_codex_config_path();
        std::fs::write(&config_path, "[mcp_servers.user]\ncommand = \"user\"\n")
            .expect("seed Codex config");

        let state = state();
        let previous = server(McpApps {
            codex: true,
            ..McpApps::default()
        });
        state.db.save_mcp_server(&previous).expect("seed server");
        McpService::sync_enabled(&state, AppType::Codex).expect("seed managed Codex MCP");

        state
            .db
            .update_mcp_server_app_enabled(&previous.id, &AppType::Codex, false)
            .expect("disable Codex MCP row");
        McpService::sync_enabled(&state, AppType::Codex).expect("remove managed Codex MCP");

        let written = std::fs::read_to_string(config_path)
            .expect("read Codex config")
            .parse::<toml::Table>()
            .expect("parse Codex config");
        let servers = written
            .get("mcp_servers")
            .and_then(toml::Value::as_table)
            .expect("MCP server table");
        assert!(!servers.contains_key(&previous.id));
        assert!(servers.contains_key("user"));
    }
}
