//! Transport-agnostic sync protocol layer.
//!
//! Shared by WebDAV, S3, and future transports. Artifact set: `db.sql` +
//! `skills.zip` + optional `preset-table.json`（模型能力预设表，本地存在才上传）。

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::process::Command;
use std::sync::OnceLock;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use crate::database::{CloudRevision, Database};
use crate::error::AppError;
use crate::services::provider::{block_on_tauri_runtime, ProviderService};
use crate::services::skill::{skill_state_read_guard, skill_state_write_guard};
use crate::services::{model_pricing, PromptService};
use crate::store::AppState;
use crate::{settings, AppType};

// Re-export archive functions for use by transport layers.
pub(crate) use super::webdav_sync::archive::{
    backup_current_skills, restore_skills_from_backup, restore_skills_zip, zip_skills_ssot,
};

// ─── Protocol constants ──────────────────────────────────────

/// Wire-format identifier stored in remote manifests.
/// Retains historic "webdav" naming for backward compatibility with existing remotes.
pub(crate) const PROTOCOL_FORMAT: &str = "cc-switch-webdav-sync";
pub(crate) const PROTOCOL_VERSION: u32 = 2;
pub(crate) const DB_COMPAT_VERSION: u32 = 6;
pub(crate) const LEGACY_DB_COMPAT_VERSION: u32 = 5;
pub(crate) const REMOTE_DB_SQL: &str = "db.sql";
pub(crate) const REMOTE_SKILLS_ZIP: &str = "skills.zip";
pub(crate) const REMOTE_PRESET_TABLE: &str = "preset-table.json";
pub(crate) const REMOTE_MANIFEST: &str = "manifest.json";
pub(crate) const MAX_DEVICE_NAME_LEN: usize = 64;
pub(crate) const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_SYNC_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

// ─── Sync operation lock ────────────────────────────────────

/// Serialize snapshot upload/download/restore across every transport.
pub(crate) fn sync_mutex() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub(crate) async fn run_with_sync_lock<T, E, Fut>(operation: Fut) -> Result<T, E>
where
    Fut: Future<Output = Result<T, E>>,
{
    let _guard = sync_mutex().lock().await;
    operation.await
}

/// Shared configuration tables whose mutations make a remote snapshot stale.
pub(crate) fn should_trigger_auto_sync_for_table(table: &str) -> bool {
    matches!(
        table,
        "providers"
            | "provider_endpoints"
            | "mcp_servers"
            | "prompts"
            | "skills"
            | "skill_repos"
            | "profiles"
            | "settings"
            | "proxy_config"
    )
}

// ─── Error helpers ───────────────────────────────────────────

pub(crate) fn localized(
    key: &'static str,
    zh: impl Into<String>,
    en: impl Into<String>,
) -> AppError {
    AppError::localized(key, zh, en)
}

pub(crate) fn io_context_localized(
    _key: &'static str,
    zh: impl Into<String>,
    en: impl Into<String>,
    source: std::io::Error,
) -> AppError {
    let zh_msg = zh.into();
    let en_msg = en.into();
    AppError::IoContext {
        context: format!("{zh_msg} ({en_msg})"),
        source,
    }
}

// ─── Types ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncManifest {
    pub format: String,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_compat_version: Option<u32>,
    pub device_name: String,
    pub created_at: String,
    pub artifacts: BTreeMap<String, ArtifactMeta>,
    pub snapshot_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ArtifactMeta {
    pub sha256: String,
    pub size: u64,
}

pub(crate) struct LocalSnapshot {
    pub db_sql: Vec<u8>,
    pub skills_zip: Vec<u8>,
    /// 本地预设表（`~/.cc-switch/preset-table.json`）；不存在时为 `None`，
    /// 上传时跳过该 artifact，manifest 中也不登记。
    pub preset_table: Option<Vec<u8>>,
    pub manifest_bytes: Vec<u8>,
    pub manifest_hash: String,
    revision: CloudRevision,
}

#[derive(Default)]
pub(crate) struct CloudPublication(Option<PublishedSnapshot>);

#[derive(PartialEq, Eq)]
struct PublishedSnapshot {
    destination: [u8; 32],
    database: CloudRevision,
    preset: Option<[u8; 32]>,
}

/// The connection identity excludes status, and credentials never enter the tracker.
pub(crate) fn upload_destination(include_keys: bool, parts: &[&str]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update([u8::from(include_keys)]);
    for part in parts {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    digest.finalize().into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteLayout {
    Current,
    Legacy,
}

impl RemoteLayout {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Legacy => "legacy",
        }
    }
}

