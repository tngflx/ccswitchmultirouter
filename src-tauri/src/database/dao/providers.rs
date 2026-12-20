use crate::database::{lock_conn, Database, ProviderRevision};
use crate::error::AppError;
use crate::protocol_compatibility::ProtocolCompatibilityRecord;
use crate::provider::{Provider, ProviderMeta, UniversalProvider};
use indexmap::IndexMap;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{HashMap, HashSet};

#[cfg(test)]
thread_local! {
    static CODEX_PROVIDER_LIST_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CurrentProviderSelection {
    Stale,
    Committed(Option<ProviderRevision>),
}

/// 将持久化的供应商配置规范化为 JSON 对象。
///
/// Provider 的前端契约要求 `settingsConfig` 始终可按对象读取。旧版导入、
/// 手工数据库编辑或历史写入可能留下 JSON `null`、标量、数组或损坏文本；
/// 它们不能越过 DAO 边界，否则首屏渲染会在读取配置字段时崩溃。
fn normalize_provider_settings_config(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(_) => value,
        _ => serde_json::Value::Object(serde_json::Map::new()),
    }
}

fn normalize_settings_for_app(app_type: &str, mut value: serde_json::Value) -> serde_json::Value {
    value = normalize_provider_settings_config(value);
    if app_type == crate::app_config::AppType::Codex.as_str() {
        crate::codex_multirouter::catalog::normalize_settings(&mut value);
    }
    value
}

fn parse_provider_settings_config_for_app(
    app_type: &str,
    settings_config_str: &str,
) -> serde_json::Value {
    let parsed = serde_json::from_str(settings_config_str).unwrap_or(serde_json::Value::Null);
    normalize_settings_for_app(app_type, parsed)
}

fn codex_route_ids(settings_config: &serde_json::Value) -> HashSet<String> {
    settings_config
        .pointer("/codexRouting/routes")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|route| route.get("id").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|route_id| !route_id.is_empty())
        .map(str::to_string)
        .collect()
}

type OmoProviderRow = (
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<usize>,
    Option<String>,
    String,
);

struct ProviderListRow {
    id: String,
    name: String,
    settings_config: String,
    website_url: Option<String>,
    category: Option<String>,
    created_at: Option<i64>,
    sort_index: Option<usize>,
    notes: Option<String>,
    icon: Option<String>,
    icon_color: Option<String>,
    meta: String,
    in_failover_queue: bool,
}

impl ProviderListRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            settings_config: row.get(2)?,
            website_url: row.get(3)?,
            category: row.get(4)?,
            created_at: row.get(5)?,
            sort_index: row.get(6)?,
            notes: row.get(7)?,
            icon: row.get(8)?,
            icon_color: row.get(9)?,
            meta: row.get(10)?,
            in_failover_queue: row.get(11)?,
        })
    }

    fn into_provider(self, app_type: &str) -> Provider {
        Provider {
            id: self.id,
            name: self.name,
            settings_config: parse_provider_settings_config_for_app(
                app_type,
                &self.settings_config,
            ),
            website_url: self.website_url,
            category: self.category,
            created_at: self.created_at,
            sort_index: self.sort_index,
            notes: self.notes,
            icon: self.icon,
            icon_color: self.icon_color,
            meta: Some(serde_json::from_str(&self.meta).unwrap_or_default()),
            in_failover_queue: self.in_failover_queue,
        }
    }
}

type ProviderEndpointRow = (String, String, Option<i64>);

struct ProviderListRows {
    providers: Vec<ProviderListRow>,
    endpoints: Vec<ProviderEndpointRow>,
}

