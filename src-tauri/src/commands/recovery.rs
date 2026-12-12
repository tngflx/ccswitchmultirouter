use crate::proxy::codex_turn_recovery::{self, InterruptedResumeHead, UsageLimitResumeCount};
use crate::services::recovery_outcome::{
    acknowledge_recovery_outcomes as acknowledge, get_pending_recovery_outcomes as get_pending,
    RecoveryOutcome,
};
use tauri_plugin_opener::OpenerExt;

#[tauri::command]
pub async fn get_pending_recovery_outcomes() -> Result<Vec<RecoveryOutcome>, String> {
    super::run_command_blocking(get_pending).await
}

#[tauri::command]
pub fn acknowledge_recovery_outcomes(generation: u64, ids: Vec<String>) -> Result<usize, String> {
    acknowledge(generation, &ids)
}

#[tauri::command]
pub async fn get_codex_usage_limit_resume_count(
    state: tauri::State<'_, crate::AppState>,
) -> Result<UsageLimitResumeCount, String> {
    // The ribbon is also the observer's first consumer after a clean start.
    // Retain the observer before reading its projection so a fresh runtime does
    // not report an unverified zero until another lifecycle path happens to
    // start the guardian.
    state.proxy_service.retain_codex_recovery_observer().await;
    let (count, saved) = super::run_command_blocking(|| {
        let count = codex_turn_recovery::codex_usage_limit_resume_count()?;
        let saved = crate::codex_state_db::read_saved_interrupted_threads();
        Ok((count, saved))
    })
    .await?;
    match saved {
        Ok(saved) => Ok(count.with_saved_interrupted_heads(
            saved
                .into_iter()
                .map(|head| (head.thread_id.to_string(), head.turn_id.to_string())),
        )),
        Err(error) => {
            log::warn!("[Codex/Recovery] saved interrupted scan unavailable: {error}");
            Ok(count.with_saved_interrupted_unavailable())
        }
    }
}

#[tauri::command]
pub async fn open_latest_codex_proxy_failure(app: tauri::AppHandle) -> Result<bool, String> {
    super::run_command_blocking(move || {
        let Some(url) = codex_turn_recovery::latest_codex_proxy_failure_url()? else {
            return Ok(false);
        };
        app.opener()
            .open_url(url, None::<String>)
            .map_err(|_| "Could not open the Codex Desktop chat".to_string())?;
        Ok(true)
    })
    .await
}

#[tauri::command]
pub async fn open_codex_interrupted_chat(
    app: tauri::AppHandle,
    thread_id: String,
    turn_id: String,
) -> Result<bool, String> {
    super::run_command_blocking(move || {
        let thread = uuid::Uuid::parse_str(&thread_id)
            .ok()
            .filter(|id| id.hyphenated().to_string() == thread_id);
        let turn = uuid::Uuid::parse_str(&turn_id)
            .ok()
            .filter(|id| id.hyphenated().to_string() == turn_id);
        let Some((thread, turn)) = thread.zip(turn) else {
            return Ok(false);
        };
        let saved = crate::codex_state_db::read_saved_interrupted_thread(thread)
            .ok()
            .flatten()
            .is_some_and(|head| head.turn_id == turn);
        if !saved && !codex_turn_recovery::interrupted_head_is_current(&thread_id, &turn_id) {
            return Ok(false);
        }
        app.opener()
            .open_url(format!("codex://threads/{thread_id}"), None::<String>)
            .map_err(|_| "Could not open the interrupted Codex chat".to_string())?;
        Ok(true)
    })
    .await
}

#[tauri::command]
pub async fn resume_codex_usage_limited_turns(
) -> Result<codex_turn_recovery::UsageLimitResumeReport, String> {
    codex_turn_recovery::resume_usage_limited_turns().await
}

#[tauri::command]
pub async fn resume_codex_interrupted_turns(
    heads: Vec<InterruptedResumeHead>,
) -> Result<codex_turn_recovery::UsageLimitResumeReport, String> {
    codex_turn_recovery::resume_codex_interrupted_turns(heads).await
}

#[cfg(test)]
mod read_dispatch_tests {
    use super::{get_pending_recovery_outcomes, UsageLimitResumeCount};
    use std::future::Future;

    fn assert_async_command<T, F>(_: impl FnOnce() -> F)
    where
        F: Future<Output = Result<T, String>> + Send,
    {
    }

    #[test]
    fn pending_recovery_read_uses_async_dispatch() {
        assert_async_command(get_pending_recovery_outcomes);
    }

    #[test]
    fn usage_limit_resume_count_command_retains_observer_before_projection_read() {
        let source = include_str!("recovery.rs");
        let retain = source
            .find("state.proxy_service.retain_codex_recovery_observer().await;")
            .expect("count command retains the observer");
        let read = source
            .find("let count = codex_turn_recovery::codex_usage_limit_resume_count()")
            .expect("count command reads the projection");
        assert!(
            retain < read,
            "the observer must be retained before the count projection is read"
        );
        let saved = source
            .find("crate::codex_state_db::read_saved_interrupted_threads()")
            .expect("count command reads saved interruptions");
        assert!(
            read < saved,
            "saved interruption enumeration must share the blocking dispatch"
        );
        assert!(
            source[retain..read].contains("run_command_blocking(||"),
            "the count and saved interruption reads must run in one blocking closure"
        );
        let _ = std::marker::PhantomData::<UsageLimitResumeCount>;
    }
}