pub(crate) fn manifest_revision(layout: RemoteLayout, manifest_hash: &str) -> String {
    format!("{}:{manifest_hash}", layout.as_str())
}

pub(crate) fn verify_manifest_revision(
    expected: &str,
    layout: RemoteLayout,
    manifest_hash: &str,
) -> Result<(), AppError> {
    if expected == manifest_revision(layout, manifest_hash) {
        return Ok(());
    }
    Err(localized(
        "sync.manifest.changed",
        "远端快照已更改，请重新打开下载确认窗口查看。",
        "The remote snapshot changed. Open Download again to review the current snapshot.",
    ))
}

// ─── Snapshot building ───────────────────────────────────────

/// Run under the shared sync lock. Only the revision included in a completed
/// publication can cover a queued automatic request.
pub(crate) async fn publish_local_snapshot<F, Fut>(
    db: &Database,
    destination: [u8; 32],
    include_keys: bool,
    automatic: bool,
    upload: F,
) -> Result<bool, AppError>
where
    F: FnOnce(LocalSnapshot) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    let preset_table = fs::read(crate::config::get_app_config_dir().join(REMOTE_PRESET_TABLE))
        .ok()
        .filter(|bytes| !bytes.is_empty());
    let preset = preset_table
        .as_deref()
        .map(|bytes| Sha256::digest(bytes).into());
    let mut coverage = PublishedSnapshot {
        destination,
        database: db.cloud_revision()?,
        preset,
    };
    if automatic && cloud_publication(db)?.0.as_ref() == Some(&coverage) {
        return Ok(false);
    }

    let snapshot = build_local_snapshot(db, include_keys, preset_table, preset.as_ref())?;
    coverage.database = snapshot.revision;
    // A partially written upload can invalidate even a previous successful copy.
    cloud_publication(db)?.0 = None;
    upload(snapshot).await?;
    cloud_publication(db)?.0 = Some(coverage);
    Ok(true)
}

fn cloud_publication(
    db: &Database,
) -> Result<std::sync::MutexGuard<'_, CloudPublication>, AppError> {
    db.cloud_publication
        .lock()
        .map_err(|error| AppError::Database(format!("Cloud publication lock failed: {error}")))
}

fn build_local_snapshot(
    db: &Database,
    include_keys: bool,
    preset_table: Option<Vec<u8>>,
    preset_hash: Option<&[u8; 32]>,
) -> Result<LocalSnapshot, AppError> {
    #[cfg(test)]
    SNAPSHOT_BUILDS.with(|builds| builds.set(builds.get() + 1));
    let _skill_state_guard = skill_state_read_guard();

    // Export database to SQL string
    let (sql_string, revision) = db.export_cloud_snapshot(include_keys)?;
    let db_sql = sql_string.into_bytes();

    // Pack skills into deterministic ZIP
    let tmp = tempdir().map_err(|e| {
        io_context_localized(
            "sync.snapshot_tmpdir_failed",
            "创建快照临时目录失败",
            "Failed to create temporary directory for snapshot",
            e,
        )
    })?;
    let skills_zip_path = tmp.path().join(REMOTE_SKILLS_ZIP);
    zip_skills_ssot(&skills_zip_path)?;
    let skills_zip = fs::read(&skills_zip_path).map_err(|e| AppError::io(&skills_zip_path, e))?;

    // Build artifact map and compute hashes
    let mut artifacts = BTreeMap::new();
    artifacts.insert(
        REMOTE_DB_SQL.to_string(),
        ArtifactMeta {
            sha256: sha256_hex(&db_sql),
            size: db_sql.len() as u64,
        },
    );
    artifacts.insert(
        REMOTE_SKILLS_ZIP.to_string(),
        ArtifactMeta {
            sha256: sha256_hex(&skills_zip),
            size: skills_zip.len() as u64,
        },
    );
    if let Some((preset_bytes, hash)) = preset_table.as_ref().zip(preset_hash) {
        artifacts.insert(
            REMOTE_PRESET_TABLE.to_string(),
            ArtifactMeta {
                sha256: hex::encode(hash),
                size: preset_bytes.len() as u64,
            },
        );
    }

    let snapshot_id = compute_snapshot_id(&artifacts);
    let manifest = SyncManifest {
        format: PROTOCOL_FORMAT.to_string(),
        version: PROTOCOL_VERSION,
        db_compat_version: Some(DB_COMPAT_VERSION),
        device_name: detect_system_device_name().unwrap_or_else(|| "Unknown Device".to_string()),
        created_at: Utc::now().to_rfc3339(),
        artifacts,
        snapshot_id,
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| AppError::JsonSerialize { source: e })?;
    let manifest_hash = sha256_hex(&manifest_bytes);

    Ok(LocalSnapshot {
        db_sql,
        skills_zip,
        preset_table,
        manifest_bytes,
        manifest_hash,
        revision,
    })
}

