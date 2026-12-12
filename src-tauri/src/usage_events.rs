//! 使用统计实时刷新事件模块
//!
//! 当 `proxy_request_logs` 表写入新数据时（代理日志、会话同步、归档等），
//! 通过本模块向前端 emit `usage-log-recorded` 事件，让 UsageDashboard
//! 立刻 invalidate 查询缓存而无需等待轮询周期。
//!
//! 设计要点：
//! - 全局单例 AppHandle：写日志路径上不持有 AppHandle，用 OnceCell 共享。
//! - 200ms 防抖合并：流式响应等场景在短时间内可能写入多条日志，
//!   合并成一次事件可避免前端连续 invalidate。
//! - 不阻塞写入：通知失败仅记录 warn 日志，不向上传播错误。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// 前端监听的事件名
pub const EVENT_USAGE_LOG_RECORDED: &str = "usage-log-recorded";
/// A collection lifecycle update, including runs that import zero records.
pub const EVENT_SESSION_COLLECTION_UPDATED: &str = "session-collection-updated";
/// Live stream-retry transitions for the Codex workspace.
pub const EVENT_STREAM_RETRY_ACTIVITY: &str = "stream-retry-activity";
/// Live, sanitized prompt-injection tripwire hits for the Cockpit.
pub const EVENT_SUSPICIOUS_INSTRUCTION: &str = "suspicious-instruction-activity";

/// 防抖窗口：合并 200ms 内的多次通知。
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(200);

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// 防抖标记：true 表示已有调度任务在等待 emit，后续通知合并到该任务。
static EMIT_SCHEDULED: AtomicBool = AtomicBool::new(false);

/// 在应用 setup 阶段调用一次，注入 AppHandle。
///
/// 重复调用是无害的（OnceLock 仅首次写入生效），但应用启动期只该被
/// `lib.rs::run` 调一次。
pub fn init(handle: AppHandle) {
    if APP_HANDLE.set(handle).is_err() {
        log::debug!("usage_events::init 重复调用，已忽略");
    } else {
        log::info!("[usage-event] AppHandle 已注入，事件推送启用");
    }
}

/// 通知前端有新的使用日志写入。
///
/// 调用方**不**需要持有 AppHandle，可以从任意线程/任意写入路径调用。
/// 内部 200ms 防抖合并，绝不阻塞调用线程。
pub fn notify_log_recorded() {
    #[cfg(test)]
    TEST_NOTIFY_COUNT.with(|count| count.set(count.get().saturating_add(1)));

    // AppHandle 未注入（典型出现在单元测试或 setup 之前）：直接放弃。
    let Some(handle) = APP_HANDLE.get() else {
        return;
    };

    // 已有调度任务：本次通知被合并到既有任务里，无需再起线程。
    if EMIT_SCHEDULED.swap(true, Ordering::AcqRel) {
        return;
    }

    let handle = handle.clone();
    std::thread::spawn(move || {
        std::thread::sleep(DEBOUNCE_WINDOW);
        // 必须先清标志再 emit：万一 emit 期间又有新通知进来，
        // 下一轮防抖窗口会重新调度，不会丢失。
        EMIT_SCHEDULED.store(false, Ordering::Release);

        if let Err(e) = handle.emit(EVENT_USAGE_LOG_RECORDED, ()) {
            log::warn!("emit {EVENT_USAGE_LOG_RECORDED} 失败: {e}");
        }
    });
}

/// Best-effort collection status notification. Lifecycle transitions deliberately
/// do not share the usage-log debounce because revisions must remain observable.
pub fn notify_session_collection_updated(
    status: &crate::services::session_collection::SessionCollectionStatus,
) {
    let Some(handle) = APP_HANDLE.get() else {
        return;
    };
    if let Err(error) = handle.emit(EVENT_SESSION_COLLECTION_UPDATED, status) {
        log::warn!("emit {EVENT_SESSION_COLLECTION_UPDATED} failed: {error}");
    }
}

/// Sanitized stream-retry activity. Request bodies, headers, tokens, and raw
/// upstream messages must never cross this event boundary.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamRetryActivity {
    pub(crate) timestamp: String,
    pub(crate) stage: String,
    pub(crate) event: String,
    pub(crate) attempt: u32,
    pub(crate) max_attempts: Option<u32>,
    pub(crate) session_id: String,
    pub(crate) model: String,
    pub(crate) provider_id: String,
    pub(crate) reason_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) retry_after_seconds: Option<u64>,
}

pub(crate) fn notify_stream_retry_activity(activity: StreamRetryActivity) {
    #[cfg(test)]
    TEST_STREAM_ACTIVITIES.with(|items| items.borrow_mut().push(activity.clone()));
    let Some(handle) = APP_HANDLE.get() else {
        return;
    };
    if let Err(error) = handle.emit(EVENT_STREAM_RETRY_ACTIVITY, activity) {
        log::warn!("emit {EVENT_STREAM_RETRY_ACTIVITY} failed: {error}");
    }
}

