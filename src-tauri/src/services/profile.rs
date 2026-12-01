//! 项目 Profile 编排服务
//!
//! Profile 是**全应用共享的项目实体**（用户拥有的项目就那几个），payload
//! 按 app 分槽存配置快照（供应商 / MCP / Skills / Prompt）。快照与应用
//! 均**按分组（scope）操作**：Claude Code 与 Codex 的工作目录往往不同
//! （各在各的项目里），因此各组独立指向自己的当前项目、只拍/只应用组内
//! 槽位，互不牵连；重命名/删除作用于共享实体本身。
//! 应用（apply）时复用现有切换原语批量落地：
//! - 供应商：`ProviderService::switch`（内建代理接管热切换与接管下禁切官方）
//! - MCP：`McpService::apply_profile_servers`（按应用应用 MCP 快照）
//! - Skills：`SkillService::toggle_app`（改标志 + 单 skill 物化）
//! - Prompt：`PromptService::select_profile_prompt`（互斥激活 + 原子写 live）
//!
//! apply 为 best-effort：单项失败收集为 warning 继续，不整体回滚。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::app_config::AppType;
use crate::database::Profile;
use crate::error::AppError;
use crate::services::provider::block_on_tauri_runtime;
use crate::services::{McpService, PromptService, ProviderService, SkillService};
use crate::store::AppState;

/// Profile 操作的应用分组：项目实体全应用共享，但快照/应用/当前指针按组进行。
///
/// Claude Code 与 Claude Desktop 的供应商在 cc-switch 中是独立切换的，
/// 因此各自拥有独立的项目分组。两者 live 文件零交集
///（`~/.claude` / `Application Support/Claude-3p`），分组切换互不干扰。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileScope {
    Claude,
    #[serde(rename = "claude-desktop")]
    ClaudeDesktop,
    Codex,
}

impl ProfileScope {
    /// 全部分组（扩展新分组时同步扩展 apps/for_app 与前端 scope.ts 镜像）
    pub const ALL: [ProfileScope; 3] = [
        ProfileScope::Claude,
        ProfileScope::ClaudeDesktop,
        ProfileScope::Codex,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ProfileScope::Claude => "claude",
            ProfileScope::ClaudeDesktop => "claude-desktop",
            ProfileScope::Codex => "codex",
        }
    }

    pub fn parse(value: &str) -> Result<Self, AppError> {
        match value {
            "claude" => Ok(ProfileScope::Claude),
            "claude-desktop" => Ok(ProfileScope::ClaudeDesktop),
            "codex" => Ok(ProfileScope::Codex),
            other => Err(AppError::InvalidInput(format!(
                "Unknown profile scope: {other}"
            ))),
        }
    }

    /// 组内受管应用（快照与 apply 只作用于这些 app 的槽位）
    pub fn apps(&self) -> &'static [AppType] {
        match self {
            ProfileScope::Claude => &[AppType::Claude],
            ProfileScope::ClaudeDesktop => &[AppType::ClaudeDesktop],
            ProfileScope::Codex => &[AppType::Codex],
        }
    }

    /// 应用页 → 所属分组（Profile 不支持的应用返回 None）
    pub fn for_app(app: &AppType) -> Option<Self> {
        match app {
            AppType::Claude => Some(ProfileScope::Claude),
            AppType::ClaudeDesktop => Some(ProfileScope::ClaudeDesktop),
            AppType::Codex => Some(ProfileScope::Codex),
            _ => None,
        }
    }
}

/// 按 app 分槽的载荷容器；字段名与 AppType 的 serde 形式一致
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerApp<T> {
    pub claude: T,
    #[serde(rename = "claude-desktop")]
    pub claude_desktop: T,
    pub codex: T,
}

impl<T> PerApp<T> {
    pub fn get(&self, app: &AppType) -> Option<&T> {
        match app {
            AppType::Claude => Some(&self.claude),
            AppType::ClaudeDesktop => Some(&self.claude_desktop),
            AppType::Codex => Some(&self.codex),
            _ => None,
        }
    }

    pub fn get_mut(&mut self, app: &AppType) -> Option<&mut T> {
        match app {
            AppType::Claude => Some(&mut self.claude),
            AppType::ClaudeDesktop => Some(&mut self.claude_desktop),
            AppType::Codex => Some(&mut self.codex),
            _ => None,
        }
    }
}

/// Profile 的 JSON 快照结构（与前端 TS 类型严格对应）
///
/// 所有槽位都是 Option：None = 该侧从未拍过快照（应用时不动），
/// 与"拍到的就是空集/无激活项"（Some(空)，应用时清空启用）严格区分——
/// 在 Codex 页选中一个只在 Claude 页建过的项目不能误清 Codex 的启用状态。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfilePayload {
    /// 每 app 的当前供应商 id
    pub providers: PerApp<Option<String>>,
    /// 每 app 启用的 MCP server id 集合
    pub mcp: PerApp<Option<Vec<String>>>,
    /// 每 app 启用的 Skill id 集合
    pub skills: PerApp<Option<Vec<String>>>,
    /// 每 app 激活的 prompt id
    pub prompts: PerApp<Option<String>>,
}