#[cfg(test)]
thread_local! {
    static SNAPSHOT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ─── Manifest handling ───────────────────────────────────────

/// Compute a deterministic snapshot identity from artifact hashes.
///
/// BTreeMap iteration order is sorted by key, ensuring stability.
pub(crate) fn compute_snapshot_id(artifacts: &BTreeMap<String, ArtifactMeta>) -> String {
    let parts: Vec<String> = artifacts
        .iter()
        .map(|(name, meta)| format!("{}:{}", name, meta.sha256))
        .collect();
    sha256_hex(parts.join("|").as_bytes())
}

pub(crate) fn effective_db_compat_version(
    manifest: &SyncManifest,
    layout: RemoteLayout,
) -> Option<u32> {
    manifest
        .db_compat_version
        .or_else(|| (layout == RemoteLayout::Legacy).then_some(LEGACY_DB_COMPAT_VERSION))
}

pub(crate) fn validate_manifest_compat(
    manifest: &SyncManifest,
    layout: RemoteLayout,
) -> Result<(), AppError> {
    if manifest.format != PROTOCOL_FORMAT {
        return Err(localized(
            "sync.manifest_format_incompatible",
            format!("远端 manifest 格式不兼容: {}", manifest.format),
            format!(
                "Remote manifest format is incompatible: {}",
                manifest.format
            ),
        ));
    }
    if manifest.version != PROTOCOL_VERSION {
        return Err(localized(
            "sync.manifest_version_incompatible",
            format!(
                "远端 manifest 协议版本不兼容: v{} (本地 v{PROTOCOL_VERSION})",
                manifest.version
            ),
            format!(
                "Remote manifest protocol version is incompatible: v{} (local v{PROTOCOL_VERSION})",
                manifest.version
            ),
        ));
    }
    let Some(db_compat_version) = effective_db_compat_version(manifest, layout) else {
        return Err(localized(
            "sync.manifest_db_version_missing",
            "远端 manifest 缺少数据库兼容版本",
            "Remote manifest is missing the database compatibility version.",
        ));
    };
    match layout {
        RemoteLayout::Current if db_compat_version != DB_COMPAT_VERSION => {
            return Err(localized(
                "sync.manifest_db_version_incompatible",
                format!(
                    "远端数据库快照版本不兼容: db-v{db_compat_version} (本地 db-v{DB_COMPAT_VERSION})"
                ),
                format!(
                    "Remote database snapshot version is incompatible: db-v{db_compat_version} (local db-v{DB_COMPAT_VERSION})"
                ),
            ));
        }
        RemoteLayout::Legacy if db_compat_version > DB_COMPAT_VERSION => {
            return Err(localized(
                "sync.manifest_db_version_incompatible",
                format!(
                    "远端数据库快照版本不兼容: db-v{db_compat_version} (本地最高支持 db-v{DB_COMPAT_VERSION})"
                ),
                format!(
                    "Remote database snapshot version is incompatible: db-v{db_compat_version} (local supports up to db-v{DB_COMPAT_VERSION})"
                ),
            ));
        }
        _ => {}
    }
    Ok(())
}

// ─── Artifact verification ───────────────────────────────────

pub(crate) fn validate_artifact_size_limit(artifact_name: &str, size: u64) -> Result<(), AppError> {
    if size > MAX_SYNC_ARTIFACT_BYTES {
        let max_mb = MAX_SYNC_ARTIFACT_BYTES / 1024 / 1024;
        return Err(localized(
            "sync.artifact_too_large",
            format!("artifact {artifact_name} 超过下载上限（{} MB）", max_mb),
            format!(
                "Artifact {artifact_name} exceeds download limit ({} MB)",
                max_mb
            ),
        ));
    }
    Ok(())
}

/// Verify that downloaded artifact bytes match the expected size and SHA-256 hash.
pub(crate) fn verify_artifact(
    bytes: &[u8],
    artifact_name: &str,
    meta: &ArtifactMeta,
) -> Result<(), AppError> {
    // Quick size check before expensive hash
    if bytes.len() as u64 != meta.size {
        return Err(localized(
            "sync.artifact_size_mismatch",
            format!(
                "artifact {artifact_name} 大小不匹配 (expected: {}, got: {})",
                meta.size,
                bytes.len(),
            ),
            format!(
                "Artifact {artifact_name} size mismatch (expected: {}, got: {})",
                meta.size,
                bytes.len(),
            ),
        ));
    }

    let actual_hash = sha256_hex(bytes);
    if actual_hash != meta.sha256 {
        return Err(localized(
            "sync.artifact_hash_mismatch",
            format!(
                "artifact {artifact_name} SHA256 校验失败 (expected: {}..., got: {}...)",
                meta.sha256.get(..8).unwrap_or(&meta.sha256),
                actual_hash.get(..8).unwrap_or(&actual_hash),
            ),
            format!(
                "Artifact {artifact_name} SHA256 verification failed (expected: {}..., got: {}...)",
                meta.sha256.get(..8).unwrap_or(&meta.sha256),
                actual_hash.get(..8).unwrap_or(&actual_hash),
            ),
        ));
    }
    Ok(())
}

// ─── Snapshot application ────────────────────────────────────

/// Use from a blocking worker after acquiring the sync operation lock.
pub(crate) fn replace_database_and_sync<T>(
    state: &AppState,
    replace: impl FnOnce() -> Result<T, AppError>,
) -> Result<(T, Result<(), AppError>), AppError> {
    block_on_tauri_runtime(crate::codex_config::prewarm_codex_projection_processes());
    let (value, codex_sync) = replace_database_and_publish_codex(state, replace, || {
        ProviderService::sync_current_codex_to_live_after_switch_lock(state)
    })?;
    Ok((value, finish_post_import_sync(state, codex_sync)))
}

fn replace_database_and_publish_codex<T>(
    state: &AppState,
    replace: impl FnOnce() -> Result<T, AppError>,
    publish: impl FnOnce() -> Result<(), AppError>,
) -> Result<(T, Result<(), AppError>), AppError> {
    let _commit = state.lock_codex_provider_set_commit();
    let _switch = block_on_tauri_runtime(
        state
            .proxy_service
            .lock_switch_for_app(AppType::Codex.as_str()),
    );
    let value = replace()?;
    Ok((value, publish()))
}

fn finish_post_import_sync(
    state: &AppState,
    codex_sync: Result<(), AppError>,
) -> Result<(), AppError> {
    let mut failures = Vec::new();

    if let Err(error) = codex_sync {
        failures.push(format!("Codex live configuration: {error}"));
    }
    if let Err(error) = ProviderService::sync_current_to_live_after_codex_projection(state) {
        failures.push(format!("live configuration: {error}"));
    }
    if let Err(error) = PromptService::sync_all_to_live(state) {
        failures.push(format!("prompts: {error}"));
    }
    if let Err(error) = model_pricing::sync_local_model_pricing(&state.db) {
        failures.push(format!("model pricing: {error}"));
    }
    if let Err(error) = settings::reload_settings() {
        failures.push(format!("settings cache: {error}"));
    }
    match state.db.get_log_config() {
        Ok(log_config) => log::set_max_level(log_config.to_level_filter()),
        Err(error) => {
            log::set_max_level(log::LevelFilter::Info);
            failures.push(format!("runtime log level: {error}"));
        }
    }
    state.usage_cache.invalidate_all();

    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::Message(format!(
            "部分导入后同步失败: {}",
            failures.join("; ")
        )))
    }
}

