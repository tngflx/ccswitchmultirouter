//! 提示词数据访问对象
//!
//! 提供提示词（Prompt）的 CRUD 操作。

use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::prompt::Prompt;
use indexmap::IndexMap;
use rusqlite::{params, Connection, TransactionBehavior};

type PromptSetPlan<Outcome, Projection> = (Outcome, Option<(Vec<Prompt>, Projection)>);

impl Database {
    /// 获取指定应用类型的所有提示词
    pub fn get_prompts(&self, app_type: &str) -> Result<IndexMap<String, Prompt>, AppError> {
        let conn = lock_conn!(self.conn);
        Self::get_prompts_on_conn(&conn, app_type)
    }

    fn get_prompts_on_conn(
        conn: &Connection,
        app_type: &str,
    ) -> Result<IndexMap<String, Prompt>, AppError> {
        let mut stmt = conn
            .prepare(
                "SELECT id, name, content, description, enabled, created_at, updated_at
             FROM prompts WHERE app_type = ?1
             ORDER BY created_at ASC, id ASC",
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        let prompt_iter = stmt
            .query_map(params![app_type], |row| {
                let id: String = row.get(0)?;
                let name: String = row.get(1)?;
                let content: String = row.get(2)?;
                let description: Option<String> = row.get(3)?;
                let enabled: bool = row.get(4)?;
                let created_at: Option<i64> = row.get(5)?;
                let updated_at: Option<i64> = row.get(6)?;

                Ok((
                    id.clone(),
                    Prompt {
                        id,
                        name,
                        content,
                        description,
                        enabled,
                        created_at,
                        updated_at,
                    },
                ))
            })
            .map_err(|e| AppError::Database(e.to_string()))?;

        let mut prompts = IndexMap::new();
        for prompt_res in prompt_iter {
            let (id, prompt) = prompt_res.map_err(|e| AppError::Database(e.to_string()))?;
            prompts.insert(id, prompt);
        }
        Ok(prompts)
    }

    /// 保存提示词
    pub fn save_prompt(&self, app_type: &str, prompt: &Prompt) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        Self::save_prompt_on_conn(&conn, app_type, prompt)
    }

    fn save_prompt_on_conn(
        conn: &Connection,
        app_type: &str,
        prompt: &Prompt,
    ) -> Result<(), AppError> {
        conn.execute(
            "INSERT OR REPLACE INTO prompts (
                id, app_type, name, content, description, enabled, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                prompt.id,
                app_type,
                prompt.name,
                prompt.content,
                prompt.description,
                prompt.enabled,
                prompt.created_at,
                prompt.updated_at,
            ],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    /// Apply the changed rows and publish their live file while holding the same
    /// SQLite transaction that read the original prompt set.
    pub(crate) fn update_prompt_set<Outcome, Projection, Restore>(
        &self,
        app_type: &str,
        plan: impl FnOnce(
            IndexMap<String, Prompt>,
        ) -> Result<PromptSetPlan<Outcome, Projection>, AppError>,
        publish: impl FnOnce(Projection) -> Result<Restore, AppError>,
    ) -> Result<Outcome, AppError>
    where
        Restore: FnOnce() -> Result<(), AppError>,
    {
        let mut conn = lock_conn!(self.conn);
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| AppError::Database(error.to_string()))?;
        let (outcome, update) = plan(Self::get_prompts_on_conn(&transaction, app_type)?)?;
        let Some((changed, projection)) = update else {
            return Ok(outcome);
        };
        for prompt in changed {
            Self::save_prompt_on_conn(&transaction, app_type, &prompt)?;
        }
        let restore = publish(projection)?;
        if let Err(error) = transaction.commit() {
            if let Err(restore_error) = restore() {
                return Err(AppError::Message(format!(
                    "Prompt activation failed ({error}); restoring the live prompt also failed: {restore_error}"
                )));
            }
            return Err(AppError::Database(error.to_string()));
        }
        Ok(outcome)
    }

    /// 删除提示词
    pub fn delete_prompt(&self, app_type: &str, id: &str) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        conn.execute(
            "DELETE FROM prompts WHERE id = ?1 AND app_type = ?2",
            params![id, app_type],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }
}
