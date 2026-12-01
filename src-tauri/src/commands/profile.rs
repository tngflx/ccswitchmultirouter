//! 项目 Profile 管理命令

use serde::Serialize;
use tauri::{Emitter, State};

use crate::database::Profile;
use crate::services::profile::{ProfilePayload, ProfileScope, ProfileService};
use crate::store::AppState;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDto {
    pub id: String,
    pub name: String,
    pub payload: ProfilePayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

impl From<Profile> for ProfileDto {
    fn from(profile: Profile) -> Self {
        // 单条 payload 损坏不应拖垮整个列表：降级为默认值并记日志
        let payload = serde_json::from_str(&profile.payload).unwrap_or_else(|e| {
            log::warn!(
                "解析 profile '{}' payload 失败，使用默认值: {e}",
                profile.id
            );
            ProfilePayload::default()
        });
        Self {
            id: profile.id,
            name: profile.name,
            payload,
            created_at: profile.created_at,
            updated_at: profile.updated_at,
        }
    }
}

/// 每个分组当前激活的项目 id（未使用项目时为 null）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentProfileIds {
    pub claude: Option<String>,
    pub claude_desktop: Option<String>,
    pub codex: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesResponse {
    pub profiles: Vec<ProfileDto>,
    pub current_ids: CurrentProfileIds,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ProfileApplySource {
    Command,
    Tray,
}

pub(crate) fn emit_profile_applied(
    app: &tauri::AppHandle,
    profile_id: Option<&str>,
    scope: ProfileScope,
    source: ProfileApplySource,
) {
    if let Err(e) = app.emit(
        "profile-applied",
        serde_json::json!({ "profileId": profile_id, "scope": scope.as_str(), "source": source }),
    ) {
        log::error!("发射 profile-applied 事件失败: {e}");
    }
    crate::tray::refresh_tray_menu(app);
}

#[tauri::command]
pub async fn list_profiles(app: tauri::AppHandle) -> Result<ProfilesResponse, String> {
    super::run_app_state_blocking(&app, |state| {
        let profiles = ProfileService::list(state).map_err(|e| e.to_string())?;
        let current_ids = CurrentProfileIds {
            claude: state
                .db
                .get_current_profile_id(ProfileScope::Claude.as_str())
                .map_err(|e| e.to_string())?,
            claude_desktop: state
                .db
                .get_current_profile_id(ProfileScope::ClaudeDesktop.as_str())
                .map_err(|e| e.to_string())?,
            codex: state
                .db
                .get_current_profile_id(ProfileScope::Codex.as_str())
                .map_err(|e| e.to_string())?,
        };
        Ok(ProfilesResponse {
            profiles: profiles.into_iter().map(ProfileDto::from).collect(),
            current_ids,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    #[test]
    fn profile_list_uses_async_dispatch() {
        fn assert_async<F>(_: impl FnOnce(tauri::AppHandle) -> F)
        where
            F: std::future::Future<Output = Result<super::ProfilesResponse, String>> + Send,
        {
        }

        assert_async(super::list_profiles);
    }
}

#[tauri::command]
pub fn create_profile(
    state: State<'_, AppState>,
    name: String,
    scope: String,
) -> Result<ProfileDto, String> {
    let scope = ProfileScope::parse(&scope).map_err(|e| e.to_string())?;
    ProfileService::create(&state, &name, scope)
        .map(ProfileDto::from)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_profile(
    state: State<'_, AppState>,
    id: String,
    name: Option<String>,
    resnapshot: Option<bool>,
    scope: Option<String>,
) -> Result<ProfileDto, String> {
    let scope = scope
        .map(|s| ProfileScope::parse(&s))
        .transpose()
        .map_err(|e| e.to_string())?;
    ProfileService::update(&state, &id, name, resnapshot.unwrap_or(false), scope)
        .map(ProfileDto::from)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_profile(app: tauri::AppHandle, id: String) -> Result<(), String> {
    super::run_app_state_blocking(&app, move |state| {
        ProfileService::delete(state, &id).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn clear_current_profile(app: tauri::AppHandle, scope: String) -> Result<(), String> {
    let scope = ProfileScope::parse(&scope).map_err(|e| e.to_string())?;
    super::run_app_state_blocking(&app, move |state| {
        ProfileService::clear_current(state, scope).map_err(|e| e.to_string())
    })
    .await
}

/// 应用项目快照（只作用于发起页所属分组内的应用）。
///
/// The synchronous profile service switches the provider on a blocking worker.
#[tauri::command]
pub async fn apply_profile(
    app: tauri::AppHandle,
    id: String,
    scope: String,
) -> Result<Vec<String>, String> {
    let scope = ProfileScope::parse(&scope).map_err(|e| e.to_string())?;
    apply_profile_and_publish(&app, id, scope, ProfileApplySource::Command).await
}

pub(crate) async fn apply_profile_and_publish(
    app: &tauri::AppHandle,
    id: String,
    scope: ProfileScope,
    source: ProfileApplySource,
) -> Result<Vec<String>, String> {
    let profile_id = id.clone();
    let (warnings, proxy_service) = super::run_app_state_blocking(app, move |state| {
        let warnings =
            ProfileService::apply(state, &profile_id, scope).map_err(|e| e.to_string())?;
        Ok((warnings, state.proxy_service.clone()))
    })
    .await?;

    if let Err(e) = proxy_service.stop_if_no_takeover().await {
        log::warn!("切换项目后停止代理服务失败: {e}");
    }

    let app = app.clone();
    if let Err(error) = super::run_command_blocking(move || {
        emit_profile_applied(&app, Some(&id), scope, source);
        Ok(())
    })
    .await
    {
        log::error!("Failed to publish applied profile: {error}");
    }
    Ok(warnings)
}