pub(crate) async fn apply_remote_snapshot(
    state: &AppState,
    db_sql: Vec<u8>,
    skills_zip: Vec<u8>,
    preset_table: Option<Vec<u8>>,
) -> Result<(bool, Result<(), AppError>), AppError> {
    let state = state.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (preset_result, sync_result) = replace_database_and_sync(&state, || {
            apply_snapshot(&state.db, &db_sql, &skills_zip)?;
            // A preset write failure must still refresh the replaced provider rows.
            Ok(preset_table
                .as_deref()
                .map(write_preset_table_atomic)
                .transpose())
        })?;
        Ok(finish_remote_snapshot(preset_result, sync_result))
    })
    .await
    .map_err(|error| AppError::Message(format!("Snapshot restore failed: {error}")))?
}

fn finish_remote_snapshot(
    preset_result: Result<Option<()>, AppError>,
    sync_result: Result<(), AppError>,
) -> (bool, Result<(), AppError>) {
    match preset_result {
        Ok(restored) => (restored.is_some(), sync_result),
        Err(error) => {
            let mut warning = format!("Preset table: {error}");
            if let Err(sync_error) = sync_result {
                warning.push_str(&format!("; {sync_error}"));
            }
            (false, Err(AppError::Message(warning)))
        }
    }
}