impl ProviderListRows {
    fn read(conn: &Connection, app_type: &str, queued_only: bool) -> Result<Self, AppError> {
        #[cfg(test)]
        if app_type == "codex" {
            CODEX_PROVIDER_LIST_READS.with(|count| count.set(count.get() + 1));
        }
        let provider_sql = if queued_only {
            "SELECT id, name, settings_config, website_url, category, created_at, sort_index,
                    notes, icon, icon_color, meta, in_failover_queue
             FROM providers WHERE app_type = ?1 AND in_failover_queue = 1
             ORDER BY COALESCE(sort_index, 999999), id ASC"
        } else {
            "SELECT id, name, settings_config, website_url, category, created_at, sort_index,
                    notes, icon, icon_color, meta, in_failover_queue
             FROM providers WHERE app_type = ?1
             ORDER BY COALESCE(sort_index, 999999), created_at ASC, id ASC"
        };
        let mut statement = conn.prepare_cached(provider_sql)?;
        let providers = statement
            .query_map([app_type], ProviderListRow::read)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let endpoints = if providers.is_empty() {
            Vec::new()
        } else {
            let mut statement = conn.prepare_cached(
                "SELECT e.provider_id, e.url, e.added_at
                 FROM provider_endpoints e
                 JOIN providers p ON p.id = e.provider_id AND p.app_type = e.app_type
                 WHERE e.app_type = ?1 AND (?2 = 0 OR p.in_failover_queue = 1)
                 ORDER BY e.added_at ASC, e.url ASC",
            )?;
            let rows = statement.query_map(params![app_type, queued_only], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(Self {
            providers,
            endpoints,
        })
    }

    fn into_providers(self, app_type: &str) -> impl Iterator<Item = Provider> + '_ {
        let mut endpoints_by_provider = HashMap::<_, HashMap<_, _>>::new();
        for (provider_id, url, added_at) in self.endpoints {
            endpoints_by_provider
                .entry(provider_id)
                .or_default()
                .insert(
                    url.clone(),
                    crate::settings::CustomEndpoint {
                        url,
                        added_at: added_at.unwrap_or(0),
                        last_used: None,
                    },
                );
        }
        self.providers.into_iter().map(move |row| {
            let mut provider = row.into_provider(app_type);
            provider
                .meta
                .get_or_insert_with(ProviderMeta::default)
                .custom_endpoints = endpoints_by_provider
                .remove(&provider.id)
                .unwrap_or_default();
            provider
        })
    }
}

fn read_current_provider(conn: &Connection, app_type: &str) -> Result<Option<String>, AppError> {
    Ok(conn
        .prepare_cached("SELECT id FROM providers WHERE app_type = ?1 AND is_current = 1 LIMIT 1")?
        .query_row([app_type], |row| row.get(0))
        .optional()?)
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderSetDatabaseMutation {
    pub app_type: String,
    pub provider_id: String,
    pub provider: Option<Provider>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProviderSetDatabaseTransaction {
    pub mutations: Vec<ProviderSetDatabaseMutation>,
    pub profile_owner_ids: HashSet<String>,
    pub records: Vec<ProtocolCompatibilityRecord>,
    pub observations: Vec<ProtocolCompatibilityRecord>,
    pub replace_profile_provider_ids: HashSet<String>,
    pub setting_keys_to_delete: Vec<String>,
    pub universal_provider: Option<UniversalProvider>,
    pub current_provider_after: Option<(String, String)>,
    pub official_seed_current_after: Option<(String, String)>,
}

pub(crate) struct CodexProviderSetSnapshot {
    pub providers: HashMap<String, Provider>,
    pub current_provider: Option<String>,
    revision: ProviderRevision,
}

impl CodexProviderSetSnapshot {
    pub(crate) fn revision(&self) -> ProviderRevision {
        self.revision
    }

    fn matches(&self, db: &Database, tx: &Transaction<'_>) -> Result<bool, AppError> {
        if db.provider_revision_on_conn(tx)? == self.revision {
            return Ok(true);
        }
        // An external write or a write to another app can advance the revision
        // without changing the Codex graph used for planning.
        if read_current_provider(tx, "codex")? != self.current_provider {
            return Ok(false);
        }
        let rows = ProviderListRows::read(tx, "codex", false)?;
        if rows.providers.len() != self.providers.len() {
            return Ok(false);
        }
        let serialize = |provider: &Provider| {
            serde_json::to_value(provider).map_err(|_| {
                AppError::Database("Failed to compare Codex provider dependencies".to_string())
            })
        };
        for provider in rows.into_providers("codex") {
            let Some(expected) = self.providers.get(&provider.id) else {
                return Ok(false);
            };
            if serialize(&provider)? != serialize(expected)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Compare only fields persisted by a Provider mutation. Custom endpoints have
/// their own DAO rows and are not overwritten by an existing Provider update.
fn provider_persisted_snapshot(
    app_type: &str,
    provider: &Provider,
) -> Result<serde_json::Value, AppError> {
    let mut snapshot = provider.clone();
    snapshot.settings_config = normalize_settings_for_app(app_type, snapshot.settings_config);
    let mut meta = snapshot.meta.unwrap_or_default();
    meta.custom_endpoints.clear();
    snapshot.meta = Some(meta);
    serde_json::to_value(snapshot).map_err(|_| {
        AppError::Database("Failed to serialize provider ownership snapshot".to_string())
    })
}

fn assert_provider_unchanged_in_transaction(
    tx: &Transaction<'_>,
    app_type: &str,
    expected: &Provider,
) -> Result<(), AppError> {
    let current = tx
        .query_row(
            "SELECT name, settings_config, website_url, category, created_at, sort_index, notes,
                    icon, icon_color, meta, in_failover_queue
             FROM providers WHERE id = ?1 AND app_type = ?2",
            params![expected.id, app_type],
            |row| {
                let settings: String = row.get(1)?;
                let meta: String = row.get(9)?;
                Ok(Provider {
                    id: expected.id.clone(),
                    name: row.get(0)?,
                    settings_config: parse_provider_settings_config_for_app(app_type, &settings),
                    website_url: row.get(2)?,
                    category: row.get(3)?,
                    created_at: row.get(4)?,
                    sort_index: row.get(5)?,
                    notes: row.get(6)?,
                    icon: row.get(7)?,
                    icon_color: row.get(8)?,
                    meta: Some(serde_json::from_str::<ProviderMeta>(&meta).unwrap_or_default()),
                    in_failover_queue: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(|error| AppError::Database(error.to_string()))?;
    let current = current
        .as_ref()
        .map(|provider| provider_persisted_snapshot(app_type, provider))
        .transpose()?;
    let expected = provider_persisted_snapshot(app_type, expected)?;
    if current.as_ref() != Some(&expected) {
        // Never include snapshots: settings and metadata may contain credentials.
        return Err(AppError::Message("provider_update_conflict".to_string()));
    }
    Ok(())
}

fn ensure_official_seed_in_transaction(
    tx: &Transaction<'_>,
    app_type: &str,
    seed_id: &str,
) -> Result<(), AppError> {
    use crate::database::dao::providers_seed::OFFICIAL_SEEDS;

    let exists = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM providers WHERE id = ?1 AND app_type = ?2)",
            params![seed_id, app_type],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|error| AppError::Database(error.to_string()))?;
    if exists {
        return Ok(());
    }
    let seed = OFFICIAL_SEEDS
        .iter()
        .find(|seed| seed.id == seed_id && seed.app_type.as_str() == app_type)
        .ok_or_else(|| {
            AppError::Database(format!(
                "unknown official seed: id={seed_id}, app_type={app_type}"
            ))
        })?;
    let settings_config = serde_json::from_str(seed.settings_config_json).map_err(|error| {
        AppError::Database(format!("Seed JSON parse failed for {}: {error}", seed.id))
    })?;
    let next_sort_index = tx
        .query_row(
            "SELECT COALESCE(MAX(sort_index), -1) + 1 FROM providers WHERE app_type = ?1",
            params![app_type],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| AppError::Database(error.to_string()))?
        .max(0) as usize;
    let mut provider = Provider::with_id(
        seed.id.to_string(),
        seed.name.to_string(),
        settings_config,
        Some(seed.website_url.to_string()),
    );
    provider.category = Some("official".to_string());
    provider.icon = Some(seed.icon.to_string());
    provider.icon_color = Some(seed.icon_color.to_string());
    provider.sort_index = Some(next_sort_index);
    provider.created_at = Some(chrono::Utc::now().timestamp_millis());
    save_provider_in_transaction(tx, app_type, &provider)?;
    Ok(())
}

/// Returns whether the deleted row belonged to the failover queue.
fn delete_provider_row(tx: &Transaction<'_>, app_type: &str, id: &str) -> Result<bool, AppError> {
    Ok(tx
        .query_row(
            "DELETE FROM providers WHERE id = ?1 AND app_type = ?2 RETURNING in_failover_queue",
            params![id, app_type],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

pub(super) fn save_provider_in_transaction(
    tx: &Transaction<'_>,
    app_type: &str,
    provider: &Provider,
) -> Result<HashSet<String>, AppError> {
    let mut meta_clone = provider.meta.clone().unwrap_or_default();
    let endpoints = std::mem::take(&mut meta_clone.custom_endpoints);
    let existing: Option<(bool, bool, String)> = tx
        .query_row(
            "SELECT is_current, in_failover_queue, settings_config
             FROM providers WHERE id = ?1 AND app_type = ?2",
            params![provider.id, app_type],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| AppError::Database(error.to_string()))?;
    let is_update = existing.is_some();
    let mut settings_config =
        normalize_settings_for_app(app_type, provider.settings_config.clone());
    if app_type == crate::app_config::AppType::Codex.as_str()
        && crate::codex_multirouter::schema::strip_v2_route_inherited_fields(&mut settings_config)
    {
        log::warn!(
            "[CodexMultiRouter] stripped schema v2 inherited route snapshots before persisting provider {}",
            provider.id
        );
    }
    let (is_current, in_failover_queue, removed_route_ids) = match existing {
        Some((is_current, in_failover_queue, previous_settings)) => {
            let removed_route_ids = if app_type == "codex" {
                let previous = parse_provider_settings_config_for_app(app_type, &previous_settings);
                codex_route_ids(&previous)
                    .difference(&codex_route_ids(&settings_config))
                    .cloned()
                    .collect()
            } else {
                HashSet::new()
            };
            (is_current, in_failover_queue, removed_route_ids)
        }
        None => (false, provider.in_failover_queue, HashSet::new()),
    };
    let settings_json = serde_json::to_string(&settings_config).map_err(|error| {
        AppError::Database(format!("Failed to serialize settings_config: {error}"))
    })?;
    let meta_json = serde_json::to_string(&meta_clone)
        .map_err(|error| AppError::Database(format!("Failed to serialize meta: {error}")))?;

    if is_update {
        tx.execute(
            "UPDATE providers SET
                name = ?1, settings_config = ?2, website_url = ?3, category = ?4,
                created_at = ?5, sort_index = ?6, notes = ?7, icon = ?8,
                icon_color = ?9, meta = ?10, is_current = ?11, in_failover_queue = ?12
             WHERE id = ?13 AND app_type = ?14",
            params![
                provider.name,
                settings_json,
                provider.website_url,
                provider.category,
                provider.created_at,
                provider.sort_index,
                provider.notes,
                provider.icon,
                provider.icon_color,
                meta_json,
                is_current,
                in_failover_queue,
                provider.id,
                app_type,
            ],
        )
        .map_err(|error| AppError::Database(error.to_string()))?;
    } else {
        tx.execute(
            "INSERT INTO providers (
                id, app_type, name, settings_config, website_url, category,
                created_at, sort_index, notes, icon, icon_color, meta, is_current, in_failover_queue
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                provider.id,
                app_type,
                provider.name,
                settings_json,
                provider.website_url,
                provider.category,
                provider.created_at,
                provider.sort_index,
                provider.notes,
                provider.icon,
                provider.icon_color,
                meta_json,
                is_current,
                in_failover_queue,
            ],
        )
        .map_err(|error| AppError::Database(error.to_string()))?;
        for (url, endpoint) in endpoints {
            tx.execute(
                "INSERT INTO provider_endpoints (provider_id, app_type, url, added_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![provider.id, app_type, url, endpoint.added_at],
            )
            .map_err(|error| AppError::Database(error.to_string()))?;
        }
    }
    Ok(removed_route_ids)
}

impl Database {
    #[cfg(test)]
    pub(crate) fn codex_provider_list_read_count() -> usize {
        CODEX_PROVIDER_LIST_READS.with(std::cell::Cell::get)
    }

    pub fn get_all_providers(
        &self,
        app_type: &str,
    ) -> Result<IndexMap<String, Provider>, AppError> {
        Ok(self
            .read_provider_list(app_type, false)?
            .map(|provider| (provider.id.clone(), provider))
            .collect())
    }

    /// Read only queue members in the same order as the failover queue UI.
    pub fn get_failover_providers(&self, app_type: &str) -> Result<Vec<Provider>, AppError> {
        Ok(self.read_provider_list(app_type, true)?.collect())
    }

    fn read_provider_list<'a>(
        &self,
        app_type: &'a str,
        queued_only: bool,
    ) -> Result<impl Iterator<Item = Provider> + 'a, AppError> {
        let read_error = |error: rusqlite::Error| AppError::Database(error.to_string());
        // Copy the raw rows under the shared connection lock; catalog parsing can be expensive.
        let rows = {
            let mut conn = lock_conn!(self.conn);
            let tx = conn.transaction().map_err(read_error)?;
            let rows = ProviderListRows::read(&tx, app_type, queued_only)?;
            tx.commit().map_err(read_error)?;
            rows
        };
        Ok(rows.into_providers(app_type))
    }

    /// The provider graph, endpoints and current selection must come from the
    /// same SQLite read transaction.
    pub(crate) fn read_codex_provider_set_snapshot(
        &self,
    ) -> Result<CodexProviderSetSnapshot, AppError> {
        let (rows, current_provider, revision) = {
            let mut conn = lock_conn!(self.conn);
            let tx = conn
                .transaction()
                .map_err(|error| AppError::Database(error.to_string()))?;
            let revision = self.provider_revision_on_conn(&tx)?;
            let rows = ProviderListRows::read(&tx, "codex", false)?;
            let current_provider = read_current_provider(&tx, "codex")?;
            tx.commit()
                .map_err(|error| AppError::Database(error.to_string()))?;
            (rows, current_provider, revision)
        };
        Ok(CodexProviderSetSnapshot {
            providers: rows
                .into_providers("codex")
                .map(|provider| (provider.id.clone(), provider))
                .collect(),
            current_provider,
            revision,
        })
    }

    pub fn get_current_provider(&self, app_type: &str) -> Result<Option<String>, AppError> {
        let conn = lock_conn!(self.conn);
        read_current_provider(&conn, app_type)
    }

    /// Check provider existence without loading or parsing its full catalog row.
    pub fn provider_exists(&self, id: &str, app_type: &str) -> Result<bool, AppError> {
        let conn = lock_conn!(self.conn);
        let result = conn.query_row(
            "SELECT 1 FROM providers WHERE id = ?1 AND app_type = ?2 LIMIT 1",
            params![id, app_type],
            |_| Ok(()),
        );

        match result {
            Ok(()) => Ok(true),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(error) => Err(AppError::Database(error.to_string())),
        }
    }

    pub fn get_provider_by_id(
        &self,
        id: &str,
        app_type: &str,
    ) -> Result<Option<Provider>, AppError> {
        let row = {
            let conn = lock_conn!(self.conn);
            Self::read_provider_by_id(&conn, id, app_type)?
        };
        Ok(row.map(|row| row.into_provider(app_type)))
    }

    pub(crate) fn get_providers_by_id<'a>(
        &self,
        app_type: &str,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, Provider>, AppError> {
        let rows = {
            let mut conn = lock_conn!(self.conn);
            let snapshot = conn.transaction()?;
            let mut rows = Vec::new();
            for id in ids {
                if let Some(row) = Self::read_provider_by_id(&snapshot, id, app_type)? {
                    rows.push(row);
                }
            }
            snapshot.commit()?;
            rows
        };
        Ok(rows
            .into_iter()
            .map(|row| (row.id.clone(), row.into_provider(app_type)))
            .collect())
    }

    fn read_provider_by_id(
        conn: &rusqlite::Connection,
        id: &str,
        app_type: &str,
    ) -> Result<Option<ProviderListRow>, AppError> {
        conn.prepare_cached(
            "SELECT id, name, settings_config, website_url, category, created_at, sort_index,
                    notes, icon, icon_color, meta, in_failover_queue
             FROM providers WHERE id = ?1 AND app_type = ?2",
        )
        .and_then(|mut stmt| {
            stmt.query_row(params![id, app_type], ProviderListRow::read)
                .optional()
        })
        .map_err(|error| AppError::Database(error.to_string()))
    }

    pub fn save_provider(&self, app_type: &str, provider: &Provider) -> Result<(), AppError> {
        self.save_provider_with_protocol_profiles(app_type, provider, &[])
    }

    pub fn save_provider_with_protocol_profile(
        &self,
        app_type: &str,
        provider: &Provider,
        record: &ProtocolCompatibilityRecord,
    ) -> Result<(), AppError> {
        self.save_provider_with_protocol_profiles(app_type, provider, std::slice::from_ref(record))
    }

    pub fn save_provider_with_protocol_profiles(
        &self,
        app_type: &str,
        provider: &Provider,
        records: &[ProtocolCompatibilityRecord],
    ) -> Result<(), AppError> {
        self.save_provider_with_protocol_profiles_for_related_providers(
            app_type,
            provider,
            records,
            &HashSet::new(),
        )
    }

    pub(crate) fn save_provider_with_protocol_profiles_for_related_providers(
        &self,
        app_type: &str,
        provider: &Provider,
        records: &[ProtocolCompatibilityRecord],
        related_provider_ids: &HashSet<String>,
    ) -> Result<(), AppError> {
        if records.iter().any(|record| {
            record.target.provider_id != provider.id
                && !related_provider_ids.contains(&record.target.provider_id)
        }) {
            return Err(AppError::InvalidInput(
                "protocol compatibility profile does not belong to the Provider being saved"
                    .to_string(),
            ));
        }
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| AppError::Database(e.to_string()))?;
        let removed_route_ids = save_provider_in_transaction(&tx, app_type, provider)?;

        for record in records {
            super::protocol_compatibility::save_protocol_compatibility_result_in_transaction(
                &tx, record,
            )?;
        }
        if app_type == "codex" {
            super::protocol_compatibility::delete_protocol_state_for_routes_in_transaction(
                &tx,
                &provider.id,
                &removed_route_ids,
            )?;
        }

        tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    pub(crate) fn apply_provider_set_with_protocol_state_and_setting_cleanup(
        &self,
        mutations: &[(&str, &str, Option<&Provider>)],
        profile_owner_id: Option<&str>,
        records: &[ProtocolCompatibilityRecord],
        observations: &[ProtocolCompatibilityRecord],
        related_provider_ids: &HashSet<String>,
        setting_keys_to_delete: &[String],
    ) -> Result<(), AppError> {
        self.apply_provider_set_with_protocol_state_setting_cleanup_and_universal_upsert(
            mutations,
            profile_owner_id,
            records,
            observations,
            related_provider_ids,
            setting_keys_to_delete,
            None,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "this private transaction boundary keeps every atomic Provider Set mutation explicit"
    )]
    pub(crate) fn apply_provider_set_with_protocol_state_setting_cleanup_and_universal_upsert(
        &self,
        mutations: &[(&str, &str, Option<&Provider>)],
        profile_owner_id: Option<&str>,
        records: &[ProtocolCompatibilityRecord],
        observations: &[ProtocolCompatibilityRecord],
        related_provider_ids: &HashSet<String>,
        setting_keys_to_delete: &[String],
        universal_provider: Option<&UniversalProvider>,
    ) -> Result<(), AppError> {
        let mut profile_owner_ids = related_provider_ids.clone();
        if let Some(profile_owner_id) = profile_owner_id {
            profile_owner_ids.insert(profile_owner_id.to_string());
        }
        self.apply_provider_set_database_transaction(ProviderSetDatabaseTransaction {
            mutations: mutations
                .iter()
                .map(
                    |(app_type, provider_id, provider)| ProviderSetDatabaseMutation {
                        app_type: (*app_type).to_string(),
                        provider_id: (*provider_id).to_string(),
                        provider: provider.cloned(),
                    },
                )
                .collect(),
            profile_owner_ids,
            records: records.to_vec(),
            observations: observations.to_vec(),
            replace_profile_provider_ids: HashSet::new(),
            setting_keys_to_delete: setting_keys_to_delete.to_vec(),
            universal_provider: universal_provider.cloned(),
            current_provider_after: None,
            official_seed_current_after: None,
        })
    }

    pub(crate) fn apply_provider_set_database_transaction(
        &self,
        mutation: ProviderSetDatabaseTransaction,
    ) -> Result<(), AppError> {
        self.apply_provider_set_database_transaction_if_unchanged(mutation, None)
    }

    /// The ownership comparison and every Provider Set write share one IMMEDIATE
    /// transaction. A refresh must not overwrite an edit committed after discovery
    /// began, nor recreate a provider deleted while discovery was in flight.
    pub(crate) fn apply_provider_set_database_transaction_if_unchanged(
        &self,
        mutation: ProviderSetDatabaseTransaction,
        expected_provider: Option<(&str, &Provider)>,
    ) -> Result<(), AppError> {
        self.apply_provider_set_database_transaction_with_snapshot(
            mutation,
            expected_provider,
            None,
        )
    }

    pub(crate) fn apply_provider_set_database_transaction_with_snapshot(
        &self,
        mutation: ProviderSetDatabaseTransaction,
        expected_provider: Option<(&str, &Provider)>,
        snapshot: Option<&CodexProviderSetSnapshot>,
    ) -> Result<(), AppError> {
        self.apply_provider_set_database_transaction_inner(
            mutation,
            expected_provider,
            snapshot,
            None,
        )
    }

    pub(crate) fn delete_universal_provider_set(
        &self,
        id: &str,
        mutation: ProviderSetDatabaseTransaction,
    ) -> Result<(), AppError> {
        self.apply_provider_set_database_transaction_inner(mutation, None, None, Some(id))
    }

    fn apply_provider_set_database_transaction_inner(
        &self,
        mutation: ProviderSetDatabaseTransaction,
        expected_provider: Option<(&str, &Provider)>,
        snapshot: Option<&CodexProviderSetSnapshot>,
        universal_provider_to_delete: Option<&str>,
    ) -> Result<(), AppError> {
        if mutation.current_provider_after.is_some()
            && mutation.official_seed_current_after.is_some()
        {
            return Err(AppError::InvalidInput(
                "Provider set transaction contains conflicting current-provider transitions"
                    .to_string(),
            ));
        }
        if mutation.records.iter().any(|record| {
            !mutation
                .profile_owner_ids
                .contains(&record.target.provider_id)
        }) {
            return Err(AppError::InvalidInput(
                "protocol compatibility profile does not belong to the Provider set being saved"
                    .to_string(),
            ));
        }
        if mutation.observations.iter().any(|record| {
            !mutation
                .profile_owner_ids
                .contains(&record.target.provider_id)
        }) {
            return Err(AppError::InvalidInput(
                "protocol probe observation does not belong to the Provider set being saved"
                    .to_string(),
            ));
        }
        let mut mutation_keys = HashSet::new();
        for item in &mutation.mutations {
            if item
                .provider
                .as_ref()
                .is_some_and(|provider| provider.id != item.provider_id)
            {
                return Err(AppError::InvalidInput(format!(
                    "Provider mutation id mismatch: expected {}",
                    item.provider_id
                )));
            }
            if !mutation_keys.insert((item.app_type.clone(), item.provider_id.clone())) {
                return Err(AppError::InvalidInput(format!(
                    "Provider set contains duplicate mutation for {}/{}",
                    item.app_type, item.provider_id
                )));
            }
        }

        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| AppError::Database(error.to_string()))?;
        if let Some((app_type, expected)) = expected_provider {
            assert_provider_unchanged_in_transaction(&tx, app_type, expected)?;
        }
        if let Some(snapshot) = snapshot {
            if !snapshot.matches(self, &tx)? {
                return Err(AppError::InvalidInput(
                    "codex_provider_set_dependency_changed".to_string(),
                ));
            }
        }
        if let Some(provider) = mutation.universal_provider.as_ref() {
            super::universal_providers::save_universal_provider_in_transaction(&tx, provider)?;
        }
        for provider_id in &mutation.replace_profile_provider_ids {
            tx.execute(
                "DELETE FROM protocol_compatibility_profiles WHERE provider_id = ?1",
                params![provider_id],
            )
            .map_err(|error| AppError::Database(error.to_string()))?;
        }
        let mut deleted_codex_provider_ids = HashSet::new();
        let mut affected_queues = HashSet::new();
        let mut removed_codex_routes = HashMap::<String, HashSet<String>>::new();
        for item in &mutation.mutations {
            if let Some(provider) = item.provider.as_ref() {
                let removed_route_ids =
                    save_provider_in_transaction(&tx, &item.app_type, provider)?;
                if item.app_type == "codex" && !removed_route_ids.is_empty() {
                    removed_codex_routes
                        .entry(provider.id.clone())
                        .or_default()
                        .extend(removed_route_ids);
                }
            } else {
                if delete_provider_row(&tx, &item.app_type, &item.provider_id)? {
                    affected_queues.insert(item.app_type.as_str());
                }
                if item.app_type == "codex" {
                    deleted_codex_provider_ids.insert(item.provider_id.clone());
                }
            }
        }
        // A later insert in the same batch can replace a deleted queue member.
        for app_type in affected_queues {
            super::failover::ensure_active_failover_has_provider(&tx, app_type)?;
        }
        for record in &mutation.records {
            super::protocol_compatibility::save_protocol_compatibility_result_in_transaction(
                &tx, record,
            )?;
        }
        for observation in &mutation.observations {
            super::protocol_compatibility::save_protocol_probe_observation_in_transaction(
                &tx,
                observation,
            )?;
        }
        for key in &mutation.setting_keys_to_delete {
            tx.execute("DELETE FROM settings WHERE key = ?1", params![key])
                .map_err(|error| AppError::Database(error.to_string()))?;
        }
        for provider_id in deleted_codex_provider_ids {
            super::protocol_compatibility::delete_protocol_state_for_provider_in_transaction(
                &tx,
                &provider_id,
            )?;
        }
        for (provider_id, route_ids) in removed_codex_routes {
            super::protocol_compatibility::delete_protocol_state_for_routes_in_transaction(
                &tx,
                &provider_id,
                &route_ids,
            )?;
        }
        if let Some((app_type, provider_id)) = mutation.official_seed_current_after.as_ref() {
            ensure_official_seed_in_transaction(&tx, app_type, provider_id)?;
        }
        let current_provider_after = mutation
            .current_provider_after
            .as_ref()
            .or(mutation.official_seed_current_after.as_ref());
        if let Some((app_type, provider_id)) = current_provider_after {
            tx.execute(
                "UPDATE providers SET is_current = 0 WHERE app_type = ?1",
                params![app_type],
            )
            .map_err(|error| AppError::Database(error.to_string()))?;
            let changed = tx
                .execute(
                    "UPDATE providers SET is_current = 1 WHERE id = ?1 AND app_type = ?2",
                    params![provider_id, app_type],
                )
                .map_err(|error| AppError::Database(error.to_string()))?;
            if changed != 1 {
                return Err(AppError::InvalidInput(format!(
                    "Provider set current target does not exist: {app_type}/{provider_id}"
                )));
            }
        }
        if let Some(id) = universal_provider_to_delete {
            super::universal_providers::delete_universal_provider_in_transaction(&tx, id)?;
        }
        tx.commit()
            .map_err(|error| AppError::Database(error.to_string()))
    }

    pub fn delete_provider(&self, app_type: &str, id: &str) -> Result<(), AppError> {
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction()
            .map_err(|error| AppError::Database(error.to_string()))?;
        if delete_provider_row(&tx, app_type, id)? {
            super::failover::ensure_active_failover_has_provider(&tx, app_type)?;
        }
        if app_type == "codex" {
            super::protocol_compatibility::delete_protocol_state_for_provider_in_transaction(
                &tx, id,
            )?;
        } else if app_type == "openclaw" {
            // TE descriptor 随明确删除其长期 Provider 而撤销；普通 Provider 不受影响。
            tx.execute(
                "DELETE FROM te_provider_descriptors WHERE provider_id = ?1",
                [id],
            )
            .map_err(|error| AppError::Database(error.to_string()))?;
        }
        tx.commit()
            .map_err(|error| AppError::Database(error.to_string()))
    }

    pub fn set_current_provider(&self, app_type: &str, id: &str) -> Result<(), AppError> {
        self.set_current_provider_with_revision(app_type, id, None)?;
        Ok(())
    }

    /// Select a provider and optionally prove that the selection was the only
    /// database change since a projection was prepared.
    ///
    /// The conditional selection samples its revision inside an immediate
    /// transaction to exclude external writers until commit. A stale revision
    /// skips selection. A committed selection can lack a receipt if a trigger
    /// changed provider inputs, and later writers invalidate the receipt at use.
    pub(crate) fn set_current_provider_with_revision(
        &self,
        app_type: &str,
        id: &str,
        prepared: Option<ProviderRevision>,
    ) -> Result<CurrentProviderSelection, AppError> {
        let mut conn = lock_conn!(self.conn);
        let tx = if prepared.is_some() {
            conn.transaction_with_behavior(TransactionBehavior::Immediate)
        } else {
            conn.transaction()
        }
        .map_err(|e| AppError::Database(e.to_string()))?;
        if let Some(prepared) = prepared {
            if self.provider_revision_on_conn(&tx)? != prepared {
                return Ok(CurrentProviderSelection::Stale);
            }
        }

        let reset_count = tx
            .execute(
                "UPDATE providers SET is_current = 0 WHERE app_type = ?1",
                params![app_type],
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        let select_count = tx
            .execute(
                "UPDATE providers SET is_current = 1 WHERE id = ?1 AND app_type = ?2",
                params![id, app_type],
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        let receipt = prepared.and_then(|before| {
            let after = self.provider_revision_on_conn(&tx).ok()?;
            let expected_local = before
                .local
                .saturating_add((reset_count + select_count) as u64);
            (select_count == 1
                && after.external == before.external
                && after.local == expected_local)
                .then_some(after)
        });
        tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
        Ok(CurrentProviderSelection::Committed(receipt))
    }

    pub fn update_provider_settings_config(
        &self,
        app_type: &str,
        provider_id: &str,
        settings_config: &serde_json::Value,
    ) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        conn.execute(
            "UPDATE providers SET settings_config = ?1 WHERE id = ?2 AND app_type = ?3",
            params![
                serde_json::to_string(&normalize_settings_for_app(
                    app_type,
                    settings_config.clone()
                ))
                .map_err(|e| AppError::Database(format!(
                    "Failed to serialize settings_config: {e}"
                )))?,
                provider_id,
                app_type
            ],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    /// Atomically replace only `settingsConfig.codexRouting.subagentV2` in the latest Codex
    /// provider row. The read and write share one IMMEDIATE transaction so an editor snapshot
    /// can never overwrite catalog, alias, route, credential, or future-field refreshes that
    /// committed before this operation acquired the writer boundary.
    pub fn update_codex_subagent_v2<M, V>(
        &self,
        provider_id: &str,
        mutate: M,
        validate: V,
    ) -> Result<serde_json::Value, AppError>
    where
        M: FnOnce(&serde_json::Value) -> Result<serde_json::Value, AppError>,
        V: FnOnce(&serde_json::Value) -> Result<(), AppError>,
    {
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AppError::Database(e.to_string()))?;
        let settings_config_str = tx
            .query_row(
                "SELECT settings_config FROM providers WHERE id = ?1 AND app_type = 'codex'",
                params![provider_id],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => {
                    AppError::InvalidInput("Codex provider does not exist".to_string())
                }
                other => AppError::Database(other.to_string()),
            })?;
        let mut settings_config =
            parse_provider_settings_config_for_app("codex", &settings_config_str);
        let subagent_v2 = mutate(&settings_config)?;
        let settings = settings_config.as_object_mut().ok_or_else(|| {
            AppError::Database("Provider settings normalization failed".to_string())
        })?;
        let routing = settings
            .entry("codexRouting".to_string())
            .or_insert_with(|| serde_json::json!({}));
        if !routing.is_object() {
            *routing = serde_json::json!({});
        }
        routing
            .as_object_mut()
            .ok_or_else(|| AppError::Database("Codex routing normalization failed".to_string()))?
            .insert("subagentV2".to_string(), subagent_v2);
        validate(&settings_config)?;
        let serialized = serde_json::to_string(&settings_config)
            .map_err(|e| AppError::Database(format!("Failed to serialize settings_config: {e}")))?;
        let changed = tx
            .execute(
                "UPDATE providers SET settings_config = ?1 WHERE id = ?2 AND app_type = 'codex'",
                params![serialized, provider_id],
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        if changed != 1 {
            return Err(AppError::Database(
                "Focused Codex subagent V2 update changed an unexpected row count".to_string(),
            ));
        }
        tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
        Ok(settings_config)
    }

    /// Merge a focused Sub-Agent policy edit against the latest router and source
    /// providers under one writer boundary. The callback must not query this DB.
    pub(crate) fn update_codex_subagent_policy<M>(
        &self,
        provider_id: &str,
        mutate: M,
    ) -> Result<serde_json::Value, AppError>
    where
        M: FnOnce(&mut Provider, &HashMap<String, Provider>) -> Result<(), AppError>,
    {
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| AppError::Database(error.to_string()))?;
        let providers = {
            let mut stmt = tx.prepare(
                "SELECT id, name, settings_config, website_url, category, created_at, sort_index,
                        notes, icon, icon_color, meta, in_failover_queue
                 FROM providers WHERE app_type = 'codex'",
            ).map_err(|error| AppError::Database(error.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let settings: String = row.get(2)?;
                    let meta: String = row.get(10)?;
                    Ok(Provider {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        settings_config: parse_provider_settings_config_for_app("codex", &settings),
                        website_url: row.get(3)?,
                        category: row.get(4)?,
                        created_at: row.get(5)?,
                        sort_index: row.get(6)?,
                        notes: row.get(7)?,
                        icon: row.get(8)?,
                        icon_color: row.get(9)?,
                        meta: Some(serde_json::from_str::<ProviderMeta>(&meta).unwrap_or_default()),
                        in_failover_queue: row.get(11)?,
                    })
                })
                .map_err(|error| AppError::Database(error.to_string()))?;
            let mut providers = HashMap::new();
            for row in rows {
                let provider = row.map_err(|error| AppError::Database(error.to_string()))?;
                providers.insert(provider.id.clone(), provider);
            }
            providers
        };
        let mut provider = providers
            .get(provider_id)
            .cloned()
            .ok_or_else(|| AppError::InvalidInput("Codex provider does not exist".to_string()))?;
        mutate(&mut provider, &providers)?;
        let serialized = serde_json::to_string(&provider.settings_config).map_err(|_| {
            AppError::Database("Failed to serialize focused Sub-Agent policy".to_string())
        })?;
        let changed = tx
            .execute(
                "UPDATE providers SET settings_config = ?1 WHERE id = ?2 AND app_type = 'codex'",
                params![serialized, provider_id],
            )
            .map_err(|error| AppError::Database(error.to_string()))?;
        if changed != 1 {
            return Err(AppError::Database(
                "Focused Sub-Agent policy update changed an unexpected row count".to_string(),
            ));
        }
        tx.commit()
            .map_err(|error| AppError::Database(error.to_string()))?;
        Ok(provider.settings_config)
    }

    pub fn add_custom_endpoint(
        &self,
        app_type: &str,
        provider_id: &str,
        url: &str,
    ) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        let added_at = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO provider_endpoints (provider_id, app_type, url, added_at) VALUES (?1, ?2, ?3, ?4)",
            params![provider_id, app_type, url, added_at],
        ).map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    pub fn remove_custom_endpoint(
        &self,
        app_type: &str,
        provider_id: &str,
        url: &str,
    ) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        conn.execute(
            "DELETE FROM provider_endpoints WHERE provider_id = ?1 AND app_type = ?2 AND url = ?3",
            params![provider_id, app_type, url],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    pub fn set_omo_provider_current(
        &self,
        app_type: &str,
        provider_id: &str,
        category: &str,
    ) -> Result<(), AppError> {
        let mut conn = lock_conn!(self.conn);
        let tx = conn
            .transaction()
            .map_err(|e| AppError::Database(e.to_string()))?;
        tx.execute(
            "UPDATE providers SET is_current = 0 WHERE app_type = ?1 AND category = ?2",
            params![app_type, category],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        // OMO ↔ OMO Slim mutually exclusive: deactivate the opposite category
        let opposite = match category {
            "omo" => Some("omo-slim"),
            "omo-slim" => Some("omo"),
            _ => None,
        };
        if let Some(opp) = opposite {
            tx.execute(
                "UPDATE providers SET is_current = 0 WHERE app_type = ?1 AND category = ?2",
                params![app_type, opp],
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
        let updated = tx
            .execute(
                "UPDATE providers SET is_current = 1 WHERE id = ?1 AND app_type = ?2 AND category = ?3",
                params![provider_id, app_type, category],
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        if updated != 1 {
            return Err(AppError::Database(format!(
                "Failed to set {category} provider current: provider '{provider_id}' not found in app '{app_type}'"
            )));
        }
        tx.commit().map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    pub fn is_omo_provider_current(
        &self,
        app_type: &str,
        provider_id: &str,
        category: &str,
    ) -> Result<bool, AppError> {
        let conn = lock_conn!(self.conn);
        match conn.query_row(
            "SELECT is_current FROM providers
             WHERE id = ?1 AND app_type = ?2 AND category = ?3",
            params![provider_id, app_type, category],
            |row| row.get(0),
        ) {
            Ok(is_current) => Ok(is_current),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(AppError::Database(e.to_string())),
        }
    }

    pub fn clear_omo_provider_current(
        &self,
        app_type: &str,
        provider_id: &str,
        category: &str,
    ) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        conn.execute(
            "UPDATE providers SET is_current = 0
             WHERE id = ?1 AND app_type = ?2 AND category = ?3",
            params![provider_id, app_type, category],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    pub fn get_current_omo_provider(
        &self,
        app_type: &str,
        category: &str,
    ) -> Result<Option<Provider>, AppError> {
        let conn = lock_conn!(self.conn);
        let row_data: Result<OmoProviderRow, rusqlite::Error> = conn.query_row(
            "SELECT id, name, settings_config, category, created_at, sort_index, notes, meta
             FROM providers
             WHERE app_type = ?1 AND category = ?2 AND is_current = 1
             LIMIT 1",
            params![app_type, category],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        );

        let (id, name, settings_config_str, _row_category, created_at, sort_index, notes, meta_str) =
            match row_data {
                Ok(v) => v,
                Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
                Err(e) => return Err(AppError::Database(e.to_string())),
            };

        let settings_config =
            parse_provider_settings_config_for_app(app_type, &settings_config_str);
        let meta: crate::provider::ProviderMeta = if meta_str.trim().is_empty() {
            crate::provider::ProviderMeta::default()
        } else {
            serde_json::from_str(&meta_str).map_err(|e| {
                AppError::Database(format!(
                    "Failed to parse {category} provider meta (provider_id={id}): {e}"
                ))
            })?
        };

        Ok(Some(Provider {
            id,
            name,
            settings_config,
            website_url: None,
            category: Some(category.to_string()),
            created_at,
            sort_index,
            notes,
            meta: Some(meta),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }))
    }

    /// 判断 providers 表是否为空（全 app_type 一起算）。
    ///
    /// 用于区分"全新安装"和"升级用户"：在启动流程 import/seed 之前调用。
    /// 使用 `EXISTS` 短路查询，比 `COUNT(*)` 在将来表变大时更高效。
    pub fn is_providers_empty(&self) -> Result<bool, AppError> {
        let conn = lock_conn!(self.conn);
        let exists: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM providers)", [], |row| {
                row.get(0)
            })
            .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(!exists)
    }

    /// 仅获取指定 app 下所有 provider 的 id 集合。
    ///
    /// 比 `get_all_providers` 轻量得多：只读 id 列、无 endpoint 子查询。
    /// 用于只需要做存在性检查的场景（如 additive 模式的 live 同步去重）。
    pub fn get_provider_ids(&self, app_type: &str) -> Result<HashSet<String>, AppError> {
        let conn = lock_conn!(self.conn);
        let mut stmt = conn
            .prepare("SELECT id FROM providers WHERE app_type = ?1")
            .map_err(|e| AppError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![app_type], |row| row.get::<_, String>(0))
            .map_err(|e| AppError::Database(e.to_string()))?;
        let mut ids = HashSet::new();
        for row in rows {
            ids.insert(row.map_err(|e| AppError::Database(e.to_string()))?);
        }
        Ok(ids)
    }

    /// 判断指定 app 下是否已存在任意 provider。
    ///
    /// 启动阶段的 live import 需要使用这个更严格的判断：
    /// 只要该 app 已经有任何 provider（包括官方 seed），就不应再自动导入 `default`。
    pub fn has_any_provider_for_app(&self, app_type: &str) -> Result<bool, AppError> {
        let conn = lock_conn!(self.conn);
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM providers WHERE app_type = ?1)",
                params![app_type],
                |row| row.get(0),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(exists)
    }

    /// 判断指定 app 下是否存在非官方种子的供应商。
    ///
    /// 比 `get_all_providers` 轻量得多：只读 id 列、无 endpoint 子查询、首条命中即返回。
    /// 用于 `import_default_config` 决定是否跳过 live 导入。
    pub fn has_non_official_seed_provider(&self, app_type: &str) -> Result<bool, AppError> {
        use crate::database::dao::providers_seed::is_official_seed_id;
        let conn = lock_conn!(self.conn);
        let mut stmt = conn
            .prepare("SELECT id FROM providers WHERE app_type = ?1")
            .map_err(|e| AppError::Database(e.to_string()))?;
        let mut rows = stmt
            .query(params![app_type])
            .map_err(|e| AppError::Database(e.to_string()))?;
        while let Some(row) = rows.next().map_err(|e| AppError::Database(e.to_string()))? {
            let id: String = row.get(0).map_err(|e| AppError::Database(e.to_string()))?;
            if !is_official_seed_id(&id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 计算指定 app 下一个可用的 sort_index（追加到末尾）。
    fn next_sort_index_for_app(&self, app_type: &str) -> Result<usize, AppError> {
        let conn = lock_conn!(self.conn);
        let max: Option<i64> = conn
            .query_row(
                "SELECT MAX(sort_index) FROM providers WHERE app_type = ?1",
                params![app_type],
                |row| row.get(0),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(max.map(|v| (v + 1) as usize).unwrap_or(0))
    }

    /// 启动时调用：补齐缺失的官方预设供应商（Claude / Codex / Gemini）。
    ///
    /// 使用 settings flag `official_providers_seeded` 保证每个数据库只执行一次：
    /// - 全新用户：seed 三条官方预设
    /// - 老用户升级：同样会触发一次（flag 不存在），追加到末尾，不影响已有排序
    /// - 用户删除 seed 后：不再重建（flag 已为 true），尊重用户意图
    ///
    /// 与 `Database::save_provider` 的 UPSERT 语义配合，即使被意外重复调用
    /// 也不会覆盖用户当前激活的供应商（is_current 字段会被保留）。
    pub fn init_default_official_providers(&self) -> Result<usize, AppError> {
        use crate::database::dao::providers_seed::OFFICIAL_SEEDS;

        if self
            .get_bool_flag("official_providers_seeded")
            .unwrap_or(false)
        {
            return Ok(0);
        }

        let mut inserted = 0_usize;
        let now_ms = chrono::Utc::now().timestamp_millis();

        for seed in OFFICIAL_SEEDS {
            let app_type_str = seed.app_type.as_str();

            // 若该 id 已存在（极端情况：用户曾手动用过同 id），跳过
            if self.get_provider_by_id(seed.id, app_type_str)?.is_some() {
                continue;
            }

            let next_sort_index = self.next_sort_index_for_app(app_type_str)?;

            let settings_config: serde_json::Value =
                serde_json::from_str(seed.settings_config_json).map_err(|e| {
                    AppError::Database(format!("Seed JSON parse failed for {}: {e}", seed.id))
                })?;

            let mut provider = Provider::with_id(
                seed.id.to_string(),
                seed.name.to_string(),
                settings_config,
                Some(seed.website_url.to_string()),
            );
            provider.category = Some("official".to_string());
            provider.icon = Some(seed.icon.to_string());
            provider.icon_color = Some(seed.icon_color.to_string());
            provider.sort_index = Some(next_sort_index);
            provider.created_at = Some(now_ms);

            self.save_provider(app_type_str, &provider)?;
            inserted += 1;
            log::info!(
                "✓ Seeded official provider: {} ({})",
                seed.name,
                app_type_str
            );
        }

        // 即使 inserted=0（例如用户手动创建过同 id）也设置 flag 防止反复检查
        self.set_setting("official_providers_seeded", "true")?;

        Ok(inserted)
    }

    /// 按 id 兜底插入单条 official seed（仅当目标表中该 id 不存在时插入）。
    ///
    /// 与 `init_default_official_providers` 不同：
    /// - 不触碰 `official_providers_seeded` 全局 flag，是 on-demand 修复
    /// - 只处理一条 seed，由调用方决定 id + app_type
    /// - 已存在则尊重用户自定义，不覆盖
    ///
    /// 返回 Ok(true) 表示插入了新行，Ok(false) 表示已存在被跳过。
    pub fn ensure_official_seed_by_id(
        &self,
        seed_id: &str,
        app_type: crate::app_config::AppType,
    ) -> Result<bool, AppError> {
        use crate::database::dao::providers_seed::OFFICIAL_SEEDS;

        let seed = OFFICIAL_SEEDS
            .iter()
            .find(|s| s.id == seed_id && s.app_type == app_type)
            .ok_or_else(|| {
                AppError::Database(format!(
                    "unknown official seed: id={seed_id}, app_type={}",
                    app_type.as_str()
                ))
            })?;

        let app_type_str = seed.app_type.as_str();

        if self.get_provider_by_id(seed_id, app_type_str)?.is_some() {
            return Ok(false);
        }

        let settings_config: serde_json::Value = serde_json::from_str(seed.settings_config_json)
            .map_err(|e| {
                AppError::Database(format!("Seed JSON parse failed for {}: {e}", seed.id))
            })?;

        let next_sort_index = self.next_sort_index_for_app(app_type_str)?;
        let now_ms = chrono::Utc::now().timestamp_millis();

        let mut provider = Provider::with_id(
            seed.id.to_string(),
            seed.name.to_string(),
            settings_config,
            Some(seed.website_url.to_string()),
        );
        provider.category = Some("official".to_string());
        provider.icon = Some(seed.icon.to_string());
        provider.icon_color = Some(seed.icon_color.to_string());
        provider.sort_index = Some(next_sort_index);
        provider.created_at = Some(now_ms);

        self.save_provider(app_type_str, &provider)?;

        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_compatibility::{
        ProbeReadiness, ProbeTargetKey, ProtocolCompatibilityProbeResult,
        ProtocolCompatibilityRecord, TransportKind,
    };
    use crate::provider::{CodexTrafficPolicy, UniversalProvider};
    use serde_json::json;

    #[test]
    fn current_provider_revision_receipt_covers_selection_only_writes() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &provider("first", "first"))
            .expect("save first provider");
        db.save_provider("codex", &provider("second", "second"))
            .expect("save second provider");
        db.set_current_provider("codex", "first")
            .expect("select first provider");
        let prepared = db.provider_revision().expect("read prepared revision");

        let receipt = db
            .set_current_provider_with_revision("codex", "second", Some(prepared))
            .expect("select second provider");

        assert_eq!(
            receipt,
            CurrentProviderSelection::Committed(Some(
                db.provider_revision().expect("read receipt")
            ))
        );
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current provider")
                .as_deref(),
            Some("second")
        );
    }

    #[test]
    fn provider_list_keeps_traffic_policy_and_sibling_meta_for_integral_float() {
        let db = Database::memory().expect("create in-memory database");
        let mut sublyx = provider("sublyx", "active");
        sublyx.meta = Some(ProviderMeta {
            pricing_model_source: Some("response".to_string()),
            codex_traffic_policy: Some(CodexTrafficPolicy {
                admission_enabled: Some(true),
                max_in_flight: Some(2),
                ..CodexTrafficPolicy::default()
            }),
            ..ProviderMeta::default()
        });
        db.save_provider("codex", &sublyx)
            .expect("save Sublyx provider");

        db.conn
            .lock()
            .expect("lock database")
            .execute(
                "UPDATE providers SET meta = ?1 WHERE id = ?2 AND app_type = ?3",
                params![
                    r#"{"pricingModelSource":"response","codexTrafficPolicy":{"admissionEnabled":true,"maxInFlight":2.0}}"#,
                    "sublyx",
                    "codex"
                ],
            )
            .expect("store the previously failing JSON number form");

        let mut providers = db.get_all_providers("codex").expect("list providers");
        let loaded = providers.shift_remove("sublyx").expect("load Sublyx");
        let resolved = crate::proxy::codex_traffic_policy::resolve_codex_traffic_policy(&loaded);
        assert!(resolved.admission_enabled);
        assert_eq!(resolved.max_in_flight, 2);
        let meta = loaded.meta.expect("provider metadata must be preserved");
        assert_eq!(meta.pricing_model_source.as_deref(), Some("response"));
        let policy = meta
            .codex_traffic_policy
            .expect("Codex traffic policy must be preserved");
        assert_eq!(policy.admission_enabled, Some(true));
        assert_eq!(policy.max_in_flight, Some(2));
    }

    #[test]
    fn current_provider_revision_receipt_rejects_stale_preparation() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &provider("first", "first"))
            .expect("save first provider");
        db.save_provider("codex", &provider("second", "second"))
            .expect("save second provider");
        db.set_current_provider("codex", "first")
            .expect("select first provider");
        let prepared = db.provider_revision().expect("read prepared revision");
        db.update_provider_settings_config("codex", "second", &json!({"state": "changed"}))
            .expect("change provider after preparation");

        let receipt = db
            .set_current_provider_with_revision("codex", "second", Some(prepared))
            .expect("stale preparation should be reported");

        assert_eq!(receipt, CurrentProviderSelection::Stale);
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current provider")
                .as_deref(),
            Some("first")
        );
    }

    #[test]
    fn current_provider_selection_commits_without_receipt_when_trigger_changes_inputs() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &provider("first", "first"))
            .expect("save first provider");
        db.save_provider("codex", &provider("second", "second"))
            .expect("save second provider");
        db.set_current_provider("codex", "first")
            .expect("select first provider");
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER change_provider_during_selection
                 AFTER UPDATE OF is_current ON providers
                 WHEN NEW.id = 'second' AND NEW.is_current = 1
                 BEGIN
                   UPDATE providers SET name = 'changed' WHERE id = 'first';
                 END;",
            )
            .expect("install trigger for an extra provider write");
        let prepared = db.provider_revision().expect("read prepared revision");

        let outcome = db
            .set_current_provider_with_revision("codex", "second", Some(prepared))
            .expect("select second provider");

        assert_eq!(outcome, CurrentProviderSelection::Committed(None));
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current provider")
                .as_deref(),
            Some("second")
        );
    }

    #[test]
    fn batch_provider_reads_use_the_shared_app_scoped_catalog_reader() {
        let db = Database::memory().unwrap();
        db.save_provider("codex", &provider("shared-id", "codex"))
            .unwrap();
        db.save_provider("claude", &provider("shared-id", "claude"))
            .unwrap();
        db.save_provider("claude", &provider("claude-only", "claude"))
            .unwrap();
        db.save_provider("codex", &provider("unrequested", "codex"))
            .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let legacy_settings = json!({
                "state": "codex",
                "modelCatalog": {"models": []},
                "model_catalog": {"models": [{"model": "retired-model"}]}
            });
            conn.execute(
                "UPDATE providers SET settings_config = ?1 WHERE id = 'shared-id' AND app_type = 'codex'",
                [legacy_settings.to_string()],
            )
            .unwrap();
        }

        let batch = db
            .get_providers_by_id("codex", ["shared-id", "claude-only", "missing"])
            .unwrap();
        assert_eq!(batch.len(), 1);
        let expected = db
            .get_provider_by_id("shared-id", "codex")
            .unwrap()
            .unwrap();
        let settings = &batch["shared-id"].settings_config;
        assert_eq!(settings, &expected.settings_config);
        assert_eq!(
            settings,
            &json!({"state": "codex", "modelCatalog": {"models": []}})
        );
    }

    #[test]
    fn list_providers_reads_endpoints_in_one_app_scoped_query() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let db = Database::memory().expect("memory db");
        let mut later = provider("shared-id", "later");
        later.sort_index = Some(2);
        let mut first = provider("first", "first");
        first.sort_index = Some(1);
        db.save_provider("codex", &later).unwrap();
        db.save_provider("codex", &first).unwrap();
        db.save_provider("claude", &later).unwrap();

        let select_count = Arc::new(AtomicUsize::new(0));
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE providers SET meta = ?1 WHERE id = ?2 AND app_type = 'codex'",
                params![
                    json!({"custom_endpoints": {"https://stale.example": {
                        "url": "https://stale.example", "addedAt": 5
                    }}})
                    .to_string(),
                    first.id,
                ],
            )
            .unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            for (app_type, id, url, added_at) in [
                ("codex", "shared-id", "https://codex.example", None),
                ("codex", "shared-id", "https://duplicate.example", Some(1)),
                ("codex", "shared-id", "https://duplicate.example", Some(2)),
                ("claude", "shared-id", "https://claude.example", Some(3)),
            ] {
                conn.execute(
                    "INSERT INTO provider_endpoints (app_type, provider_id, url, added_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![app_type, id, url, added_at],
                )
                .unwrap();
            }
            // Historical orphan rows must not enter the snapshot or break other providers.
            conn.execute(
                "INSERT INTO provider_endpoints (app_type, provider_id, url, added_at)
                 VALUES ('codex', 'deleted', 'https://orphan.example', 'invalid')",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
            let select_count = Arc::clone(&select_count);
            conn.authorizer(Some(move |context: AuthContext<'_>| {
                if matches!(context.action, AuthAction::Select) {
                    select_count.fetch_add(1, Ordering::Relaxed);
                }
                Authorization::Allow
            }));
        }

        let providers = db.get_all_providers("codex").unwrap();
        assert_eq!(select_count.load(Ordering::Relaxed), 2);
        assert_eq!(
            providers.keys().map(String::as_str).collect::<Vec<_>>(),
            ["first", "shared-id"]
        );
        assert!(providers["first"]
            .meta
            .as_ref()
            .unwrap()
            .custom_endpoints
            .is_empty());
        let endpoints = &providers["shared-id"]
            .meta
            .as_ref()
            .unwrap()
            .custom_endpoints;
        assert_eq!(endpoints.len(), 2);
        let codex_endpoint = &endpoints["https://codex.example"];
        assert_eq!(codex_endpoint.url, "https://codex.example");
        assert_eq!(codex_endpoint.added_at, 0);
        assert!(codex_endpoint.last_used.is_none());
        assert_eq!(endpoints["https://duplicate.example"].added_at, 2);
    }

    #[test]
    fn failover_reads_only_queued_provider_rows_in_queue_order() {
        let db = Database::memory().unwrap();
        for (id, created_at) in [("a", 2), ("b", 1), ("unqueued", 0)] {
            let mut row = provider(id, "codex");
            row.sort_index = Some(1);
            row.created_at = Some(created_at);
            db.save_provider("codex", &row).unwrap();
        }
        db.add_to_failover_queue("codex", "a").unwrap();
        db.add_to_failover_queue("codex", "b").unwrap();
        db.add_custom_endpoint("codex", "a", "https://queued.example")
            .unwrap();
        db.save_provider("claude", &provider("a", "claude"))
            .unwrap();
        db.add_to_failover_queue("claude", "a").unwrap();
        db.add_custom_endpoint("claude", "a", "https://claude.example")
            .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            // Reading the unqueued settings row or endpoint would fail decoding.
            conn.execute_batch(
                "UPDATE providers SET settings_config = X'00' WHERE id = 'unqueued';
                 INSERT INTO provider_endpoints (provider_id, app_type, url, added_at)
                 VALUES ('unqueued', 'codex', 'https://unqueued.example', 'invalid');",
            )
            .unwrap();
        }

        let queued = db.get_failover_providers("codex").unwrap();
        assert_eq!(
            queued.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(queued[0].settings_config, json!({"state": "codex"}));
        let endpoints = &queued[0].meta.as_ref().unwrap().custom_endpoints;
        assert_eq!(endpoints.len(), 1);
        assert!(endpoints.contains_key("https://queued.example"));
    }

    #[test]
    fn save_provider_strips_v2_route_inherited_fields_at_the_shared_transaction_boundary() {
        let db = crate::database::Database::memory().expect("memory db");
        let provider = crate::Provider::with_id(
            "router-poison".to_string(),
            "Poisoned router".to_string(),
            json!({
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "routes": [{
                        "id": "router-target",
                        "targetProviderId": "target-1",
                        "apiFormat": "openai_responses",
                        "matchPrefixes": ["deepseek"]
                    }]
                }
            }),
            None,
        );

        db.save_provider("codex", &provider)
            .expect("save router carrying inherited fields");
        let saved = db
            .get_provider_by_id("router-poison", "codex")
            .expect("read back router")
            .expect("router exists");
        let route = &saved.settings_config["codexRouting"]["routes"][0];
        assert!(route.get("apiFormat").is_none());
        assert_eq!(route["matchPrefixes"][0], "deepseek");
    }

