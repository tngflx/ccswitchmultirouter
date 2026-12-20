use crate::proxy::codex_turn_recovery::{self, UsageLimitResumeCount};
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
    // Initialize the saved-history inventory before starting the guardian.
    // The first native scan consumes saved recovery probes synchronously. If
    // the guardian starts first, that scan can publish a complete snapshot
    // without the cold saved heads and leave the ribbon one poll behind.
    let saved =
        super::run_command_blocking(|| Ok(crate::codex_state_db::read_saved_interrupted_threads()))
            .await?;
    state.proxy_service.retain_codex_recovery_observer().await;
    let projection = super::run_command_blocking(|| {
        let count = codex_turn_recovery::codex_usage_limit_resume_count()?;
        Ok(match saved {
            Ok(saved) => count.with_saved_interrupted_heads(
                saved.heads,
                saved.in_progress,
                saved.unconfirmed_heads,
            ),
            Err(_) => count.with_saved_interrupted_unavailable(),
        })
    })
    .await?;
    projection.log_inventory_changes();
    Ok(projection)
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
        let thread = codex_turn_recovery::canonical_local_uuid(&thread_id);
        let turn = codex_turn_recovery::canonical_local_uuid(&turn_id);
        let Some((thread, turn)) = thread.zip(turn) else {
            return Ok(false);
        };
        let saved = crate::codex_state_db::read_saved_interrupted_thread(thread)
            .ok()
            .flatten()
            .is_some_and(|head| head.turn_id == turn);
        let head = crate::codex_state_db::SavedThreadHead {
            thread_id: thread,
            turn_id: turn,
        };
        if !codex_turn_recovery::interrupted_chat_can_open(head, saved) {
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
pub async fn resume_codex_recoverable_turns(
    state: tauri::State<'_, crate::AppState>,
) -> Result<codex_turn_recovery::UsageLimitResumeReport, String> {
    codex_turn_recovery::resume_codex_recoverable_turns(|| {
        state.proxy_service.request_codex_usage_limit_refresh()
    })
    .await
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
    fn usage_limit_resume_count_command_initializes_saved_inventory_before_observer() {
        let source = include_str!("recovery.rs");
        let command_start = source
            .find("pub async fn get_codex_usage_limit_resume_count")
            .expect("count command exists");
        let command_end = source[command_start..]
            .find("\n#[tauri::command]")
            .map(|offset| command_start + offset)
            .unwrap_or(source.len());
        let command = &source[command_start..command_end];
        let saved = command
            .find("let saved =")
            .expect("count command initializes saved interruptions");
        let saved_call = command[saved..]
            .find("super::run_command_blocking")
            .map(|offset| saved + offset)
            .expect("count command reads saved interruptions through blocking dispatch");
        let retain = command
            .find("state.proxy_service.retain_codex_recovery_observer().await;")
            .expect("count command retains the observer");
        let read = command
            .find("let count = codex_turn_recovery::codex_usage_limit_resume_count()")
            .expect("count command reads the projection");
        assert!(
            saved < saved_call && saved_call < retain && retain < read,
            "saved probes must be initialized before the observer and projection"
        );
        let _ = std::marker::PhantomData::<UsageLimitResumeCount>;
    }
}