fn apply_snapshot(
    db: &crate::database::Database,
    db_sql: &[u8],
    skills_zip: &[u8],
) -> Result<(), AppError> {
    let sql_str = std::str::from_utf8(db_sql).map_err(|e| {
        localized(
            "sync.sql_not_utf8",
            format!("SQL 非 UTF-8: {e}"),
            format!("SQL is not valid UTF-8: {e}"),
        )
    })?;
    let _skill_state_guard = skill_state_write_guard();
    let skills_backup = backup_current_skills()?;

    // Replace skills first, then import database; roll back skills on DB failure.
    restore_skills_zip(skills_zip)?;

    if let Err(db_err) = db.import_sql_string_for_sync(sql_str) {
        if let Err(rollback_err) = restore_skills_from_backup(&skills_backup) {
            return Err(localized(
                "sync.db_import_and_rollback_failed",
                format!("导入数据库失败: {db_err}; 同时回滚 Skills 失败: {rollback_err}"),
                format!(
                    "Database import failed: {db_err}; skills rollback also failed: {rollback_err}"
                ),
            ));
        }
        return Err(db_err);
    }

    Ok(())
}

/// 原子写入预设表到应用配置目录。
fn write_preset_table_atomic(bytes: &[u8]) -> Result<(), AppError> {
    let dir = crate::config::get_app_config_dir();
    fs::create_dir_all(&dir).map_err(|e| AppError::io(&dir, e))?;
    let target = dir.join(REMOTE_PRESET_TABLE);
    let tmp = dir.join(format!(".{REMOTE_PRESET_TABLE}.tmp"));
    fs::write(&tmp, bytes).map_err(|e| AppError::io(&tmp, e))?;
    fs::rename(&tmp, &target).map_err(|e| AppError::io(&target, e))?;
    Ok(())
}

// ─── Utilities ───────────────────────────────────────────────

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub(crate) fn detect_system_device_name() -> Option<String> {
    let env_name = ["CC_SWITCH_DEVICE_NAME", "COMPUTERNAME", "HOSTNAME"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find_map(|value| normalize_device_name(&value));

    if env_name.is_some() {
        return env_name;
    }

    let output = Command::new("hostname").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let hostname = String::from_utf8(output.stdout).ok()?;
    normalize_device_name(&hostname)
}

pub(crate) fn normalize_device_name(raw: &str) -> Option<String> {
    let compact = raw
        .chars()
        .fold(String::with_capacity(raw.len()), |mut acc, ch| {
            if ch.is_whitespace() {
                acc.push(' ');
            } else if !ch.is_control() {
                acc.push(ch);
            }
            acc
        });
    let normalized = compact.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }

    let limited = trimmed
        .chars()
        .take(MAX_DEVICE_NAME_LEN)
        .collect::<String>();
    if limited.is_empty() {
        None
    } else {
        Some(limited)
    }
}

// ─── Sync status persistence ─────────────────────────────────

pub(crate) fn persist_sync_success_best_effort<S, F>(
    settings: &mut S,
    manifest_hash: String,
    etag: Option<String>,
    persist_fn: F,
) -> bool
where
    F: FnOnce(&mut S, String, Option<String>) -> Result<(), AppError>,
{
    match persist_fn(settings, manifest_hash, etag) {
        Ok(()) => true,
        Err(err) => {
            log::warn!("[Sync] Persist sync status failed, keep operation success: {err}");
            false
        }
    }
}