    fn provider(id: &str, state: &str) -> Provider {
        Provider::with_id(
            id.to_string(),
            id.to_string(),
            json!({"state": state}),
            None,
        )
    }

    fn profile(
        provider_id: &str,
        model: &str,
        transport: TransportKind,
    ) -> ProtocolCompatibilityRecord {
        ProtocolCompatibilityRecord::new(
            ProbeTargetKey::new(
                provider_id,
                None::<String>,
                model,
                model,
                transport,
                "https://relay.example/v1/responses",
                "bearer",
            )
            .expect("target"),
            ProtocolCompatibilityProbeResult {
                selected_transport: Some(transport),
                readiness: ProbeReadiness::Verified,
                branches: Vec::new(),
            },
            100,
            200,
        )
    }

    fn upsert(provider: Provider) -> ProviderSetDatabaseMutation {
        ProviderSetDatabaseMutation {
            app_type: "codex".to_string(),
            provider_id: provider.id.clone(),
            provider: Some(provider),
        }
    }

    fn delete(provider_id: &str) -> ProviderSetDatabaseMutation {
        ProviderSetDatabaseMutation {
            app_type: "codex".to_string(),
            provider_id: provider_id.to_string(),
            provider: None,
        }
    }

    fn database_transaction(
        mutations: Vec<ProviderSetDatabaseMutation>,
    ) -> ProviderSetDatabaseTransaction {
        ProviderSetDatabaseTransaction {
            mutations,
            profile_owner_ids: HashSet::new(),
            records: Vec::new(),
            observations: Vec::new(),
            replace_profile_provider_ids: HashSet::new(),
            setting_keys_to_delete: Vec::new(),
            universal_provider: None,
            current_provider_after: None,
            official_seed_current_after: None,
        }
    }

