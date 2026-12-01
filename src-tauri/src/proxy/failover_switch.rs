//! 故障转移切换模块
//!
//! 处理故障转移成功后的供应商切换逻辑，包括：
//! - 去重控制（避免多个请求同时触发）
//! - 托盘菜单更新
//! - 前端事件发射

use crate::database::Database;
use crate::error::AppError;
use crate::services::proxy::{AutomaticSwitchReason, ProxyService};
use std::collections::HashSet;
use std::sync::Arc;
use tauri::{Emitter, Manager};
use tokio::sync::RwLock;

/// 故障转移切换管理器
///
/// 负责处理故障转移成功后的供应商切换，确保 UI 能够直观反映当前使用的供应商。
#[derive(Clone)]
pub struct FailoverSwitchManager {
    /// 正在处理中的切换（key = "app_type:provider_id"）
    pending_switches: Arc<RwLock<HashSet<String>>>,
    db: Arc<Database>,
}

impl FailoverSwitchManager {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            pending_switches: Arc::new(RwLock::new(HashSet::new())),
            db,
        }
    }

    /// 尝试执行故障转移切换
    ///
    /// 如果相同的切换已在进行中，则跳过；否则执行切换逻辑。
    ///
    /// # Returns
    /// - `Ok(true)` - 切换成功执行
    /// - `Ok(false)` - 当前状态无需或不允许这次切换
    /// - `Err(e)` - 切换过程中发生错误
    pub async fn try_switch(
        &self,
        app_handle: Option<&tauri::AppHandle>,
        app_type: &str,
        provider_id: &str,
        provider_name: &str,
    ) -> Result<bool, AppError> {
        let switch_key = format!("{app_type}:{provider_id}");

        // 去重检查：如果相同切换已在进行中，跳过
        {
            let mut pending = self.pending_switches.write().await;
            if pending.contains(&switch_key) {
                log::debug!("[Failover] 切换已在进行中，跳过: {app_type} -> {provider_id}");
                return Ok(false);
            }
            pending.insert(switch_key.clone());
        }

        // 执行切换（确保最后清理 pending 标记）
        let result = self
            .do_switch(
                app_handle,
                app_type,
                provider_id,
                provider_name,
                AutomaticSwitchReason::Failover,
            )
            .await;

        // 清理 pending 标记
        {
            let mut pending = self.pending_switches.write().await;
            pending.remove(&switch_key);
        }

        result
    }

    pub(crate) async fn try_recovery_switch(
        &self,
        app_handle: &tauri::AppHandle,
        app_type: &str,
        provider_id: &str,
    ) -> Result<bool, AppError> {
        self.do_switch(
            Some(app_handle),
            app_type,
            provider_id,
            provider_id,
            AutomaticSwitchReason::Recovery,
        )
        .await
    }

    async fn do_switch(
        &self,
        app_handle: Option<&tauri::AppHandle>,
        app_type: &str,
        provider_id: &str,
        provider_name: &str,
        reason: AutomaticSwitchReason,
    ) -> Result<bool, AppError> {
        let Some(app) = app_handle else {
            return Ok(false);
        };
        let Some(app_state) = app.try_state::<crate::store::AppState>() else {
            return Ok(false);
        };
        let switched = self
            .try_switch_active_takeover(&app_state.proxy_service, app_type, provider_id, reason)
            .await?;
        if !switched {
            return Ok(false);
        }

        log::info!("[FO-001] 切换: {app_type} → {provider_name}");
        if let Ok(new_menu) = crate::tray::create_tray_menu(app, app_state.inner()) {
            if let Some(tray) = app.tray_by_id(crate::tray::TRAY_ID) {
                if let Err(e) = tray.set_menu(Some(new_menu)) {
                    log::error!("[Failover] 更新托盘菜单失败: {e}");
                }
            }
        }

        let event_data = serde_json::json!({
            "appType": app_type,
            "providerId": provider_id,
            "source": "failover"
        });
        if let Err(e) = app.emit("provider-switched", event_data) {
            log::error!("[Failover] 发射事件失败: {e}");
        }
        Ok(true)
    }

    pub(crate) async fn try_switch_active_takeover(
        &self,
        proxy_service: &ProxyService,
        app_type: &str,
        provider_id: &str,
        reason: AutomaticSwitchReason,
    ) -> Result<bool, AppError> {
        let _guard = proxy_service.lock_switch_for_app(app_type).await;
        let (taken_over, failover_enabled) = match self.db.try_get_proxy_flags_sync(app_type) {
            Ok(flags) => flags,
            Err(e) => {
                log::warn!("[FO-002] 无法读取 {app_type} 配置: {e}，跳过切换");
                return Ok(false);
            }
        };
        if !taken_over || !failover_enabled {
            return Ok(false);
        }

        proxy_service
            .hot_switch_failover_provider_after_switch_lock(app_type, provider_id, reason)
            .await
            .map(|outcome| outcome.logical_target_changed)
            .map_err(AppError::Message)
    }
}
