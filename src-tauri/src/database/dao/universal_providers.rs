//! 统一供应商 (Universal Provider) DAO
//!
//! 提供统一供应商的 CRUD 操作。

use crate::database::{lock_conn, to_json_string, Database};
use crate::error::AppError;
use crate::provider::UniversalProvider;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::HashMap;

/// 统一供应商的 Settings Key
const UNIVERSAL_PROVIDERS_KEY: &str = "universal_providers";

fn read_universal_providers(
    conn: &Connection,
) -> Result<HashMap<String, UniversalProvider>, AppError> {
    let current = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![UNIVERSAL_PROVIDERS_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| AppError::Database(error.to_string()))?;
    match current {
        Some(json) => serde_json::from_str(&json)
            .map_err(|error| AppError::Database(format!("解析统一供应商数据失败: {error}"))),
        None => Ok(HashMap::new()),
    }
}

fn write_universal_providers(
    conn: &Connection,
    providers: &HashMap<String, UniversalProvider>,
) -> Result<(), AppError> {
    let json = to_json_string(providers)?;
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![UNIVERSAL_PROVIDERS_KEY, json],
    )
    .map_err(|error| AppError::Database(error.to_string()))?;
    Ok(())
}

pub(crate) fn save_universal_provider_in_transaction(
    tx: &Transaction<'_>,
    provider: &UniversalProvider,
) -> Result<(), AppError> {
    let mut providers = read_universal_providers(tx)?;
    providers.insert(provider.id.clone(), provider.clone());
    write_universal_providers(tx, &providers)
}

pub(crate) fn delete_universal_provider_in_transaction(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<(), AppError> {
    let mut providers = read_universal_providers(tx)?;
    if providers.remove(id).is_some() {
        write_universal_providers(tx, &providers)?;
    }
    Ok(())
}

impl Database {
    /// 获取所有统一供应商
    pub fn get_all_universal_providers(
        &self,
    ) -> Result<HashMap<String, UniversalProvider>, AppError> {
        let conn = lock_conn!(self.conn);
        read_universal_providers(&conn)
    }

    /// 获取单个统一供应商
    pub fn get_universal_provider(&self, id: &str) -> Result<Option<UniversalProvider>, AppError> {
        let providers = self.get_all_universal_providers()?;
        Ok(providers.get(id).cloned())
    }

    /// 保存统一供应商（添加或更新）
    pub fn save_universal_provider(&self, provider: &UniversalProvider) -> Result<(), AppError> {
        let mut conn = lock_conn!(self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        save_universal_provider_in_transaction(&tx, provider)?;
        tx.commit()?;
        Ok(())
    }
}