    #[test]
    fn failover_provider_deletion_checks_the_final_queue() -> Result<(), AppError> {
        let db = Database::memory()?;
        db.save_provider("codex", &provider("a", "original"))?;
        db.save_provider("codex", &provider("b", "original"))?;
        db.add_to_failover_queue("codex", "a")?;
        db.set_proxy_takeover_enabled("codex", true)?;
        assert!(db.set_auto_failover_enabled("codex", true)?);

        assert!(matches!(
            db.delete_provider("codex", "a"),
            Err(AppError::Localized {
                key: "failover.last_provider",
                ..
            })
        ));
        assert!(db.is_in_failover_queue("codex", "a")?);
        let batch = database_transaction(vec![delete("b"), delete("a")]);
        assert!(matches!(
            db.apply_provider_set_database_transaction(batch),
            Err(AppError::Localized {
                key: "failover.last_provider",
                ..
            })
        ));
        assert!(db.provider_exists("b", "codex")?);
        assert!(db.is_in_failover_queue("codex", "a")?);

        let mut replacement = provider("c", "new");
        replacement.in_failover_queue = true;
        let batch = database_transaction(vec![delete("a"), upsert(replacement)]);
        db.apply_provider_set_database_transaction(batch)?;
        assert!(!db.provider_exists("a", "codex")?);
        assert!(db.is_in_failover_queue("codex", "c")?);
        Ok(())
    }

