use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::orchestration::{Run, Settings};
#[cfg(test)]
use rusqlite::OptionalExtension;
use rusqlite::{params, Connection};

const SETTINGS_KEY: &str = "multimodel_orchestration_v1";

impl Database {
    pub(crate) fn create_orchestration_tables(conn: &Connection) -> Result<(), AppError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS orchestration_runs (
                id TEXT PRIMARY KEY, started_at INTEGER NOT NULL, payload TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS orchestration_runs_started
                ON orchestration_runs(started_at);",
        )
        .map_err(|e| AppError::Database(e.to_string()))
    }

    pub fn get_orchestration_settings(&self) -> Result<Settings, AppError> {
        match self.get_setting(SETTINGS_KEY)? {
            None => Ok(Settings::default()),
            Some(value) => {
                let settings: Settings = serde_json::from_str(&value).map_err(|e| {
                    AppError::Database(format!("Invalid orchestration settings: {e}"))
                })?;
                settings.validate().map_err(AppError::Message)?;
                Ok(settings)
            }
        }
    }

    pub fn save_orchestration_settings(&self, settings: &Settings) -> Result<(), AppError> {
        settings.validate().map_err(AppError::Message)?;
        let json = serde_json::to_string(settings).map_err(|e| AppError::Message(e.to_string()))?;
        self.set_setting(SETTINGS_KEY, &json)
    }

    /// Request cancellation only while the run is active. Keep the latest trace intact.
    pub(crate) fn request_orchestration_run_cancellation(
        &self,
        id: &str,
    ) -> Result<bool, AppError> {
        let conn = lock_conn!(self.conn);
        conn.execute(
            "UPDATE orchestration_runs
             SET payload = json_set(payload, '$.status', 'cancellation_requested')
             WHERE id = ?1 AND json_extract(payload, '$.status') = 'running'
                 AND json_extract(payload, '$.finishedAt') IS NULL",
            params![id],
        )
        .map(|changed| changed == 1)
        .map_err(|e| AppError::Database(e.to_string()))
    }

    /// Save a runtime checkpoint or terminal result and return the committed status.
    pub fn save_orchestration_run(&self, run: &Run) -> Result<String, AppError> {
        let payload = serde_json::to_string(run).map_err(|e| AppError::Message(e.to_string()))?;
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| AppError::Database(e.to_string()))?;
        // A request accepted before this write must survive subsequent checkpoints
        // and win over the runtime's proposed terminal status.
        let status = tx
            .query_row(
                "INSERT INTO orchestration_runs (id, started_at, payload) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET payload = CASE
                     WHEN json_extract(orchestration_runs.payload, '$.status') = 'cancellation_requested'
                     THEN json_set(excluded.payload, '$.status', CASE
                         WHEN json_extract(excluded.payload, '$.finishedAt') IS NULL
                         THEN 'cancellation_requested' ELSE 'cancelled' END)
                     ELSE excluded.payload END
                 RETURNING json_extract(payload, '$.status')",
                params![run.id, run.started_at, payload],
                |row| row.get(0),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        // Bound telemetry storage without removing active runs.
        tx.execute(
            "DELETE FROM orchestration_runs WHERE id NOT IN (
                SELECT id FROM orchestration_runs ORDER BY started_at DESC LIMIT 500
             ) AND json_extract(payload, '$.finishedAt') IS NOT NULL",
            [],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
        Ok(status)
    }

    pub fn list_orchestration_runs(&self) -> Result<Vec<Run>, AppError> {
        let conn = lock_conn!(self.conn);
        let mut stmt = conn
            .prepare("SELECT payload FROM orchestration_runs ORDER BY started_at DESC LIMIT 100")
            .map_err(|e| AppError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| AppError::Database(e.to_string()))?;
        rows.map(|row| {
            let payload = row.map_err(|e| AppError::Database(e.to_string()))?;
            serde_json::from_str(&payload).map_err(|e| AppError::Database(e.to_string()))
        })
        .collect()
    }

    #[cfg(test)]
    pub(crate) fn get_orchestration_run(&self, id: &str) -> Result<Option<Run>, AppError> {
        let conn = lock_conn!(self.conn);
        let payload = conn
            .query_row(
                "SELECT payload FROM orchestration_runs WHERE id = ?1",
                params![id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| AppError::Database(e.to_string()))?;
        payload
            .map(|value| {
                serde_json::from_str(&value).map_err(|e| AppError::Database(e.to_string()))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running_trace() -> Run {
        Run {
            id: "run".into(),
            profile_id: "test".into(),
            app_type: "codex".into(),
            session_id: "session".into(),
            status: "running".into(),
            started_at: 1,
            finished_at: None,
            events: vec![],
        }
    }

    fn event(stage: &str) -> crate::orchestration::Event {
        crate::orchestration::Event {
            stage: stage.into(),
            at: 2,
            role: Some("worker".into()),
            input_tokens: None,
            output_tokens: None,
        }
    }

    #[test]
    fn late_orchestration_cancellation_preserves_the_finished_trace() {
        let db = Database::memory().unwrap();
        let mut run = running_trace();
        assert!(!db.request_orchestration_run_cancellation(&run.id).unwrap());
        db.save_orchestration_run(&run).unwrap();
        let observed = db.get_orchestration_run(&run.id).unwrap().unwrap();
        assert_eq!(observed.status, "running");

        run.status = "verified".into();
        run.finished_at = Some(3);
        run.events.push(event("worker_completed"));
        assert_eq!(db.save_orchestration_run(&run).unwrap(), "verified");
        assert!(!db
            .request_orchestration_run_cancellation(&observed.id)
            .unwrap());

        let stored = db.get_orchestration_run(&run.id).unwrap().unwrap();
        assert_eq!(stored.status, "verified");
        assert_eq!(stored.finished_at, Some(3));
        assert_eq!(stored.events.len(), 1);
        assert_eq!(stored.events[0].stage, "worker_completed");
    }

    #[test]
    fn orchestration_cancellation_survives_later_checkpoints_and_terminal_write() {
        let db = Database::memory().unwrap();
        let mut run = running_trace();
        run.events.push(event("worker_started"));
        assert_eq!(db.save_orchestration_run(&run).unwrap(), "running");
        assert!(db.request_orchestration_run_cancellation(&run.id).unwrap());
        assert!(!db.request_orchestration_run_cancellation(&run.id).unwrap());
        let requested = db.get_orchestration_run(&run.id).unwrap().unwrap();
        assert_eq!(requested.status, "cancellation_requested");
        assert_eq!(requested.events[0].stage, "worker_started");

        run.events.push(event("worker_completed"));
        assert_eq!(
            db.save_orchestration_run(&run).unwrap(),
            "cancellation_requested"
        );
        run.status = "fallback".into();
        run.finished_at = Some(3);
        assert_eq!(db.save_orchestration_run(&run).unwrap(), "cancelled");

        let stored = db.get_orchestration_run(&run.id).unwrap().unwrap();
        assert_eq!(stored.status, "cancelled");
        assert_eq!(stored.finished_at, Some(3));
        assert_eq!(stored.events.len(), 2);
        assert_eq!(stored.events[1].stage, "worker_completed");
    }

    #[test]
    fn settings_and_redacted_trace_round_trip() {
        let db = Database::memory().unwrap();
        assert!(!db.get_orchestration_settings().unwrap().enabled);
        db.save_orchestration_settings(&crate::orchestration::fixture())
            .unwrap();
        assert_eq!(db.get_orchestration_settings().unwrap().profiles.len(), 1);
        let run = Run {
            id: "run".into(),
            profile_id: "test".into(),
            app_type: "codex".into(),
            session_id: "session".into(),
            status: "verified".into(),
            started_at: 1,
            finished_at: Some(2),
            events: vec![],
        };
        db.save_orchestration_run(&run).unwrap();
        db.save_orchestration_run(&run).unwrap();
        assert_eq!(db.list_orchestration_runs().unwrap().len(), 1);
    }
}