impl ProfilePayload {
    /// 用另一份快照覆盖本载荷中某分组的槽位，其余分组原样保留
    /// （"以当前状态更新"只更新发起页所属分组，避免把别的应用
    /// 正处于其他项目的状态串进来）
    pub fn merge_scope_from(&mut self, other: &ProfilePayload, scope: ProfileScope) {
        for app in scope.apps() {
            if let (Some(dst), Some(src)) = (self.providers.get_mut(app), other.providers.get(app))
            {
                *dst = src.clone();
            }
            if let (Some(dst), Some(src)) = (self.mcp.get_mut(app), other.mcp.get(app)) {
                *dst = src.clone();
            }
            if let (Some(dst), Some(src)) = (self.skills.get_mut(app), other.skills.get(app)) {
                *dst = src.clone();
            }
            if let (Some(dst), Some(src)) = (self.prompts.get_mut(app), other.prompts.get(app)) {
                *dst = src.clone();
            }
        }
    }

    /// 某分组是否拍过快照（任一槽位非 None 即视为拍过）
    pub fn scope_captured(&self, scope: ProfileScope) -> bool {
        scope.apps().iter().any(|app| {
            self.providers.get(app).is_some_and(|s| s.is_some())
                || self.mcp.get(app).is_some_and(|s| s.is_some())
                || self.skills.get(app).is_some_and(|s| s.is_some())
                || self.prompts.get(app).is_some_and(|s| s.is_some())
        })
    }
}

/// 计算从当前启用状态到目标集合的最小 toggle 集
///
/// 返回 (需要执行的 (id, enabled) 列表, payload 中已不存在于 DB 的悬空 id 列表)
fn plan_toggles(
    current: &[(String, bool)],
    target_ids: &[String],
) -> (Vec<(String, bool)>, Vec<String>) {
    let existing: HashSet<&str> = current.iter().map(|(id, _)| id.as_str()).collect();
    let target: HashSet<&str> = target_ids.iter().map(|s| s.as_str()).collect();

    let toggles = current
        .iter()
        .filter(|(id, enabled)| target.contains(id.as_str()) != *enabled)
        .map(|(id, enabled)| (id.clone(), !enabled))
        .collect();

    let dangling = target_ids
        .iter()
        .filter(|id| !existing.contains(id.as_str()))
        .cloned()
        .collect();

    (toggles, dangling)
}

pub struct ProfileService;

impl ProfileService {
    fn lock_codex_projection_owner(state: &AppState) -> tokio::sync::OwnedMutexGuard<()> {
        block_on_tauri_runtime(
            state
                .proxy_service
                .lock_switch_for_app(AppType::Codex.as_str()),
        )
    }

    /// 抓取分组内应用的当前配置状态生成快照（组外槽位保持默认值）
    pub fn snapshot_current(
        state: &AppState,
        scope: ProfileScope,
    ) -> Result<ProfilePayload, AppError> {
        let mut payload = ProfilePayload::default();
        let mcp_servers = state.db.get_all_mcp_servers()?;
        let skills = state.db.get_all_installed_skills()?;

        for app in scope.apps().iter() {
            if let Some(slot) = payload.providers.get_mut(app) {
                *slot = crate::settings::get_effective_current_provider(&state.db, app)?;
            }
            if let Some(slot) = payload.mcp.get_mut(app) {
                *slot = Some(
                    mcp_servers
                        .values()
                        .filter(|s| s.apps.is_enabled_for(app))
                        .map(|s| s.id.clone())
                        .collect(),
                );
            }
            if let Some(slot) = payload.skills.get_mut(app) {
                *slot = Some(
                    skills
                        .values()
                        .filter(|s| s.apps.is_enabled_for(app))
                        .map(|s| s.id.clone())
                        .collect(),
                );
            }
            if let Some(slot) = payload.prompts.get_mut(app) {
                *slot = state
                    .db
                    .get_prompts(app.as_str())?
                    .values()
                    .find(|p| p.enabled)
                    .map(|p| p.id.clone());
            }
        }
        Ok(payload)
    }