    #[test]
    fn provider_set_does_not_overwrite_a_concurrent_dependency_edit() {
        let db = Database::memory().unwrap();
        db.save_provider("codex", &provider("source", "original"))
            .unwrap();
        db.save_provider("codex", &provider("router", "original"))
            .unwrap();
        let snapshot = db.read_codex_provider_set_snapshot().unwrap();
        db.update_provider_settings_config("codex", "router", &json!({"state": "other edit"}))
            .unwrap();

        let error = db
            .apply_provider_set_database_transaction_with_snapshot(
                database_transaction(vec![
                    upsert(provider("source", "planned")),
                    upsert(provider("router", "planned")),
                ]),
                None,
                Some(&snapshot),
            )
            .expect_err("the provider set must be planned against the current router");

        assert!(error
            .to_string()
            .contains("codex_provider_set_dependency_changed"));
        assert_eq!(
            db.get_provider_by_id("source", "codex")
                .unwrap()
                .unwrap()
                .settings_config["state"],
            "original"
        );
        assert_eq!(
            db.get_provider_by_id("router", "codex")
                .unwrap()
                .unwrap()
                .settings_config,
            json!({"state": "other edit"})
        );
    }

    #[test]
    fn provider_set_commits_when_only_another_app_changed() {
        let db = Database::memory().unwrap();
        db.save_provider("codex", &provider("source", "original"))
            .unwrap();
        let snapshot = db.read_codex_provider_set_snapshot().unwrap();
        db.save_provider("claude", &provider("source", "claude provider"))
            .unwrap();

        db.apply_provider_set_database_transaction_with_snapshot(
            database_transaction(vec![upsert(provider("source", "planned"))]),
            None,
            Some(&snapshot),
        )
        .expect("another app's edits leave the Codex graph valid");

        assert_eq!(
            db.get_provider_by_id("source", "codex")
                .unwrap()
                .unwrap()
                .settings_config["state"],
            "planned"
        );
        assert_eq!(
            db.get_provider_by_id("source", "claude")
                .unwrap()
                .unwrap()
                .settings_config["state"],
            "claude provider"
        );
    }

