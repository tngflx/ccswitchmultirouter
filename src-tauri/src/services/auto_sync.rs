use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{channel, Sender};

use super::{s3_auto_sync, sync_protocol::run_with_sync_lock, webdav_auto_sync};
use crate::database::Database;

pub(crate) const MAX_AUTO_SYNC_WAIT_MS: u64 = 10_000;

static CHANGE_SIGNAL: OnceLock<Sender<()>> = OnceLock::new();

pub(crate) fn notify_database_changed() {
    if let Some(tx) = CHANGE_SIGNAL.get() {
        let _ = enqueue_change_signal(tx);
    }
}

pub(crate) fn start_worker(db: Arc<Database>, app: tauri::AppHandle) {
    // One pending commit signal is sufficient while an upload is running.
    let (tx, mut rx) = channel(1);
    if CHANGE_SIGNAL.set(tx).is_err() {
        return;
    }

    tauri::async_runtime::spawn(async move {
        while rx.recv().await.is_some() {
            let started_at = Instant::now();
            while let Some(wait_for) = auto_sync_wait_duration(started_at, Instant::now()) {
                match tokio::time::timeout(wait_for, rx.recv()).await {
                    Ok(Some(())) => {}
                    Ok(None) => return,
                    Err(_) => break,
                }
            }

            let result = run_with_sync_lock(async {
                if !webdav_auto_sync::try_upload(&db, &app).await? {
                    s3_auto_sync::try_upload(&db, &app).await?;
                }
                Ok::<(), crate::error::AppError>(())
            })
            .await;
            if let Err(error) = result {
                log::warn!("[AutoSync] Upload failed: {error}");
            }
        }
    });
}

fn enqueue_change_signal(tx: &Sender<()>) -> bool {
    tx.try_send(()).is_ok()
}

fn auto_sync_wait_duration(started_at: Instant, now: Instant) -> Option<Duration> {
    let remaining = Duration::from_millis(MAX_AUTO_SYNC_WAIT_MS)
        .checked_sub(now.saturating_duration_since(started_at))?;
    if remaining.is_zero() {
        return None;
    }
    Some(Duration::from_millis(1000).min(remaining))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::channel;

    #[test]
    fn debounce_respects_remaining_deadline() {
        let start = Instant::now();
        assert_eq!(
            auto_sync_wait_duration(start, start),
            Some(Duration::from_millis(1000))
        );
        assert_eq!(
            auto_sync_wait_duration(start, start + Duration::from_millis(9500)),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            auto_sync_wait_duration(start, start + Duration::from_millis(10000)),
            None
        );
    }

    #[tokio::test]
    async fn enqueue_change_signal_drops_when_channel_is_full() {
        let (tx, _rx) = channel(1);
        assert!(enqueue_change_signal(&tx));
        assert!(!enqueue_change_signal(&tx));
    }
}