    /// Keep the active project's captured Provider slot aligned with a
    /// successful device-level switch without resnapshotting unrelated state.
    ///
    /// A `None` Provider slot means that this profile has never captured the
    /// scope, so switching outside profile application must not silently create
    /// ownership for it. MCP, Skills, and Prompt snapshots are intentionally
    /// left byte-for-byte equivalent after serde normalization.
    pub(crate) fn update_current_provider_snapshot(
        state: &AppState,
        scope: ProfileScope,
        provider_id: &str,
    ) -> Result<(), AppError> {
        let Some(profile_id) = state.db.get_current_profile_id(scope.as_str())? else {
            return Ok(());
        };
        let mut profile = state
            .db
            .get_profile(&profile_id)?
            .ok_or_else(|| AppError::InvalidInput(format!("Profile not found: {profile_id}")))?;
        let mut payload: ProfilePayload = serde_json::from_str(&profile.payload)
            .map_err(|e| AppError::Config(format!("解析 profile payload 失败: {e}")))?;

        let mut changed = false;
        for app in scope.apps() {
            let Some(slot) = payload.providers.get_mut(app) else {
                continue;
            };
            if slot.is_some() && slot.as_deref() != Some(provider_id) {
                *slot = Some(provider_id.to_string());
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }

        profile.payload = serde_json::to_string(&payload)
            .map_err(|e| AppError::Config(format!("序列化 profile payload 失败: {e}")))?;
        profile.updated_at = Some(chrono::Utc::now().timestamp());
        state.db.save_profile(&profile)
    }

    /// 列出所有项目（项目实体全应用共享，current 标记按分组单独读取）
    pub fn list(state: &AppState) -> Result<Vec<Profile>, AppError> {
        state.db.get_all_profiles()
    }

    /// 创建新项目：只拍发起页所属分组的当前状态，其余分组槽位留 None
    /// （其他应用可能正处于别的项目，不能替用户拍进来）
    pub fn create(state: &AppState, name: &str, scope: ProfileScope) -> Result<Profile, AppError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::InvalidInput("Profile name is empty".to_string()));
        }
        let payload = Self::snapshot_current(state, scope)?;
        let now = chrono::Utc::now().timestamp();
        let profile = Profile {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            payload: serde_json::to_string(&payload)
                .map_err(|e| AppError::Config(format!("序列化 profile payload 失败: {e}")))?,
            sort_order: None,
            created_at: Some(now),
            updated_at: Some(now),
        };
        state.db.save_profile(&profile)?;
        Ok(profile)
    }

    /// 更新项目：重命名（作用于共享实体）和/或以当前状态重拍快照
    /// （resnapshot 只覆盖 scope 分组的槽位，其余分组原样保留；
    /// 快照重拍仅由 [`Self::apply`] 切换前的自动保存触发，UI 不再暴露手动入口）
    pub fn update(
        state: &AppState,
        id: &str,
        name: Option<String>,
        resnapshot: bool,
        scope: Option<ProfileScope>,
    ) -> Result<Profile, AppError> {
        let mut profile = state
            .db
            .get_profile(id)?
            .ok_or_else(|| AppError::InvalidInput(format!("Profile not found: {id}")))?;

        if let Some(name) = name {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(AppError::InvalidInput("Profile name is empty".to_string()));
            }
            profile.name = name;
        }
        if resnapshot {
            let scope = scope.ok_or_else(|| {
                AppError::InvalidInput("Resnapshot requires a profile scope".to_string())
            })?;
            let mut payload: ProfilePayload = serde_json::from_str(&profile.payload)
                .map_err(|e| AppError::Config(format!("解析 profile payload 失败: {e}")))?;
            payload.merge_scope_from(&Self::snapshot_current(state, scope)?, scope);
            profile.payload = serde_json::to_string(&payload)
                .map_err(|e| AppError::Config(format!("序列化 profile payload 失败: {e}")))?;
        }
        profile.updated_at = Some(chrono::Utc::now().timestamp());
        state.db.save_profile(&profile)?;
        Ok(profile)
    }

    pub fn clear_current(state: &AppState, scope: ProfileScope) -> Result<(), AppError> {
        let _codex_switch_guard =
            (scope == ProfileScope::Codex).then(|| Self::lock_codex_projection_owner(state));
        state.db.set_current_profile_id(scope.as_str(), None)
    }

    /// 删除项目；若删除的是某分组当前激活项目，一并清除该分组的激活标记
    pub fn delete(state: &AppState, id: &str) -> Result<(), AppError> {
        // A profile can be selected by Codex until its row is deleted. Hold
        // the lock before deletion and through clearing its current markers.
        let _codex_switch_guard = Self::lock_codex_projection_owner(state);
        state.db.delete_profile(id).map(|_| ())
    }

    /// Profile apply already holds the switch lock for Codex.
    fn apply_provider(
        state: &AppState,
        app: &AppType,
        target_id: Option<&str>,
        deferred_mcp: Option<&mut bool>,
        warnings: &mut Vec<String>,
    ) -> Result<(), AppError> {
        let app_str = app.as_str();
        let is_codex = *app == AppType::Codex;
        let target = target_id
            .map(|id| state.db.get_provider_by_id(id, app_str))
            .transpose()?
            .flatten();

        // A healthy Codex takeover can switch directly to the destination Router.
        // Restoring the outgoing backup first would publish its inline catalog and
        // briefly expose the outgoing provider before the destination is activated.
        let keep_takeover = target.as_ref().is_some_and(|provider| {
            ProviderService::is_codex_schema_v2_router(app, provider)
                && ProviderService::codex_provider_requires_local_proxy(provider)
                && block_on_tauri_runtime(
                    state
                        .proxy_service
                        .can_hot_switch_codex_for_profile_apply_locked(),
                )
        });
        if !keep_takeover {
            if let Err(e) = state.proxy_service.disable_takeover_for_app_sync(app) {
                warnings.push(format!(
                    "[{app_str}] auto-disable proxy takeover before profile switch failed: {e}"
                ));
            }
        }

        let Some(target_id) = target_id else {
            return Ok(());
        };
        let Some(target) = target else {
            warnings.push(format!(
                "[{app_str}] provider '{target_id}' no longer exists, skipped"
            ));
            return Ok(());
        };

        let current = crate::settings::get_effective_current_provider(&state.db, app)?;
        // Applying the same Codex Router or Chat provider can still change its
        // live projection or restore its required takeover after the release path.
        if current.as_deref() != Some(target_id)
            || (is_codex && ProviderService::codex_provider_requires_local_proxy(&target))
        {
            let result = if is_codex {
                ProviderService::switch_for_codex_profile_locked(state, target_id, deferred_mcp)
            } else {
                ProviderService::switch(state, app.clone(), target_id)
            };
            match result {
                Ok(result) => warnings.extend(result.warnings),
                Err(e) => warnings.push(format!(
                    "[{app_str}] switch provider '{target_id}' failed: {e}"
                )),
            }
        }
        Ok(())
    }

    /// 应用项目快照（best-effort，返回 warnings）
    ///
    /// 只作用于发起页所属分组内的应用，不碰其他分组的配置与 current 标记。
    /// 该分组从未拍过快照时不改动任何配置，仅标记 current 并返回提示
    /// （下次从该项目切走时，自动保存会补拍该侧快照）。
    ///
    /// **切换前会自动保存旧项目**：若当前分组已绑定到另一个项目，先把当前
    /// 状态写入那个旧项目（仅当前分组槽位），再加载目标项目。这样切走后
    /// 旧项目仍保留离开时的配置，回来时状态一致。自动保存失败时作为 warning
    /// 继续，不阻塞切换。
    ///
    /// 应用指定项目的快照到当前分组内的所有应用。
    ///
    pub fn apply(
        state: &AppState,
        profile_id: &str,
        scope: ProfileScope,
    ) -> Result<Vec<String>, AppError> {
        // Refresh and reproject resolve the active Router under this lock. Keep
        // the workspace marker and its provider switch in the same critical section.
        let _codex_switch_guard =
            (scope == ProfileScope::Codex).then(|| Self::lock_codex_projection_owner(state));
        let mut warnings = Vec::new();

        // 自动保存旧项目当前状态（仅当前分组），失败不阻塞切换
        if let Some(current_id) = state.db.get_current_profile_id(scope.as_str())? {
            if current_id != profile_id {
                if let Err(e) = Self::update(state, &current_id, None, true, Some(scope)) {
                    warnings.push(format!(
                        "autosave profile '{current_id}' before switch failed: {e}"
                    ));
                }
            }
        }

        let profile = state
            .db
            .get_profile(profile_id)?
            .ok_or_else(|| AppError::InvalidInput(format!("Profile not found: {profile_id}")))?;
        let payload: ProfilePayload = serde_json::from_str(&profile.payload)
            .map_err(|e| AppError::Config(format!("解析 profile payload 失败: {e}")))?;

        if !payload.scope_captured(scope) {
            warnings.push(format!(
                "no {} configuration captured in this project yet; marked as current without changes (it will be saved automatically when you switch away)",
                scope.as_str()
            ));
        }

        // Subsequent snapshot updates belong to the selected workspace. The
        // committed provider continues to own live output if a switch fails.
        state
            .db
            .set_current_profile_id(scope.as_str(), Some(profile_id))?;

        for app in scope.apps().iter() {
            let app_str = app.as_str();
            let target_mcp = payload.mcp.get(app).and_then(Option::as_deref);
            let mut deferred_mcp = false;
            Self::apply_provider(
                state,
                app,
                payload.providers.get(app).and_then(Option::as_deref),
                (*app == AppType::Codex && target_mcp.is_some()).then_some(&mut deferred_mcp),
                &mut warnings,
            )?;

            if let Some(target_ids) = target_mcp {
                warnings.extend(McpService::apply_profile_servers(
                    state,
                    app,
                    target_ids,
                    deferred_mcp,
                )?);
            }

            // Skills diff（SkillService 返回 anyhow::Result，收进 warning）
            if let Some(Some(target_ids)) = payload.skills.get(app) {
                let skills = state.db.get_all_installed_skills()?;
                let current: Vec<(String, bool)> = skills
                    .values()
                    .map(|s| (s.id.clone(), s.apps.is_enabled_for(app)))
                    .collect();
                let (toggles, dangling) = plan_toggles(&current, target_ids);
                for id in dangling {
                    warnings.push(format!(
                        "[{app_str}] skill '{id}' no longer exists, skipped"
                    ));
                }
                for (id, enabled) in toggles {
                    if let Err(e) = SkillService::toggle_app(&state.db, &id, app, enabled) {
                        warnings.push(format!(
                            "[{app_str}] toggle skill '{id}' -> {enabled} failed: {e}"
                        ));
                    }
                }
            }

            // Prompt（None = 不动；已激活则幂等跳过，避免无谓的文件写与备份）
            if let Some(Some(target_prompt)) = payload.prompts.get(app) {
                match PromptService::select_profile_prompt(state, app, target_prompt) {
                    Ok(false) => warnings.push(format!(
                        "[{app_str}] prompt '{target_prompt}' no longer exists, skipped"
                    )),
                    Ok(true) => {}
                    Err(error) => warnings.push(format!(
                        "[{app_str}] enable prompt '{target_prompt}' failed: {error}"
                    )),
                }
            }
        }

        Ok(warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_config::{
        codex_catalog_publication_count, get_codex_model_catalog_path, read_codex_live_settings,
        write_codex_live_atomic,
    };
    use crate::codex_multirouter::projection::{read_projection_status, ProjectionState};
    use crate::config::{read_json_file, TestHomeGuard};
    use crate::database::{Database, Profile};
    use crate::provider::{Provider, ProviderMeta};
    use serde_json::{json, Value};
    use serial_test::serial;
    use std::sync::Arc;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_payload_serde_roundtrip() {
        let payload = ProfilePayload {
            providers: PerApp {
                claude: Some("p1".into()),
                claude_desktop: Some("d1".into()),
                codex: None,
            },
            mcp: PerApp {
                claude: Some(ids(&["m1", "m2"])),
                claude_desktop: Some(vec![]),
                codex: None,
            },
            skills: PerApp {
                claude: Some(vec![]),
                claude_desktop: Some(vec![]),
                codex: Some(ids(&["s1"])),
            },
            prompts: PerApp {
                claude: None,
                claude_desktop: None,
                codex: Some("pr1".into()),
            },
        };
        let json = serde_json::to_string(&payload).unwrap();
        // per-app key 必须与 AppType 的 serde 形式一致（claude-desktop 是连字符）
        assert!(json.contains("\"claude\""));
        assert!(json.contains("\"claude-desktop\""));
        assert!(json.contains("\"codex\""));
        let back: ProfilePayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, payload);
    }

    #[tokio::test]
    #[serial]
    async fn profile_ownership_writes_hold_the_codex_switch_lock() {
        let _home = TestHomeGuard::new();
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_profile(&Profile {
            id: "profile-new".into(),
            name: "New profile".into(),
            payload: "{}".into(),
            sort_order: None,
            created_at: None,
            updated_at: None,
        })
        .expect("save profile");
        db.set_current_profile_id("claude", Some("profile-new"))
            .expect("select shared profile for Claude");
        let state = Arc::new(AppState::new(db.clone()));
        let observed_state = Arc::downgrade(&state);
        let (owner_written, write_observed) = std::sync::mpsc::channel();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TABLE observed_codex_owner_write (id INTEGER PRIMARY KEY);
                 CREATE TRIGGER observe_codex_owner_write AFTER INSERT ON settings
                 WHEN NEW.key = 'current_profile_id_codex' AND NEW.value = 'profile-new'
                 BEGIN INSERT INTO observed_codex_owner_write (id) VALUES (NULL); END;
                 CREATE TRIGGER observe_codex_owner_clear AFTER DELETE ON settings
                 WHEN OLD.key = 'current_profile_id_codex' AND OLD.value = 'profile-new'
                 BEGIN INSERT INTO observed_codex_owner_write (id) VALUES (NULL); END;
                 CREATE TRIGGER observe_active_profile_delete AFTER DELETE ON profiles
                 WHEN OLD.id = 'profile-new'
                 BEGIN INSERT INTO observed_codex_owner_write (id) VALUES (NULL); END;",
            )
            .expect("observe Codex owner writes");
            conn.update_hook(Some(
                move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table == "observed_codex_owner_write" {
                        let state = observed_state.upgrade().expect("observe live test state");
                        owner_written
                            .send(block_on_tauri_runtime(
                                state.proxy_service.is_switch_in_progress_for_app("codex"),
                            ))
                            .expect("record lock state");
                    }
                },
            ));
        }

        ProfileService::apply(&state, "profile-new", ProfileScope::Codex)
            .expect("apply new profile");

        assert_eq!(write_observed.try_recv(), Ok(true));
        assert_eq!(
            db.get_current_profile_id("codex").unwrap().as_deref(),
            Some("profile-new")
        );

        ProfileService::clear_current(&state, ProfileScope::Codex).expect("clear Codex profile");
        assert_eq!(write_observed.try_recv(), Ok(true));
        assert_eq!(db.get_current_profile_id("codex").unwrap(), None);
        assert!(db.get_profile("profile-new").unwrap().is_some());
        assert_eq!(
            db.get_current_profile_id("claude").unwrap().as_deref(),
            Some("profile-new")
        );

        ProfileService::apply(&state, "profile-new", ProfileScope::Codex)
            .expect("apply profile again");
        assert_eq!(write_observed.try_recv(), Ok(true));
        ProfileService::delete(&state, "profile-new").expect("delete active profile");
        assert_eq!(write_observed.try_recv(), Ok(true), "profile row deletion");
        assert_eq!(write_observed.try_recv(), Ok(true), "Codex marker deletion");
        assert_eq!(
            write_observed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        assert!(db.get_profile("profile-new").unwrap().is_none());
        assert_eq!(db.get_current_profile_id("codex").unwrap(), None);
        assert_eq!(db.get_current_profile_id("claude").unwrap(), None);
    }

    async fn profile_apply_with_active_codex_takeover() -> AppState {
        let db = Arc::new(Database::memory().expect("memory db"));
        let state = AppState::new(db.clone());
        let mut proxy_config = db.get_proxy_config().await.expect("read proxy config");
        proxy_config.listen_port = 0;
        db.update_proxy_config(proxy_config)
            .await
            .expect("use an ephemeral test port");
        write_codex_live_atomic(
            &json!({ "tokens": { "refresh_token": "fixture" } }),
            Some("approval_policy = \"on-request\"\n"),
        )
        .expect("seed Codex live settings");

        let mut outgoing = Provider::with_id(
            "outgoing".into(),
            "Outgoing".into(),
            json!({
                "auth": { "OPENAI_API_KEY": "fixture" },
                "config": "model = \"deepseek-chat\"\nmodel_provider = \"outgoing\"\n[model_providers.outgoing]\nname = \"Outgoing\"\nbase_url = \"https://example.invalid/v1\"\nwire_api = \"responses\"\n",
                "modelCatalog": { "models": [{ "model": "deepseek-chat" }] }
            }),
            None,
        );
        outgoing.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".into()),
            ..Default::default()
        });
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({
                "auth": {},
                "config": "model = \"router-model\"\n",
                "codexRouting": {
                    "schemaVersion": 2, "enabled": true, "defaultRouteId": "outgoing-route",
                    "routes": [{
                        "id": "outgoing-route", "enabled": true, "targetProviderId": "outgoing",
                        "modelSelection": { "mode": "all" },
                        "aliases": { "router-model": "deepseek-chat" },
                        "authPolicy": { "source": "provider_config" }
                    }]
                }
            }),
            None,
        );
        db.save_provider("codex", &outgoing)
            .expect("save outgoing provider");
        db.save_provider("codex", &router).expect("save Router");
        for (id, provider) in [("old", "outgoing"), ("new", "router")] {
            db.save_profile(&Profile {
                id: id.into(),
                name: id.into(),
                payload: json!({ "providers": { "codex": provider } }).to_string(),
                sort_order: None,
                created_at: None,
                updated_at: None,
            })
            .expect("save profile");
        }
        db.set_current_profile_id("codex", Some("old"))
            .expect("activate outgoing profile");
        ProviderService::switch(&state, AppType::Codex, "outgoing")
            .expect("activate outgoing takeover");
        let backup = db
            .get_live_backup("codex")
            .await
            .unwrap()
            .expect("live backup");
        let backup_settings: Value = serde_json::from_str(&backup.original_config).unwrap();
        assert!(crate::codex_multirouter::catalog::read_catalog(&backup_settings).is_some());
        assert!(live_catalog_has_model("deepseek-chat"));
        state
    }

    fn live_catalog_has_model(slug: &str) -> bool {
        let catalog: Value =
            read_json_file(&get_codex_model_catalog_path()).expect("read published catalog");
        catalog["models"]
            .as_array()
            .expect("published models")
            .iter()
            .any(|model| model["slug"].as_str() == Some(slug))
    }

    #[test]
    #[serial]
    fn profile_apply_projects_codex_mcp_once_per_direct_provider_switch() {
        let _home = TestHomeGuard::new();
        let db = Arc::new(Database::memory().expect("memory db"));
        let state = AppState::new(db.clone());
        write_codex_live_atomic(&json!({}), Some("model = \"initial\"\n"))
            .expect("seed Codex Live config");
        for (id, enabled) in [("old-server", true), ("new-server", false)] {
            db.save_mcp_server(&crate::app_config::McpServer {
                id: id.into(),
                name: id.into(),
                server: json!({"type": "stdio", "command": "fixture"}),
                apps: crate::app_config::McpApps {
                    codex: enabled,
                    ..Default::default()
                },
                description: None,
                homepage: None,
                docs: None,
                tags: Vec::new(),
            })
            .expect("save MCP server");
        }
        McpService::sync_enabled_for_app(&state, &AppType::Codex).expect("project old selection");
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TABLE mcp_publications (receipt TEXT NOT NULL);
                 CREATE TEMP TRIGGER count_mcp_publications AFTER INSERT ON settings
                 WHEN NEW.key = 'codex_mcp_ownership_receipts_v1'
                 BEGIN INSERT INTO mcp_publications VALUES (NEW.value); END;",
            )
            .expect("observe MCP publication");

        for (id, mcp) in [
            ("changed", json!({ "codex": ["new-server"] })),
            ("unchanged", json!({ "codex": ["new-server"] })),
            ("uncaptured", json!({})),
        ] {
            let provider = Provider::with_id(
                id.into(),
                id.into(),
                json!({
                    "auth": {},
                    "config": format!("model = \"{id}\"\nmodel_provider = \"custom\"\n[model_providers.custom]\nname = \"Custom\"\nbase_url = \"https://example.invalid/v1\"\nwire_api = \"responses\"\n")
                }),
                None,
            );
            db.save_provider("codex", &provider).expect("save provider");
            db.save_profile(&Profile {
                id: id.into(),
                name: id.into(),
                payload: json!({ "providers": { "codex": id }, "mcp": mcp }).to_string(),
                sort_order: None,
                created_at: None,
                updated_at: None,
            })
            .expect("save profile");
            let warnings = ProfileService::apply(&state, id, ProfileScope::Codex)
                .expect("apply Codex profile");
            assert!(warnings.is_empty(), "{id}: {warnings:?}");
            let conn = db.conn.lock().unwrap();
            let count: usize = conn
                .query_row("SELECT COUNT(*) FROM mcp_publications", [], |row| {
                    row.get(0)
                })
                .expect("read MCP publication count");
            assert_eq!(count, 1, "{id}");
            let receipt: String = conn
                .query_row("SELECT receipt FROM mcp_publications", [], |row| row.get(0))
                .expect("read published MCP receipt");
            assert!(receipt.contains("new-server"), "{id}: {receipt}");
            assert!(!receipt.contains("old-server"), "{id}: {receipt}");
            conn.execute("DELETE FROM mcp_publications", [])
                .expect("clear observed publications");
        }
    }

    #[tokio::test]
    #[serial]
    async fn profile_apply_switches_healthy_codex_takeover_with_one_catalog_publication() {
        let _home = TestHomeGuard::new();
        let state = profile_apply_with_active_codex_takeover().await;
        let original_auth = read_codex_live_settings().unwrap()["auth"].clone();
        let before = codex_catalog_publication_count();
        let warnings = ProfileService::apply(&state, "new", ProfileScope::Codex)
            .expect("apply destination profile");
        state.proxy_service.stop_if_no_takeover().await.unwrap();
        assert!(state.proxy_service.is_running().await);
        state.proxy_service.stop().await.expect("stop test proxy");

        assert!(warnings.is_empty(), "profile warnings: {warnings:?}");
        assert_eq!(codex_catalog_publication_count() - before, 1);
        assert!(live_catalog_has_model("router-model"));
        assert_eq!(read_codex_live_settings().unwrap()["auth"], original_auth);
        assert_eq!(
            read_projection_status(&state.db, "router")
                .unwrap()
                .unwrap()
                .state,
            ProjectionState::Ready
        );
        assert_eq!(
            state.db.get_current_provider("codex").unwrap().as_deref(),
            Some("router")
        );
        assert_eq!(
            state.db.get_current_profile_id("codex").unwrap().as_deref(),
            Some("new")
        );
    }

    #[tokio::test]
    #[serial]
    async fn profile_apply_rolls_back_healthy_codex_takeover_if_provider_commit_fails() {
        let _home = TestHomeGuard::new();
        let state = profile_apply_with_active_codex_takeover().await;
        let original_auth = read_codex_live_settings().unwrap()["auth"].clone();
        let db = &state.db;
        let original_backup = db.get_live_backup("codex").await.unwrap().unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_router_profile_apply
             BEFORE UPDATE OF is_current ON providers
             WHEN NEW.app_type = 'codex' AND NEW.id = 'router' AND NEW.is_current = 1
             BEGIN SELECT RAISE(ABORT, 'injected provider commit failure'); END;",
            )
            .expect("install provider commit failure");

        let before = codex_catalog_publication_count();
        let warnings = ProfileService::apply(&state, "new", ProfileScope::Codex)
            .expect("profile apply reports provider failure as a warning");
        let refresh = state
            .proxy_service
            .reconcile_official_codex_catalog_projection(Some("router"), None)
            .await;
        state.proxy_service.stop_if_no_takeover().await.unwrap();
        assert!(state.proxy_service.is_running().await);
        state.proxy_service.stop().await.expect("stop test proxy");

        assert!(warnings
            .iter()
            .any(|warning| warning.contains("injected provider commit failure")));
        assert_eq!(refresh.unwrap_err(), "requested_router_not_active");
        assert_eq!(
            codex_catalog_publication_count() - before,
            2,
            "publish destination and rollback catalog"
        );
        assert!(live_catalog_has_model("deepseek-chat"));
        assert!(!live_catalog_has_model("router-model"));
        assert_eq!(read_codex_live_settings().unwrap()["auth"], original_auth);
        assert_eq!(
            db.get_live_backup("codex")
                .await
                .unwrap()
                .unwrap()
                .original_config,
            original_backup.original_config
        );
        assert_eq!(
            db.get_current_provider("codex").unwrap().as_deref(),
            Some("outgoing")
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Codex).as_deref(),
            Some("outgoing")
        );
        assert_eq!(
            db.get_current_profile_id("codex").unwrap().as_deref(),
            Some("new")
        );
    }

    #[test]
    fn provider_snapshot_sync_does_not_capture_an_uncaptured_profile_slot() {
        let db = std::sync::Arc::new(Database::memory().expect("memory db"));
        db.save_profile(&Profile {
            id: "workspace".to_string(),
            name: "Workspace".to_string(),
            payload: serde_json::json!({
                "providers": {"claude": "claude-existing"},
                "mcp": {"codex": ["matrix"]},
                "skills": {"codex": ["review"]},
                "prompts": {"codex": "codex-prompt"}
            })
            .to_string(),
            sort_order: None,
            created_at: Some(1),
            updated_at: Some(1),
        })
        .expect("save profile");
        db.set_current_profile_id("codex", Some("workspace"))
            .expect("activate profile");
        let state = AppState::new(db.clone());

        ProfileService::update_current_provider_snapshot(&state, ProfileScope::Codex, "deepseek")
            .expect("uncaptured provider slot is a no-op");

        let saved = db
            .get_profile("workspace")
            .expect("read profile")
            .expect("profile exists");
        let payload: ProfilePayload =
            serde_json::from_str(&saved.payload).expect("parse profile payload");
        assert_eq!(payload.providers.codex, None);
        assert_eq!(
            payload.providers.claude,
            Some("claude-existing".to_string())
        );
        assert_eq!(payload.mcp.codex, Some(ids(&["matrix"])));
        assert_eq!(payload.skills.codex, Some(ids(&["review"])));
        assert_eq!(payload.prompts.codex, Some("codex-prompt".to_string()));
        assert_eq!(
            saved.updated_at,
            Some(1),
            "a no-op must not rewrite metadata"
        );
    }

    #[test]
    fn test_payload_tolerates_missing_fields() {
        // 前向兼容：旧版/部分字段缺失时应落到 None（"该侧未拍过"）而不是报错，
        // 应用时对缺失槽位不做任何改动
        let back: ProfilePayload =
            serde_json::from_str(r#"{"providers":{"claude":"p1"},"mcp":{"claude":["m1"]}}"#)
                .unwrap();
        assert_eq!(back.providers.claude, Some("p1".to_string()));
        assert_eq!(back.providers.claude_desktop, None);
        assert_eq!(back.providers.codex, None);
        assert_eq!(back.mcp.claude, Some(ids(&["m1"])));
        assert_eq!(back.mcp.claude_desktop, None);
        assert_eq!(back.mcp.codex, None, "missing slot means untouched");
        assert_eq!(back.prompts.codex, None);

        let empty: ProfilePayload = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, ProfilePayload::default());
    }

    #[test]
    fn test_merge_scope_from_only_touches_scope_slots() {
        // 项目 A：两侧都已拍过快照
        let mut payload = ProfilePayload {
            providers: PerApp {
                claude: Some("p1".into()),
                claude_desktop: Some("d1".into()),
                codex: Some("c1".into()),
            },
            mcp: PerApp {
                claude: Some(ids(&["m1"])),
                claude_desktop: Some(vec![]),
                codex: Some(ids(&["m9"])),
            },
            ..Default::default()
        };
        // 在 Claude 页"以当前状态更新"：只覆盖 claude 组槽位
        let fresh = ProfilePayload {
            providers: PerApp {
                claude: Some("p2".into()),
                claude_desktop: None,
                codex: Some("SHOULD-NOT-LEAK".into()),
            },
            mcp: PerApp {
                claude: Some(ids(&["m2"])),
                claude_desktop: Some(vec![]),
                codex: None,
            },
            ..Default::default()
        };
        payload.merge_scope_from(&fresh, ProfileScope::Claude);

        assert_eq!(payload.providers.claude, Some("p2".to_string()));
        assert_eq!(
            payload.providers.claude_desktop,
            Some("d1".to_string()),
            "claude-desktop slot is in its own scope, untouched by claude merge"
        );
        assert_eq!(payload.mcp.claude, Some(ids(&["m2"])));
        // codex 侧完好：既没被覆盖也没被 fresh 的值污染
        assert_eq!(payload.providers.codex, Some("c1".to_string()));
        assert_eq!(payload.mcp.codex, Some(ids(&["m9"])));
    }

    #[test]
    fn test_scope_captured_detects_per_scope_snapshot() {
        let mut payload = ProfilePayload::default();
        assert!(!payload.scope_captured(ProfileScope::Claude));
        assert!(!payload.scope_captured(ProfileScope::ClaudeDesktop));
        assert!(!payload.scope_captured(ProfileScope::Codex));

        // 只拍过 claude 组（哪怕拍到的是空集）
        payload.mcp.claude = Some(vec![]);
        assert!(payload.scope_captured(ProfileScope::Claude));
        assert!(!payload.scope_captured(ProfileScope::ClaudeDesktop));
        assert!(!payload.scope_captured(ProfileScope::Codex));

        // Desktop 槽位属于独立的 claude-desktop 组
        let mut desktop_only = ProfilePayload::default();
        desktop_only.providers.claude_desktop = Some("d1".into());
        assert!(desktop_only.scope_captured(ProfileScope::ClaudeDesktop));
        assert!(!desktop_only.scope_captured(ProfileScope::Claude));
    }

    #[test]
    fn test_per_app_get_only_supports_profile_apps() {
        let per: PerApp<Option<String>> = PerApp::default();
        assert!(per.get(&AppType::Claude).is_some());
        assert!(per.get(&AppType::ClaudeDesktop).is_some());
        assert!(per.get(&AppType::Codex).is_some());
        assert!(per.get(&AppType::Gemini).is_none());
    }

    #[test]
    fn test_scope_serde_and_parse_roundtrip() {
        for scope in ProfileScope::ALL {
            // DB 存储字符串（as_str/parse）与 JSON 序列化必须是同一形式
            assert_eq!(
                serde_json::to_string(&scope).unwrap(),
                format!("\"{}\"", scope.as_str())
            );
            assert_eq!(ProfileScope::parse(scope.as_str()).unwrap(), scope);
        }
        assert!(ProfileScope::parse("gemini").is_err());
        assert!(ProfileScope::parse("").is_err());
    }

    #[test]
    fn test_scope_app_grouping() {
        // Claude Code 与 Claude Desktop 各自独立成组；
        // 组内应用与 for_app 反向映射必须一致
        assert_eq!(ProfileScope::Claude.apps(), &[AppType::Claude]);
        assert_eq!(
            ProfileScope::ClaudeDesktop.apps(),
            &[AppType::ClaudeDesktop]
        );
        assert_eq!(ProfileScope::Codex.apps(), &[AppType::Codex]);
        for scope in ProfileScope::ALL {
            for app in scope.apps() {
                assert_eq!(ProfileScope::for_app(app), Some(scope));
            }
        }
        assert_eq!(ProfileScope::for_app(&AppType::Gemini), None);
    }

    #[test]
    fn test_plan_toggles_minimal_diff() {
        let current = vec![
            ("a".to_string(), true),  // 目标含 a：不动
            ("b".to_string(), false), // 目标含 b：开
            ("c".to_string(), true),  // 目标不含 c：关
            ("d".to_string(), false), // 目标不含 d：不动
        ];
        let (toggles, dangling) = plan_toggles(&current, &ids(&["a", "b", "ghost"]));
        assert_eq!(
            toggles,
            vec![("b".to_string(), true), ("c".to_string(), false)]
        );
        assert_eq!(dangling, ids(&["ghost"]));
    }

    #[test]
    fn test_plan_toggles_empty_target_disables_all_enabled() {
        let current = vec![("a".to_string(), true), ("b".to_string(), false)];
        let (toggles, dangling) = plan_toggles(&current, &[]);
        assert_eq!(toggles, vec![("a".to_string(), false)]);
        assert!(dangling.is_empty());
    }
}