    #[test]
    fn background_refresh_rejects_stale_provider_snapshot_without_committing_any_mutations() {
        let db = Database::memory().expect("memory db");
        let original = provider("source", "original");
        db.save_provider("codex", &original).expect("seed source");
        let expected = db.get_provider_by_id("source", "codex").unwrap().unwrap();
        let mut latest = expected.clone();
        latest.name = "User-edited provider".to_string();
        latest.settings_config = json!({
            "state": "user-edited",
            "modelCatalog": {"models": [{"model": "kept-model", "enabled": false}]},
            "futureSettings": {"keep": true}
        });
        db.save_provider("codex", &latest).expect("save newer edit");
        let candidate = provider("source", "stale-refresh");
        let transaction = database_transaction(vec![
            upsert(candidate),
            upsert(provider("unrelated-leaf", "must-not-commit")),
        ]);

        let error = db
            .apply_provider_set_database_transaction_if_unchanged(
                transaction,
                Some(("codex", &expected)),
            )
            .expect_err("stale background refresh must not overwrite a newer edit");

        assert_eq!(error.to_string(), "provider_update_conflict");
        let saved = db.get_provider_by_id("source", "codex").unwrap().unwrap();
        assert_eq!(saved.name, latest.name);
        assert_eq!(saved.settings_config, latest.settings_config);
        assert!(db
            .get_provider_by_id("unrelated-leaf", "codex")
            .unwrap()
            .is_none());
    }