// ─── Tests ───────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn queued_auto_upload_reuses_manual_publication_and_keeps_later_edits() {
        let _home = crate::config::TestHomeGuard::new();
        let db = Database::memory().unwrap();
        let destination = upload_destination(true, &["fixture-transport", "fixture-target"]);
        let commit = |value: &str| {
            db.conn
                .lock()
                .unwrap()
                .execute("INSERT INTO settings (key, value) VALUES ('sync_fixture', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [value])
                .unwrap();
        };
        commit("first-fixture");
        let builds_before = SNAPSHOT_BUILDS.with(std::cell::Cell::get);

        assert!(
            publish_local_snapshot(&db, destination, true, false, |_| async { Ok(()) })
                .await
                .unwrap()
        );
        assert!(
            !publish_local_snapshot(&db, destination, true, true, |_| async {
                panic!("manual publication should cover the queued upload");
            })
            .await
            .unwrap()
        );
        assert_eq!(
            SNAPSHOT_BUILDS.with(std::cell::Cell::get),
            builds_before + 1
        );

        // Unchanged explicit uploads still run. This edit commits after its
        // snapshot is already prepared, while its manifest is in flight.
        assert!(
            publish_local_snapshot(&db, destination, true, false, |snapshot| async move {
                assert!(std::str::from_utf8(&snapshot.db_sql)
                    .unwrap()
                    .contains("first-fixture"));
                commit("second-fixture");
                Ok(())
            })
            .await
            .unwrap()
        );
        assert!(
            publish_local_snapshot(&db, destination, true, true, |snapshot| async move {
                assert!(std::str::from_utf8(&snapshot.db_sql)
                    .unwrap()
                    .contains("second-fixture"));
                Ok(())
            })
            .await
            .unwrap()
        );
        assert_eq!(
            SNAPSHOT_BUILDS.with(std::cell::Cell::get),
            builds_before + 3
        );
    }

    #[test]
    fn preset_write_failure_preserves_committed_download_with_warning() {
        let (preset_restored, warning) = finish_remote_snapshot(
            Err(AppError::Message("fixture preset error".to_string())),
            Err(AppError::Message("fixture projection error".to_string())),
        );

        assert!(!preset_restored);
        let warning = warning.unwrap_err().to_string();
        assert!(warning.contains("fixture preset error"));
        assert!(warning.contains("fixture projection error"));
    }

    #[tokio::test]
    async fn database_replacement_holds_the_codex_switch_lock_through_publication() {
        use std::cell::Cell;
        use std::sync::Arc;
        use std::time::Duration;

        let state = AppState::new(Arc::new(crate::database::Database::memory().unwrap()));
        let switch = state.proxy_service.lock_switch_for_app("codex").await;
        let (starting_tx, starting_rx) = tokio::sync::oneshot::channel();
        let (replacing_tx, mut replacing_rx) = tokio::sync::oneshot::channel();
        let (publishing_tx, publishing_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let worker = tokio::task::spawn_blocking(move || {
            starting_tx.send(()).unwrap();
            let replaced = Cell::new(false);
            replace_database_and_publish_codex(
                &worker_state,
                || {
                    replaced.set(true);
                    replacing_tx.send(()).unwrap();
                    Ok("imported")
                },
                || {
                    assert!(replaced.get(), "publish after replacement");
                    publishing_tx.send(()).unwrap();
                    finish_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                    Ok(())
                },
            )
        });
        starting_rx.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut replacing_rx)
                .await
                .is_err()
        );
        drop(switch);
        tokio::time::timeout(Duration::from_secs(3), publishing_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            state
                .proxy_service
                .is_switch_in_progress_for_app("codex")
                .await
        );
        finish_tx.send(()).unwrap();
        let (result, projection) = worker.await.unwrap().unwrap();
        assert_eq!(result, "imported");
        projection.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn upstream_sync_reliability_transports_share_one_global_lock() {
        let webdav_lock = crate::services::webdav_sync::sync_mutex();
        let s3_lock = crate::services::s3_sync::sync_mutex();
        assert!(
            std::ptr::eq(webdav_lock, s3_lock),
            "WebDAV and S3 must serialize through one transport-neutral lock"
        );
        let guard = webdav_lock.lock().await;
        assert!(s3_lock.try_lock().is_err());
        drop(guard);
        assert!(s3_lock.try_lock().is_ok());
    }

    #[test]
    fn upstream_sync_reliability_profiles_trigger_both_auto_sync_transports() {
        // Both transports consume the same database change signal.
        assert!(should_trigger_auto_sync_for_table("profiles"));
    }

    fn artifact(sha256: &str, size: u64) -> ArtifactMeta {
        ArtifactMeta {
            sha256: sha256.to_string(),
            size,
        }
    }

    #[test]
    fn snapshot_id_is_stable() {
        let mut artifacts = BTreeMap::new();
        artifacts.insert("db.sql".to_string(), artifact("abc123", 100));
        artifacts.insert("skills.zip".to_string(), artifact("def456", 200));

        let id1 = compute_snapshot_id(&artifacts);
        let id2 = compute_snapshot_id(&artifacts);
        assert_eq!(id1, id2);
    }

    #[test]
    fn snapshot_id_changes_with_artifacts() {
        let mut a1 = BTreeMap::new();
        a1.insert("db.sql".to_string(), artifact("hash-a", 1));

        let mut a2 = BTreeMap::new();
        a2.insert("db.sql".to_string(), artifact("hash-b", 1));

        assert_ne!(compute_snapshot_id(&a1), compute_snapshot_id(&a2));
    }

    #[test]
    fn sha256_hex_is_correct() {
        let hash = sha256_hex(b"hello");
        assert_eq!(
            hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn persist_best_effort_returns_true_on_success() {
        let mut dummy = ();
        let ok = persist_sync_success_best_effort(
            &mut dummy,
            "hash".to_string(),
            Some("etag".to_string()),
            |_settings, _hash, _etag| Ok(()),
        );
        assert!(ok);
    }

    #[test]
    fn persist_best_effort_returns_false_on_error() {
        let mut dummy = ();
        let ok = persist_sync_success_best_effort(
            &mut dummy,
            "hash".to_string(),
            None,
            |_settings, _hash, _etag| Err(AppError::Config("boom".to_string())),
        );
        assert!(!ok);
    }

    fn manifest_with(format: &str, version: u32, db_compat_version: Option<u32>) -> SyncManifest {
        let mut artifacts = BTreeMap::new();
        artifacts.insert("db.sql".to_string(), artifact("abc", 1));
        artifacts.insert("skills.zip".to_string(), artifact("def", 2));
        SyncManifest {
            format: format.to_string(),
            version,
            db_compat_version,
            device_name: "My MacBook".to_string(),
            created_at: "2026-02-12T00:00:00Z".to_string(),
            artifacts,
            snapshot_id: "snap-1".to_string(),
        }
    }

    #[test]
    fn manifest_revision_rejects_changed_bytes_with_the_same_snapshot_id() {
        let mut manifest =
            manifest_with(PROTOCOL_FORMAT, PROTOCOL_VERSION, Some(DB_COMPAT_VERSION));
        let original = serde_json::to_vec(&manifest).expect("serialize original manifest");
        let original_hash = sha256_hex(&original);
        let revision = manifest_revision(RemoteLayout::Current, &original_hash);

        assert!(verify_manifest_revision(&revision, RemoteLayout::Current, &original_hash).is_ok());

        // Snapshot identity comes from the artifacts and survives metadata edits.
        manifest.device_name = "Another device".to_string();
        let changed = serde_json::to_vec(&manifest).expect("serialize edited manifest");
        assert!(
            verify_manifest_revision(&revision, RemoteLayout::Current, &sha256_hex(&changed))
                .is_err()
        );
    }

    #[test]
    fn manifest_revision_rejects_identical_bytes_from_another_webdav_layout() {
        let manifest = manifest_with(PROTOCOL_FORMAT, PROTOCOL_VERSION, Some(DB_COMPAT_VERSION));
        let bytes = serde_json::to_vec(&manifest).expect("serialize manifest");
        let hash = sha256_hex(&bytes);
        let revision = manifest_revision(RemoteLayout::Legacy, &hash);

        assert!(verify_manifest_revision(&revision, RemoteLayout::Legacy, &hash).is_ok());
        assert!(verify_manifest_revision(&revision, RemoteLayout::Current, &hash).is_err());
    }

    #[test]
    fn validate_manifest_compat_accepts_supported_manifest() {
        let manifest = manifest_with(PROTOCOL_FORMAT, PROTOCOL_VERSION, Some(DB_COMPAT_VERSION));
        assert!(validate_manifest_compat(&manifest, RemoteLayout::Current).is_ok());
    }

    #[test]
    fn validate_manifest_compat_rejects_wrong_format() {
        let manifest = manifest_with("other-format", PROTOCOL_VERSION, Some(DB_COMPAT_VERSION));
        assert!(validate_manifest_compat(&manifest, RemoteLayout::Current).is_err());
    }

    #[test]
    fn validate_manifest_compat_rejects_wrong_version() {
        let manifest = manifest_with(
            PROTOCOL_FORMAT,
            PROTOCOL_VERSION + 1,
            Some(DB_COMPAT_VERSION),
        );
        assert!(validate_manifest_compat(&manifest, RemoteLayout::Current).is_err());
    }

    #[test]
    fn validate_manifest_compat_accepts_legacy_manifest_without_db_compat() {
        let manifest = manifest_with(PROTOCOL_FORMAT, PROTOCOL_VERSION, None);
        assert!(validate_manifest_compat(&manifest, RemoteLayout::Legacy).is_ok());
    }

    #[test]
    fn validate_manifest_compat_rejects_current_manifest_with_wrong_db_compat() {
        let manifest = manifest_with(
            PROTOCOL_FORMAT,
            PROTOCOL_VERSION,
            Some(LEGACY_DB_COMPAT_VERSION),
        );
        assert!(validate_manifest_compat(&manifest, RemoteLayout::Current).is_err());
    }

    #[test]
    fn validate_manifest_compat_rejects_legacy_manifest_from_newer_db_generation() {
        let manifest = manifest_with(
            PROTOCOL_FORMAT,
            PROTOCOL_VERSION,
            Some(DB_COMPAT_VERSION + 1),
        );
        assert!(validate_manifest_compat(&manifest, RemoteLayout::Legacy).is_err());
    }

    #[test]
    fn effective_db_compat_version_defaults_legacy_layout_to_v5() {
        let manifest = manifest_with(PROTOCOL_FORMAT, PROTOCOL_VERSION, None);
        assert_eq!(
            effective_db_compat_version(&manifest, RemoteLayout::Legacy),
            Some(LEGACY_DB_COMPAT_VERSION)
        );
        assert_eq!(
            effective_db_compat_version(&manifest, RemoteLayout::Current),
            None
        );
    }

    #[test]
    fn normalize_device_name_returns_none_for_blank_input() {
        assert_eq!(normalize_device_name("   \n\t  "), None);
    }

    #[test]
    fn normalize_device_name_collapses_whitespace_and_drops_control_chars() {
        assert_eq!(
            normalize_device_name("  Mac\tBook \n Pro\u{0007} "),
            Some("Mac Book Pro".to_string())
        );
    }

    #[test]
    fn normalize_device_name_truncates_to_max_len() {
        let long = "a".repeat(80);
        assert_eq!(normalize_device_name(&long).map(|s| s.len()), Some(64));
    }

    #[test]
    fn manifest_serialization_uses_device_name_only() {
        let manifest = manifest_with(PROTOCOL_FORMAT, PROTOCOL_VERSION, Some(DB_COMPAT_VERSION));
        let value = serde_json::to_value(&manifest).expect("serialize manifest");
        assert!(
            value.get("deviceName").is_some(),
            "manifest should contain deviceName"
        );
        assert_eq!(
            value.get("dbCompatVersion").and_then(|v| v.as_u64()),
            Some(DB_COMPAT_VERSION as u64)
        );
        assert!(
            value.get("deviceId").is_none(),
            "manifest should not contain deviceId"
        );
    }

    #[test]
    fn validate_artifact_size_limit_rejects_oversized_artifacts() {
        let err = validate_artifact_size_limit("skills.zip", MAX_SYNC_ARTIFACT_BYTES + 1)
            .expect_err("artifact larger than limit should be rejected");
        assert!(
            err.to_string().contains("too large") || err.to_string().contains("超过"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_artifact_size_limit_accepts_limit_boundary() {
        assert!(validate_artifact_size_limit("skills.zip", MAX_SYNC_ARTIFACT_BYTES).is_ok());
    }

    #[test]
    fn verify_artifact_rejects_size_mismatch() {
        let meta = artifact("abc123", 100);
        let bytes = vec![0u8; 50];
        let err = verify_artifact(&bytes, "test.bin", &meta)
            .expect_err("size mismatch should be rejected");
        assert!(
            err.to_string().contains("mismatch") || err.to_string().contains("不匹配"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn verify_artifact_rejects_hash_mismatch() {
        let meta = ArtifactMeta {
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            size: 5,
        };
        let bytes = b"hello";
        let err = verify_artifact(bytes, "test.bin", &meta)
            .expect_err("hash mismatch should be rejected");
        assert!(
            err.to_string().contains("verification failed") || err.to_string().contains("校验失败"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn verify_artifact_accepts_matching_data() {
        let data = b"hello";
        let meta = ArtifactMeta {
            sha256: sha256_hex(data),
            size: data.len() as u64,
        };
        assert!(verify_artifact(data, "test.bin", &meta).is_ok());
    }
}