#[cfg(test)]
thread_local! {
    static TEST_STREAM_ACTIVITIES: std::cell::RefCell<Vec<StreamRetryActivity>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn take_test_stream_activities() -> Vec<StreamRetryActivity> {
    TEST_STREAM_ACTIVITIES.with(|items| std::mem::take(&mut *items.borrow_mut()))
}

/// Only small category bits cross this boundary. Detected text is never
/// included, logged, or persisted by the notification.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SuspiciousInstructionActivity {
    pub(crate) timestamp: String,
    pub(crate) provider_id: String,
    pub(crate) model: String,
    pub(crate) flags: u32,
}

pub(crate) fn notify_suspicious_instruction_activity(activity: SuspiciousInstructionActivity) {
    #[cfg(test)]
    TEST_SUSPICIOUS_ACTIVITIES.with(|items| items.borrow_mut().push(activity.clone()));
    let Some(handle) = APP_HANDLE.get() else {
        return;
    };
    if let Err(error) = handle.emit(EVENT_SUSPICIOUS_INSTRUCTION, activity) {
        log::warn!("emit {EVENT_SUSPICIOUS_INSTRUCTION} failed: {error}");
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SUSPICIOUS_ACTIVITIES: std::cell::RefCell<Vec<SuspiciousInstructionActivity>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn take_test_suspicious_activities() -> Vec<SuspiciousInstructionActivity> {
    TEST_SUSPICIOUS_ACTIVITIES.with(|items| std::mem::take(&mut *items.borrow_mut()))
}

#[cfg(test)]
thread_local! {
    static TEST_NOTIFY_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_test_notify_count() -> u32 {
    TEST_NOTIFY_COUNT.with(|count| count.replace(0))
}

#[cfg(test)]
mod tests {
    use super::{
        notify_suspicious_instruction_activity, take_test_suspicious_activities,
        StreamRetryActivity, SuspiciousInstructionActivity,
    };
    use serde_json::json;

    #[test]
    fn suspicious_instruction_notification_records_sanitized_bits_only() {
        notify_suspicious_instruction_activity(SuspiciousInstructionActivity {
            timestamp: "2026-12-08T10:00:00Z".into(),
            provider_id: "route-sublyx".into(),
            model: "gpt-6.2-sol".into(),
            flags: 1,
        });
        let items = take_test_suspicious_activities();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].flags, 1);
        assert_eq!(items[0].model, "gpt-6.2-sol");
    }

    #[test]
    fn suspicious_instruction_activity_carries_only_flags() {
        let activity = SuspiciousInstructionActivity {
            timestamp: "2026-12-08T10:00:00Z".into(),
            provider_id: "route-sublyx".into(),
            model: "gpt-6.2-sol".into(),
            flags: 5,
        };
        assert_eq!(
            serde_json::to_value(activity).expect("serialize suspicious activity"),
            json!({
                "timestamp": "2026-12-08T10:00:00Z",
                "providerId": "route-sublyx",
                "model": "gpt-6.2-sol",
                "flags": 5,
            })
        );
    }

    #[test]
    fn stream_retry_activity_serializes_the_frontend_contract() {
        let activity = StreamRetryActivity {
            timestamp: "2026-10-06T10:00:00Z".into(),
            stage: "native_responses".into(),
            event: "retry_scheduled".into(),
            attempt: 1,
            max_attempts: Some(5),
            session_id: "session-1".into(),
            model: "model-1".into(),
            provider_id: "provider-1".into(),
            reason_class: Some("stream_interrupted".into()),
            retry_after_seconds: None,
        };

        assert_eq!(
            serde_json::to_value(activity).expect("serialize retry activity"),
            json!({
                "timestamp": "2026-10-06T10:00:00Z",
                "stage": "native_responses",
                "event": "retry_scheduled",
                "attempt": 1,
                "maxAttempts": 5,
                "sessionId": "session-1",
                "model": "model-1",
                "providerId": "provider-1",
                "reasonClass": "stream_interrupted",
            })
        );
    }

    #[test]
    fn stream_retry_activity_preserves_nullable_frontend_fields() {
        let activity = StreamRetryActivity {
            timestamp: "2026-10-06T10:00:00Z".into(),
            stage: "native_responses".into(),
            event: "reconnected".into(),
            attempt: 1,
            max_attempts: None,
            session_id: "session-1".into(),
            model: "model-1".into(),
            provider_id: "provider-1".into(),
            reason_class: None,
            retry_after_seconds: None,
        };
        let payload = serde_json::to_value(activity).expect("serialize retry activity");

        assert_eq!(payload.get("maxAttempts"), Some(&json!(null)));
        assert_eq!(payload.get("reasonClass"), Some(&json!(null)));
    }
    #[test]
    fn continuation_delay_serializes_without_request_or_error_details() {
        let payload = serde_json::to_value(StreamRetryActivity {
            timestamp: "2026-10-23T10:00:00Z".into(),
            stage: "desktop_continuation".into(),
            event: "continuation_scheduled".into(),
            attempt: 1,
            max_attempts: Some(3),
            session_id: "fixture".into(),
            model: "fixture".into(),
            provider_id: "fixture".into(),
            reason_class: Some("response_failed".into()),
            retry_after_seconds: Some(300),
        })
        .unwrap();
        assert_eq!(payload["retryAfterSeconds"], 300);
        assert!(payload.get("retry_after_seconds").is_none());
        assert!(payload.get("message").is_none());
        assert!(payload.get("request").is_none());
    }
}