    #[test]
    fn background_refresh_cannot_recreate_a_deleted_provider() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &provider("source", "original"))
            .unwrap();
        let expected = db.get_provider_by_id("source", "codex").unwrap().unwrap();
        db.delete_provider("codex", "source").unwrap();
        let error = db
            .apply_provider_set_database_transaction_if_unchanged(
                database_transaction(vec![upsert(provider("source", "stale-refresh"))]),
                Some(("codex", &expected)),
            )
            .expect_err("deleted provider must not be revived by stale background work");
        assert_eq!(error.to_string(), "provider_update_conflict");
        assert!(db.get_provider_by_id("source", "codex").unwrap().is_none());
    }

    #[test]
    fn background_refresh_accepts_the_current_canonical_provider_snapshot() {
        let db = Database::memory().expect("memory db");
        let mut original = provider("source", "original");
        original.settings_config = json!({"model_catalog": {"models": []}});
        db.save_provider("codex", &original).unwrap();
        let expected = db.get_all_providers("codex").unwrap()["source"].clone();
        assert!(expected.settings_config.get("modelCatalog").is_some());
        let candidate = provider("source", "fresh-refresh");
        db.apply_provider_set_database_transaction_if_unchanged(
            database_transaction(vec![upsert(candidate)]),
            Some(("codex", &expected)),
        )
        .expect("unchanged canonical snapshot may commit");
        assert_eq!(
            db.get_provider_by_id("source", "codex")
                .unwrap()
                .unwrap()
                .settings_config,
            json!({"state": "fresh-refresh"})
        );
    }

    #[test]
    fn provider_set_transaction_rolls_back_source_leaf_profile_universal_and_current_state() {
        let db = Database::memory().expect("memory database");
        db.save_provider("codex", &provider("relay", "before"))
            .expect("seed source");
        db.set_current_provider("codex", "relay")
            .expect("activate source");
        let mut universal = UniversalProvider::new(
            "universal".to_string(),
            "Universal before".to_string(),
            "custom".to_string(),
            "https://before.example/v1".to_string(),
            "before-key".to_string(),
        );
        db.save_universal_provider(&universal)
            .expect("seed Universal definition");

        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch(
                "CREATE TRIGGER fail_second_protocol_leaf
                 BEFORE INSERT ON providers
                 WHEN NEW.id = 'relay--ccsm-chat'
                 BEGIN
                   SELECT RAISE(ABORT, 'injected second leaf failure');
                 END;",
            )
            .expect("install failure trigger");
        }

        universal.name = "Universal after".to_string();
        let record = profile(
            "relay--ccsm-responses",
            "model-a",
            TransportKind::OpenAiResponses,
        );
        let mut transaction = database_transaction(vec![
            upsert(provider("relay", "after")),
            upsert(provider("relay--ccsm-responses", "after")),
            upsert(provider("relay--ccsm-chat", "after")),
        ]);
        transaction.profile_owner_ids = [
            "relay".to_string(),
            "relay--ccsm-responses".to_string(),
            "relay--ccsm-chat".to_string(),
        ]
        .into_iter()
        .collect();
        transaction.records = vec![record.clone()];
        let observation = profile("relay", "model-a", TransportKind::OpenAiChat);
        transaction.observations = vec![observation.clone()];
        transaction.universal_provider = Some(universal);
        transaction.current_provider_after = Some(("codex".to_string(), "relay".to_string()));

        let error = db
            .apply_provider_set_database_transaction(transaction)
            .expect_err("second leaf must abort transaction");
        assert!(error.to_string().contains("injected second leaf failure"));
        assert_eq!(
            db.get_provider_by_id("relay", "codex")
                .expect("read source")
                .expect("source remains")
                .settings_config["state"],
            "before"
        );
        assert!(db
            .get_provider_by_id("relay--ccsm-responses", "codex")
            .expect("read Responses leaf")
            .is_none());
        assert!(db
            .get_provider_by_id("relay--ccsm-chat", "codex")
            .expect("read Chat leaf")
            .is_none());
        assert!(db
            .get_protocol_compatibility_result(&record.target)
            .expect("read profile")
            .is_none());
        assert!(db
            .list_protocol_probe_observations("relay")
            .expect("read observations")
            .is_empty());
        assert_eq!(
            db.get_universal_provider("universal")
                .expect("read Universal")
                .expect("Universal remains")
                .name,
            "Universal before"
        );
        assert_eq!(
            db.get_current_provider("codex").expect("read current"),
            Some("relay".to_string())
        );
    }

    #[test]
    fn provider_set_transaction_commits_probe_observations_with_provider_and_profile() {
        let db = Database::memory().expect("memory database");
        let selected = profile("relay", "model-a", TransportKind::OpenAiResponses);
        let responses = profile("relay", "model-a", TransportKind::OpenAiResponses);
        let chat = profile("relay", "model-a", TransportKind::OpenAiChat);
        let mut transaction = database_transaction(vec![upsert(provider("relay", "ready"))]);
        transaction.profile_owner_ids = ["relay".to_string()].into_iter().collect();
        transaction.records = vec![selected.clone()];
        transaction.observations = vec![responses.clone(), chat.clone()];

        db.apply_provider_set_database_transaction(transaction)
            .expect("commit Provider Set bundle");

        assert!(db
            .get_provider_by_id("relay", "codex")
            .expect("read provider")
            .is_some());
        assert_eq!(
            db.get_protocol_compatibility_result(&selected.target)
                .expect("read selected profile"),
            Some(selected)
        );
        let observations = db
            .list_protocol_probe_observations("relay")
            .expect("read observations");
        assert_eq!(observations.len(), 2);
        assert!(observations.contains(&responses));
        assert!(observations.contains(&chat));
    }

    #[test]
    fn provider_set_transaction_replaces_profiles_and_moves_current_leaf_to_source() {
        let db = Database::memory().expect("memory database");
        db.save_provider("codex", &provider("relay", "facade"))
            .expect("seed source");
        db.save_provider("codex", &provider("relay--ccsm-responses", "old leaf"))
            .expect("seed Responses leaf");
        db.save_provider("codex", &provider("relay--ccsm-chat", "old leaf"))
            .expect("seed Chat leaf");
        db.set_current_provider("codex", "relay--ccsm-chat")
            .expect("activate old leaf");
        let old_source = profile("relay", "old-model", TransportKind::OpenAiResponses);
        let old_chat = profile("relay--ccsm-chat", "model-b", TransportKind::OpenAiChat);
        db.save_protocol_compatibility_result(&old_source)
            .expect("seed old source profile");
        db.save_protocol_compatibility_result(&old_chat)
            .expect("seed old leaf profile");
        let new_source = profile("relay", "model-a", TransportKind::OpenAiResponses);

        let mut transaction = database_transaction(vec![
            upsert(provider("relay", "single")),
            delete("relay--ccsm-responses"),
            delete("relay--ccsm-chat"),
        ]);
        transaction.profile_owner_ids = ["relay".to_string()].into_iter().collect();
        transaction.records = vec![new_source.clone()];
        transaction.replace_profile_provider_ids = ["relay".to_string()].into_iter().collect();
        transaction.current_provider_after = Some(("codex".to_string(), "relay".to_string()));
        db.apply_provider_set_database_transaction(transaction)
            .expect("fold split Provider Set");

        assert_eq!(
            db.get_current_provider("codex").expect("read current"),
            Some("relay".to_string())
        );
        assert!(db
            .get_provider_by_id("relay--ccsm-responses", "codex")
            .expect("read Responses leaf")
            .is_none());
        assert!(db
            .get_provider_by_id("relay--ccsm-chat", "codex")
            .expect("read Chat leaf")
            .is_none());
        assert!(db
            .get_protocol_compatibility_result(&old_source.target)
            .expect("read old source profile")
            .is_none());
        assert!(db
            .get_protocol_compatibility_result(&old_chat.target)
            .expect("read old leaf profile")
            .is_none());
        assert_eq!(
            db.get_protocol_compatibility_result(&new_source.target)
                .expect("read new source profile"),
            Some(new_source)
        );
    }

    /// 回归旧数据库中合法 JSON `null`、标量、数组或损坏文本，读取时不能把非对象配置暴露给前端。
    #[test]
    fn provider_settings_config_parser_only_returns_objects() {
        for raw_config in ["null", "[]", "\"legacy\"", "not-json"] {
            assert_eq!(
                parse_provider_settings_config_for_app("claude", raw_config),
                json!({}),
                "non-object config {raw_config:?} should normalize to an empty object"
            );
        }

        assert_eq!(
            parse_provider_settings_config_for_app(
                "claude",
                r#"{"env":{"ANTHROPIC_API_KEY":"sk-test"}}"#,
            ),
            json!({"env":{"ANTHROPIC_API_KEY":"sk-test"}})
        );
    }

    /// 验证列表读取、按 ID 读取和局部更新共享同一对象契约，避免首屏再次收到 `settingsConfig: null`。
    #[test]
    fn provider_dao_normalizes_non_object_settings_config_on_read_and_write() {
        let db = Database::memory().expect("create in-memory database");
        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config, meta, in_failover_queue)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "legacy-null-config",
                    "codex",
                    "Legacy null config",
                    "null",
                    "{}",
                    false
                ],
            )
            .expect("insert legacy provider");
        }

        let providers = db
            .get_all_providers("codex")
            .expect("list providers with legacy config");
        assert_eq!(
            providers
                .get("legacy-null-config")
                .expect("legacy provider should be listed")
                .settings_config,
            json!({})
        );

        let provider = db
            .get_provider_by_id("legacy-null-config", "codex")
            .expect("load provider by id")
            .expect("legacy provider should exist");
        assert_eq!(provider.settings_config, json!({}));

        db.update_provider_settings_config("codex", "legacy-null-config", &serde_json::Value::Null)
            .expect("normalize null config on update");
        let conn = db.conn.lock().expect("lock database");
        let stored_config: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = ?1 AND app_type = ?2",
                params!["legacy-null-config", "codex"],
                |row| row.get(0),
            )
            .expect("read normalized stored config");
        assert_eq!(stored_config, "{}");
    }

    #[test]
    fn codex_provider_dao_round_trips_canonical_api_metadata_across_save_list_and_updates() {
        let db = Database::memory().expect("create in-memory database");
        let catalog = json!({
            "models": [{
                "model": "public-model",
                "upstreamModel": "vendor/wire-model",
                "canonicalSlug": "vendor/canonical-model",
                "aliases": ["old-public-model"],
                "contextWindow": 262144,
                "inputModalities": ["text"],
                "supportsImage": false,
                "supportsParallelToolCalls": false,
                "protocolCapability": {
                    "schemaVersion": 1,
                    "source": "provider_api",
                    "baseUrl": "https://relay.example/v1",
                    "upstreamModel": "vendor/wire-model",
                    "supportedEndpoints": ["openai_chat", "openai_responses"],
                    "supportsTools": true,
                    "supportsStreaming": true
                },
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "medium", "high", "xhigh", "max", "ultra"],
                    "defaultEffort": "max",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "reasoning_object",
                        "parameter": "reasoning.effort",
                        "effortMap": {
                            "low": "low",
                            "medium": "medium",
                            "high": "high",
                            "xhigh": "xhigh",
                            "max": "max",
                            "ultra": "ultra"
                        }
                    },
                    "source": "provider",
                    "confidence": "authoritative"
                }
            }, {
                "model": "excluded-model",
                "enabled": false,
                "supportsImage": false,
                "protocolCapability": {
                    "schemaVersion": 1,
                    "source": "provider_api",
                    "baseUrl": "https://relay.example/v1",
                    "upstreamModel": "excluded-model",
                    "supportedEndpoints": [],
                    "supportsTools": false
                }
            }]
        });
        let provider = Provider::with_id(
            "metadata-provider".to_string(),
            "Metadata Provider".to_string(),
            json!({
                "baseUrl": "https://relay.example/v1",
                "modelCatalog": catalog.clone(),
                "model_catalog": {"models": [{"model": "stale-legacy-model"}]}
            }),
            None,
        );
        let assert_canonical_metadata = |saved: &Provider| {
            assert_eq!(
                crate::codex_multirouter::catalog::read_catalog(&saved.settings_config),
                Some(&catalog)
            );
            assert!(saved.settings_config.get("model_catalog").is_none());
            assert_eq!(
                crate::codex_multirouter::protocol_capability::provider_api_declared_transport(
                    saved,
                    "public-model",
                ),
                Some(TransportKind::OpenAiResponses)
            );
            assert_eq!(
                crate::codex_multirouter::protocol_capability::provider_api_declared_transport(
                    saved,
                    "excluded-model",
                ),
                None
            );
        };

        db.save_provider("codex", &provider)
            .expect("save canonical model metadata");
        let mut saved = db
            .get_provider_by_id(&provider.id, "codex")
            .expect("read saved provider")
            .expect("provider exists");
        assert_canonical_metadata(&saved);
        let listed = db.get_all_providers("codex").expect("list saved providers");
        assert_canonical_metadata(listed.get(&provider.id).expect("provider is listed"));

        saved.settings_config["unrelatedProviderField"] = json!({"preserve": true});
        db.update_provider_settings_config("codex", &provider.id, &saved.settings_config)
            .expect("update settings without changing catalog");
        let mut updated = db
            .get_provider_by_id(&provider.id, "codex")
            .expect("read updated provider")
            .expect("updated provider exists");
        assert_canonical_metadata(&updated);
        updated.name = "Renamed Metadata Provider".to_string();
        db.save_provider("codex", &updated)
            .expect("resave renamed provider");
        let listed = db
            .get_all_providers("codex")
            .expect("list updated providers");
        let updated = listed
            .get(&provider.id)
            .expect("updated provider is listed");
        assert_canonical_metadata(updated);
        assert_eq!(
            updated.settings_config["unrelatedProviderField"],
            json!({"preserve": true})
        );
    }

    #[test]
    fn codex_provider_dao_never_revives_legacy_inventory_over_a_valid_empty_catalog() {
        let db = Database::memory().expect("create in-memory database");
        let mut provider = Provider::with_id(
            "empty-catalog-provider".to_string(),
            "Empty Catalog Provider".to_string(),
            json!({
                "modelCatalog": {"models": []},
                "model_catalog": {"models": [{"model": "stale-legacy-model"}]}
            }),
            None,
        );

        db.save_provider("codex", &provider)
            .expect("save authoritative empty catalog");
        provider.settings_config["unrelatedProviderField"] = json!(false);
        db.update_provider_settings_config("codex", &provider.id, &provider.settings_config)
            .expect("update authoritative empty catalog with stale legacy input");
        let saved = db
            .get_provider_by_id(&provider.id, "codex")
            .expect("read empty catalog")
            .expect("provider exists");
        let listed = db.get_all_providers("codex").expect("list empty catalog");
        for saved in [
            &saved,
            listed.get(&provider.id).expect("provider is listed"),
        ] {
            assert_eq!(
                crate::codex_multirouter::catalog::catalog_models(&saved.settings_config),
                Some([].as_slice())
            );
            assert!(saved.settings_config.get("model_catalog").is_none());
            assert_eq!(
                saved.settings_config["unrelatedProviderField"],
                json!(false)
            );
        }

        let conn = db.conn.lock().expect("lock database");
        let stored: String = conn
            .query_row(
                "SELECT settings_config FROM providers WHERE id = ?1 AND app_type = ?2",
                params![provider.id, "codex"],
                |row| row.get(0),
            )
            .expect("read persisted empty catalog");
        let stored: serde_json::Value =
            serde_json::from_str(&stored).expect("stored JSON is valid");
        assert_eq!(stored["modelCatalog"], json!({"models": []}));
        assert!(stored.get("model_catalog").is_none());
    }

    #[test]
    fn codex_subagent_policy_atomic_update_observes_latest_router_and_provider_snapshot() {
        let db = Database::memory().unwrap();
        let source = Provider::with_id(
            "policy-source".into(),
            "Source".into(),
            json!({
                "modelCatalog": {"models": [{"model": "current-model"}]}
            }),
            None,
        );
        db.save_provider("codex", &source).unwrap();
        let mut router = Provider::with_id(
            "policy-router".into(),
            "Router".into(),
            json!({
                "codexRouting": {"schemaVersion": 2, "subagentVersion": "v2", "subagentV2": {"profiles": {"latest": true}}},
                "future": {"keep": true}
            }),
            None,
        );
        db.save_provider("codex", &router).unwrap();
        router.settings_config["codexRouting"]["subagentV2"]["profiles"]["concurrent"] =
            json!(true);
        db.save_provider("codex", &router).unwrap();
        let updated = db
            .update_codex_subagent_policy("policy-router", |latest, providers| {
                assert_eq!(latest.settings_config, router.settings_config);
                assert_eq!(
                    providers["policy-source"].settings_config,
                    source.settings_config
                );
                latest.settings_config["codexRouting"]["subagentVersion"] = json!("v1");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            updated["codexRouting"]["subagentV2"],
            router.settings_config["codexRouting"]["subagentV2"]
        );
        assert_eq!(updated["future"], router.settings_config["future"]);
        let before = db
            .get_provider_by_id("policy-router", "codex")
            .unwrap()
            .unwrap();
        let rejected = db.update_codex_subagent_policy("policy-router", |latest, _| {
            latest.settings_config["future"] = json!("must-roll-back");
            Err(AppError::InvalidInput("rejected policy".into()))
        });
        assert!(rejected.is_err());
        assert_eq!(
            db.get_provider_by_id("policy-router", "codex")
                .unwrap()
                .unwrap()
                .settings_config,
            before.settings_config
        );
    }

    /// Deterministic TOCTOU regression: the editor's stale snapshot is read first, then a
    /// catalog/alias refresh lands, and finally the focused V2 write must merge into that latest
    /// row instead of replacing it with the stale snapshot.
    #[test]
    fn codex_subagent_v2_atomic_update_preserves_interleaved_catalog_alias_refresh() {
        let db = Database::memory().expect("create in-memory database");
        let original = Provider::with_id(
            "router".to_string(),
            "Codex MultiRouter".to_string(),
            json!({
                "auth": { "apiKey": "credential-must-survive" },
                "modelCatalog": {
                    "models": [{ "model": "deepseek-v4-flash" }],
                    "aliases": { "flash": "deepseek-v4-flash" }
                },
                "codexRouting": {
                    "routes": [{ "id": "route-before-refresh" }],
                    "qwen": { "enabled": true },
                    "subagentVersion": "v2",
                    "subagentV2": {
                        "schemaVersion": 1,
                        "selectionPolicy": "balanced",
                        "profiles": {}
                    },
                    "futureRoutingField": { "preserve": true }
                },
                "futureProviderField": { "preserve": true }
            }),
            None,
        );
        db.save_provider("codex", &original).expect("seed provider");

        let stale_snapshot = db
            .get_provider_by_id("router", "codex")
            .expect("read stale editor snapshot")
            .expect("provider exists");

        let mut refreshed_settings = stale_snapshot.settings_config.clone();
        refreshed_settings["modelCatalog"]["aliases"]["flash"] = json!("deepseek-v4-flash-live");
        refreshed_settings["codexRouting"]["routes"] = json!([{ "id": "route-after-refresh" }]);
        refreshed_settings["codexRouting"]["catalogAliases"] =
            json!({ "flash": "deepseek-v4-flash-live" });
        db.update_provider_settings_config("codex", "router", &refreshed_settings)
            .expect("interleaved catalog/alias refresh");

        let edited_v2 = json!({
            "schemaVersion": 1,
            "selectionPolicy": "official_first",
            "profiles": {
                "deepseek-v4-flash": {
                    "model": "deepseek-v4-flash",
                    "enabled": true,
                    "questionnaire": {
                        "taskStrengths": ["repository_exploration"],
                        "optimization": "speed",
                        "writeScope": "read_only",
                        "preference": "eligible",
                        "reasoningEffort": "medium"
                    }
                }
            }
        });
        db.update_codex_subagent_v2("router", |_| Ok(edited_v2.clone()), |_| Ok(()))
            .expect("atomically merge V2 into latest provider row");

        let saved = db
            .get_provider_by_id("router", "codex")
            .expect("read merged provider")
            .expect("provider still exists");
        assert_eq!(
            saved.settings_config["codexRouting"]["subagentV2"],
            edited_v2
        );
        assert_eq!(
            saved.settings_config["modelCatalog"]["aliases"]["flash"],
            json!("deepseek-v4-flash-live")
        );
        assert_eq!(
            saved.settings_config["codexRouting"]["routes"],
            json!([{ "id": "route-after-refresh" }])
        );
        assert_eq!(
            saved.settings_config["codexRouting"]["catalogAliases"],
            json!({ "flash": "deepseek-v4-flash-live" })
        );
        assert_eq!(
            saved.settings_config["codexRouting"]["qwen"],
            json!({ "enabled": true })
        );
        assert_eq!(
            saved.settings_config["codexRouting"]["futureRoutingField"],
            json!({ "preserve": true })
        );
        assert_eq!(
            saved.settings_config["auth"]["apiKey"],
            json!("credential-must-survive")
        );
        assert_eq!(
            saved.settings_config["futureProviderField"],
            json!({ "preserve": true })
        );
    }
}

#[cfg(test)]
mod ensure_official_seed_tests {
    use crate::app_config::AppType;
    use crate::database::{
        Database, CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID, CODEX_OFFICIAL_PROVIDER_ID,
        GROKBUILD_OFFICIAL_PROVIDER_ID,
    };

    #[test]
    fn ensure_inserts_when_missing() {
        let db = Database::memory().expect("memory db");
        let inserted = db
            .ensure_official_seed_by_id(CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID, AppType::ClaudeDesktop)
            .expect("ensure ok");
        assert!(inserted, "should insert when missing");

        let provider = db
            .get_provider_by_id(
                CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
                AppType::ClaudeDesktop.as_str(),
            )
            .expect("query ok")
            .expect("provider exists after ensure");

        assert_eq!(provider.id, CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID);
        assert_eq!(provider.name, "Claude Desktop Official");
        assert_eq!(provider.category.as_deref(), Some("official"));
        assert_eq!(provider.icon.as_deref(), Some("anthropic"));
        assert_eq!(provider.icon_color.as_deref(), Some("#D4915D"));
    }

    #[test]
    fn ensure_skips_when_present_and_preserves_customization() {
        let db = Database::memory().expect("memory db");
        db.init_default_official_providers().expect("seed");

        let mut renamed = db
            .get_provider_by_id(
                CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
                AppType::ClaudeDesktop.as_str(),
            )
            .expect("query ok")
            .expect("seed present");
        renamed.name = "My Custom Backup".to_string();
        db.save_provider(AppType::ClaudeDesktop.as_str(), &renamed)
            .expect("save customization");

        let inserted = db
            .ensure_official_seed_by_id(CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID, AppType::ClaudeDesktop)
            .expect("ensure ok");
        assert!(!inserted, "should skip when present");

        let after = db
            .get_provider_by_id(
                CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
                AppType::ClaudeDesktop.as_str(),
            )
            .expect("query ok")
            .expect("still present");
        assert_eq!(
            after.name, "My Custom Backup",
            "customization must not be overwritten"
        );
    }

    #[test]
    fn ensure_recreates_codex_official_seed_after_deletion() {
        let db = Database::memory().expect("memory db");
        db.init_default_official_providers().expect("seed");
        db.delete_provider(AppType::Codex.as_str(), CODEX_OFFICIAL_PROVIDER_ID)
            .expect("delete Codex official");

        let inserted = db
            .ensure_official_seed_by_id(CODEX_OFFICIAL_PROVIDER_ID, AppType::Codex)
            .expect("ensure Codex official");
        assert!(inserted);
        let provider = db
            .get_provider_by_id(CODEX_OFFICIAL_PROVIDER_ID, AppType::Codex.as_str())
            .expect("query")
            .expect("Codex official restored");
        assert_eq!(provider.category.as_deref(), Some("official"));
        assert_eq!(provider.settings_config["auth"], serde_json::json!({}));
    }

    #[test]
    fn ensure_recreates_grokbuild_official_seed_after_deletion() {
        let db = Database::memory().expect("memory db");
        db.init_default_official_providers().expect("seed");
        db.delete_provider(AppType::GrokBuild.as_str(), GROKBUILD_OFFICIAL_PROVIDER_ID)
            .expect("delete Grok Build official");

        let inserted = db
            .ensure_official_seed_by_id(GROKBUILD_OFFICIAL_PROVIDER_ID, AppType::GrokBuild)
            .expect("ensure Grok Build official");
        assert!(inserted);
        let provider = db
            .get_provider_by_id(GROKBUILD_OFFICIAL_PROVIDER_ID, AppType::GrokBuild.as_str())
            .expect("query")
            .expect("Grok Build official restored");
        assert_eq!(provider.category.as_deref(), Some("official"));
        // 空 config：切换时不注入自定义模型表，Grok CLI 回落到自带 OAuth 登录
        assert_eq!(provider.settings_config["config"], serde_json::json!(""));
    }

    #[test]
    fn ensure_rejects_unknown_seed() {
        let db = Database::memory().expect("memory db");
        let result = db.ensure_official_seed_by_id("nonexistent-id", AppType::ClaudeDesktop);
        assert!(result.is_err(), "unknown seed id should be Err");
    }

    #[test]
    fn ensure_rejects_seed_app_type_mismatch() {
        let db = Database::memory().expect("memory db");
        let result =
            db.ensure_official_seed_by_id(CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID, AppType::Claude);
        assert!(result.is_err(), "(id, app_type) mismatch should be Err");
    }
}
