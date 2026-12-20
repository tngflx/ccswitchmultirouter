//! Locating Codex's per-thread state SQLite databases.
//!
//! Codex stores thread metadata in `state_5.sqlite`, normally inside the Codex
//! config dir (`CODEX_HOME` / `~/.codex`). The SQLite location can be moved with
//! the `sqlite_home` key in `config.toml` or the `CODEX_SQLITE_HOME` env var;
//! when set, a second DB lives there. Both history migration and the session
//! list's title lookup need the same resolution, so it lives here once.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;
use toml_edit::DocumentMut;

use crate::config::get_home_dir;
use crate::proxy::providers::codex_reasoning::CodexReasoningEffort;

/// Filename of Codex's per-thread state database. Codex bumps the version
/// number across releases; update this single source of truth when a new state
/// DB version ships.
pub(crate) const CODEX_STATE_DB_FILENAME: &str = "state_5.sqlite";
pub(crate) const CODEX_THREAD_HISTORY_DB_FILENAME: &str = "thread_history_1.sqlite";

/// Env var that overrides the Codex SQLite state directory.
const CODEX_SQLITE_HOME_ENV: &str = "CODEX_SQLITE_HOME";
const SESSION_META_HEAD_BYTES: u64 = 1024 * 1024;
const ROLLOUT_READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_TURN_CONTEXT_LINE_BYTES: usize = 1024 * 1024;
const SAVED_INTERRUPTION_SCAN_LIMIT: usize = 256;
const SAVED_INTERRUPTION_RESULT_LIMIT: usize = 64;
const SAVED_RECOVERY_PROBE_LIMIT: usize = 16;
const SAVED_SWEEP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedThreadHead {
    pub(crate) thread_id: uuid::Uuid,
    pub(crate) turn_id: uuid::Uuid,
}

pub(crate) struct SavedInterruptedScan {
    pub(crate) heads: Vec<SavedThreadHead>,
    pub(crate) unconfirmed_heads: Vec<SavedThreadHead>,
    pub(crate) in_progress: bool,
}

#[derive(Debug)]
enum SavedInterruptedPoint {
    NoInterruption,
    ErrorProbe(SavedThreadHead),
    Unconfirmed(SavedThreadHead, UnconfirmedReason),
    Confirmed(SavedThreadHead),
}

#[derive(Debug)]
enum UnconfirmedReason {
    MissingCursor,
    LaggingCursor,
    CursorPastEof,
    CursorInsideRecord,
    CursorReadFailed,
}

#[derive(Default, PartialEq, Eq)]
struct UnconfirmedCounts {
    missing_cursor: usize,
    lagging_cursor: usize,
    cursor_past_eof: usize,
    cursor_inside_record: usize,
    cursor_read_failed: usize,
}

// Only passive references survive between bounded pages. They cannot authorize
// a send, and opening one always repeats the exact point lookup.
#[derive(Default)]
struct SavedInterruptedSweep {
    before: Option<String>,
    points: BTreeMap<uuid::Uuid, SavedInterruptedPoint>,
    probe_before: uuid::Uuid,
    unconfirmed: UnconfirmedCounts,
}

struct SavedInventory {
    root: PathBuf,
    state_path: PathBuf,
    last_poll: std::time::Instant,
    sweep: SavedInterruptedSweep,
}

static SAVED_INVENTORY: std::sync::Mutex<Option<SavedInventory>> = std::sync::Mutex::new(None);

/// Resolve every candidate `state_5.sqlite` path: the config-dir DB plus, when
/// Codex is configured to keep its SQLite state elsewhere, that DB too.
///
/// `config_dir` is the Codex config dir (`~/.codex`); `config_text` is the raw
/// `config.toml` contents, used to detect a `sqlite_home` override.
pub(crate) fn codex_state_db_paths(config_dir: &Path, config_text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    push_unique_path(&mut paths, config_dir.join(CODEX_STATE_DB_FILENAME));
    // Codex lets SQLite state move away from CODEX_HOME; config takes precedence.
    if let Some(sqlite_home) = sqlite_home_from_codex_config(config_text) {
        push_unique_path(&mut paths, sqlite_home.join(CODEX_STATE_DB_FILENAME));
    } else if let Some(sqlite_home) = sqlite_home_from_env() {
        push_unique_path(&mut paths, sqlite_home.join(CODEX_STATE_DB_FILENAME));
    }
    paths
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

fn sqlite_home_from_codex_config(config_text: &str) -> Option<PathBuf> {
    let doc = config_text.parse::<DocumentMut>().ok()?;
    let raw = doc.get("sqlite_home")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(resolve_user_path(raw))
}

fn sqlite_home_from_env() -> Option<PathBuf> {
    let raw = std::env::var(CODEX_SQLITE_HOME_ENV).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    Some(resolve_user_path(raw))
}

fn resolve_user_path(raw: &str) -> PathBuf {
    if raw == "~" {
        return get_home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return get_home_dir().join(rest);
    }
    if let Some(rest) = raw.strip_prefix("~\\") {
        return get_home_dir().join(rest);
    }
    PathBuf::from(raw)
}

/// Resolve the state DB currently used by Codex.
///
/// Configured `sqlite_home` and `CODEX_SQLITE_HOME` take precedence, then the
/// normal Codex root DB, with the legacy `sqlite/state_5.sqlite` subdirectory as
/// the final compatibility fallback.
pub(crate) fn resolve_active_codex_state_db_path(
    config_dir: &Path,
    config_text: &str,
) -> Option<PathBuf> {
    if let Some(sqlite_home) = sqlite_home_from_codex_config(config_text) {
        let configured = sqlite_home.join(CODEX_STATE_DB_FILENAME);
        if configured.exists() {
            return Some(configured);
        }
    } else if let Some(sqlite_home) = sqlite_home_from_env() {
        let configured = sqlite_home.join(CODEX_STATE_DB_FILENAME);
        if configured.exists() {
            return Some(configured);
        }
    }

    let codex_root = config_dir.join(CODEX_STATE_DB_FILENAME);
    if codex_root.exists() {
        return Some(codex_root);
    }

    let sqlite_default = config_dir.join("sqlite").join(CODEX_STATE_DB_FILENAME);
    if sqlite_default.exists() {
        return Some(sqlite_default);
    }

    None
}

/// Read the current model for a Codex thread from its active state DB.
///
/// The proxy only consults this for compaction requests, where Codex may carry
/// the previous model in the request body even though the thread's current model
/// has already switched. Returning `None` keeps the existing body-based routing.
pub(crate) fn codex_thread_model(session_id: &str) -> Option<String> {
    let (_, db_path) = active_codex_state_db()?;
    codex_thread_model_from_db(session_id, &db_path)
}

fn codex_thread_model_from_db(session_id: &str, db_path: &Path) -> Option<String> {
    let conn = open_read_only(db_path)?;
    conn.query_row(
        "SELECT model FROM threads WHERE id = ?1",
        [session_id],
        |row| row.get(0),
    )
    .ok()
}

fn active_codex_state_db() -> Option<(PathBuf, PathBuf)> {
    let config_dir = crate::codex_config::get_codex_config_dir();
    let config_path = crate::codex_config::get_codex_config_path();
    let config_text = fs::read_to_string(config_path).unwrap_or_default();
    let db_path = resolve_active_codex_state_db_path(&config_dir, &config_text)?;
    Some((config_dir, db_path))
}

fn open_read_only(db_path: &Path) -> Option<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    Some(conn)
}

fn open_saved_thread_history_db(
    config_dir: &Path,
    state_db_path: &Path,
) -> Option<rusqlite::Connection> {
    let state_parent = state_db_path.parent().unwrap_or(config_dir);
    let history_path = state_parent.join(CODEX_THREAD_HISTORY_DB_FILENAME);
    open_read_only(&history_path)
}

fn canonical_uuid(value: &str) -> Option<uuid::Uuid> {
    let id = uuid::Uuid::parse_str(value).ok()?;
    (id.hyphenated().to_string() == value).then_some(id)
}

/// Read settled interrupted turns from Codex's local metadata projections.
///
/// The state DB supplies the bounded set of visible, main-thread candidates.
/// Each row is then checked by a point lookup in `thread_history_1.sqlite`.
/// A turn is returned only when it is the latest projected turn, has explicit
/// `interrupted` status without an error, has a persisted rollout end, and the
/// projection cursor has advanced past that end ordinal and reached at least
/// its byte boundary. EOF alone is deliberately insufficient.
pub(crate) fn read_saved_interrupted_threads() -> Result<SavedInterruptedScan, String> {
    let mut slot = SAVED_INVENTORY
        .lock()
        .map_err(|_| "saved scan lock unavailable")?;
    let Some((config_dir, state_db_path)) = active_codex_state_db() else {
        *slot = None;
        return Err("Codex state database unavailable".into());
    };
    if slot.as_ref().is_some_and(|old| {
        old.root != config_dir
            || old.state_path != state_db_path
            || old.last_poll.elapsed() > SAVED_SWEEP_MAX_AGE
    }) {
        *slot = None;
    }
    let inventory = slot.get_or_insert_with(|| SavedInventory {
        root: config_dir,
        state_path: state_db_path,
        last_poll: std::time::Instant::now(),
        sweep: SavedInterruptedSweep::default(),
    });
    let state_db =
        open_read_only(&inventory.state_path).ok_or("Codex state database unavailable")?;
    let history_db = open_saved_thread_history_db(&inventory.root, &inventory.state_path)
        .ok_or("Codex history database unavailable")?;
    let scan = inventory
        .sweep
        .read_page(&inventory.root, &state_db, &history_db)?;
    inventory.last_poll = std::time::Instant::now();
    Ok(scan)
}

/// Discovery only. A native scan must independently verify the current turn.
/// Never wait on a saved sweep or open the config, databases or rollouts here.
pub(crate) fn saved_recovery_probes() -> Vec<SavedThreadHead> {
    let Ok(mut slot) = SAVED_INVENTORY.try_lock() else {
        return Vec::new();
    };
    let Some(inventory) = slot.as_mut() else {
        return Vec::new();
    };
    inventory.probes(&crate::codex_config::get_codex_config_dir())
}

impl SavedInventory {
    fn probes(&mut self, root: &Path) -> Vec<SavedThreadHead> {
        if self.root != root || self.last_poll.elapsed() > SAVED_SWEEP_MAX_AGE {
            return Vec::new();
        }
        self.sweep.probes()
    }
}

/// Recheck one exact saved interruption without enumerating the state DB.
pub(crate) fn read_saved_interrupted_thread(
    thread_id: uuid::Uuid,
) -> Result<Option<SavedThreadHead>, String> {
    let Some((config_dir, state_db_path)) = active_codex_state_db() else {
        return Ok(None);
    };
    let Some(state_db) = open_read_only(&state_db_path) else {
        return Ok(None);
    };
    let Some(history_db) = open_saved_thread_history_db(&config_dir, &state_db_path) else {
        return Ok(None);
    };
    match read_saved_interrupted_point(&config_dir, &state_db, &history_db, thread_id)? {
        SavedInterruptedPoint::Confirmed(head) => Ok(Some(head)),
        _ => Ok(None),
    }
}

#[cfg(test)]
fn read_saved_interrupted_from_dbs(
    config_dir: &Path,
    state_db: &rusqlite::Connection,
    history_db: &rusqlite::Connection,
) -> Result<Vec<SavedThreadHead>, String> {
    Ok(SavedInterruptedSweep::default()
        .read_page(config_dir, state_db, history_db)?
        .heads)
}

impl SavedInterruptedSweep {
    #[cfg(test)]
    fn probe_ids(&mut self) -> Vec<String> {
        self.probes()
            .iter()
            .map(|head| head.thread_id.to_string())
            .collect()
    }

    fn probes(&mut self) -> Vec<SavedThreadHead> {
        // Seek below the last ID, wrapping at most once even if it was retired.
        let mut probes = Vec::new();
        for (&id, point) in self
            .points
            .range(..self.probe_before)
            .rev()
            .chain(self.points.iter().rev())
            .take(self.points.len().min(SAVED_RECOVERY_PROBE_LIMIT))
        {
            let head = match point {
                SavedInterruptedPoint::Confirmed(head)
                | SavedInterruptedPoint::Unconfirmed(head, _)
                | SavedInterruptedPoint::ErrorProbe(head) => head,
                SavedInterruptedPoint::NoInterruption => continue,
            };
            probes.push(*head);
            self.probe_before = id;
        }
        probes
    }

    fn read_page(
        &mut self,
        config_dir: &Path,
        state_db: &rusqlite::Connection,
        history_db: &rusqlite::Connection,
    ) -> Result<SavedInterruptedScan, String> {
        // Use the indexed immutable UUID, not recency (which changes during a
        // sweep). Page past both work limits, including large completed prefixes.
        let before = self.before.as_deref().unwrap_or("~");
        let mut statement = state_db
            .prepare("SELECT id FROM threads WHERE id < ?1 ORDER BY id DESC LIMIT ?2")
            .map_err(|error| format!("Could not read Codex thread metadata: {error}"))?;
        let ids: Vec<String> = statement
            .query_map(
                rusqlite::params![before, SAVED_INTERRUPTION_SCAN_LIMIT + 1],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| format!("Could not enumerate Codex thread metadata: {error}"))?
            .collect::<Result<_, _>>()
            .map_err(|error| format!("Could not read Codex thread metadata row: {error}"))?;
        drop(statement);
        let mut result = Vec::new();
        let mut confirmed = 0;
        let mut checked = 0;
        for id in ids.iter().take(SAVED_INTERRUPTION_SCAN_LIMIT) {
            checked += 1;
            let Some(thread_id) = canonical_uuid(id) else {
                continue;
            };
            let point = read_saved_interrupted_point(config_dir, state_db, history_db, thread_id)?;
            if matches!(point, SavedInterruptedPoint::NoInterruption) {
                continue;
            }
            if matches!(point, SavedInterruptedPoint::Confirmed(_)) {
                confirmed += 1;
            }
            result.push((thread_id, point));
            if confirmed == SAVED_INTERRUPTION_RESULT_LIMIT {
                break;
            }
        }
        // Replace only the visited range [next, before). This preserves earlier
        // pages and unvisited rows while retiring deleted or archived chats.
        let next = (checked < ids.len()).then(|| ids[checked - 1].clone());
        self.points.retain(|thread_id, _| {
            let mut buffer = uuid::Uuid::encode_buffer();
            let key: &str = thread_id.hyphenated().encode_lower(&mut buffer);
            key >= before || next.as_deref().is_some_and(|lower| key < lower)
        });
        self.points.extend(result);
        self.before = next;
        let mut heads = Vec::new();
        let mut unconfirmed_heads = Vec::new();
        let mut counts = UnconfirmedCounts::default();
        for point in self.points.values().rev() {
            match point {
                SavedInterruptedPoint::Confirmed(head) => heads.push(*head),
                SavedInterruptedPoint::Unconfirmed(head, reason) => {
                    unconfirmed_heads.push(*head);
                    match reason {
                        UnconfirmedReason::MissingCursor => counts.missing_cursor += 1,
                        UnconfirmedReason::LaggingCursor => counts.lagging_cursor += 1,
                        UnconfirmedReason::CursorPastEof => counts.cursor_past_eof += 1,
                        UnconfirmedReason::CursorInsideRecord => counts.cursor_inside_record += 1,
                        UnconfirmedReason::CursorReadFailed => counts.cursor_read_failed += 1,
                    }
                }
                SavedInterruptedPoint::ErrorProbe(_) | SavedInterruptedPoint::NoInterruption => {}
            }
        }
        if counts != self.unconfirmed {
            log::info!(
                "Codex saved interruptions missing_cursor={} lagging_cursor={} cursor_past_eof={} cursor_inside_record={} cursor_read_failed={}",
                counts.missing_cursor,
                counts.lagging_cursor,
                counts.cursor_past_eof,
                counts.cursor_inside_record,
                counts.cursor_read_failed,
            );
            self.unconfirmed = counts;
        }
        Ok(SavedInterruptedScan {
            heads,
            unconfirmed_heads,
            in_progress: self.before.is_some(),
        })
    }
}

fn read_saved_interrupted_point(
    config_dir: &Path,
    state_db: &rusqlite::Connection,
    history_db: &rusqlite::Connection,
    thread_id: uuid::Uuid,
) -> Result<SavedInterruptedPoint, String> {
    use SavedInterruptedPoint::{Confirmed, NoInterruption, Unconfirmed};

    let thread_key = thread_id.hyphenated().to_string();
    let rollout_path = state_db
        .query_row(
            "SELECT rollout_path FROM threads
             WHERE id = ?1 AND archived = 0
               AND attached_thread_parent_id IS NULL
               AND (agent_role IS NULL OR agent_role = '')
               AND (agent_nickname IS NULL OR agent_nickname = '')
               AND (thread_source IS NULL OR thread_source = '' OR thread_source = 'user')
               AND source IN ('cli', 'vscode', 'appServer', '{\"custom\":\"atlas\"}', '{\"custom\":\"chatgpt\"}')",
            [&thread_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("Could not verify Codex thread ownership: {error}"))?;
    let Some(rollout_path) = rollout_path else {
        return Ok(NoInterruption);
    };
    let latest = history_db
        .query_row(
            "SELECT t.turn_id, t.status,
                    (t.error_json IS NULL OR trim(t.error_json, char(9, 10, 13, 32)) = 'null'),
                    t.completed_at, t.rollout_end_ordinal, t.rollout_end_byte_offset,
                    p.next_rollout_ordinal, p.next_rollout_byte_offset
             FROM thread_turns t
             LEFT JOIN thread_history_projection_state p ON p.thread_id = t.thread_id
             WHERE t.thread_id = ?1
             ORDER BY t.rollout_ordinal DESC, t.turn_id DESC
             LIMIT 1",
            [&thread_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("Could not read Codex saved turn metadata: {error}"))?;
    let Some((
        turn_id,
        status,
        error_is_absent,
        completed_at,
        end_ordinal,
        end_offset,
        next_ordinal,
        next_offset,
    )) = latest
    else {
        return Ok(NoInterruption);
    };
    if status != "interrupted" && (status != "failed" || error_is_absent) {
        return Ok(NoInterruption);
    }
    let Some(turn_id) = canonical_uuid(&turn_id) else {
        return Ok(NoInterruption);
    };
    let (Some(_), Some(end_ordinal), Some(end_offset)) = (completed_at, end_ordinal, end_offset)
    else {
        return Ok(NoInterruption);
    };
    if end_ordinal < 0 || end_offset <= 0 {
        return Ok(NoInterruption);
    }
    let Some(mut rollout) = open_saved_rollout(config_dir, &rollout_path, &thread_key) else {
        return Ok(NoInterruption);
    };
    let head = SavedThreadHead { thread_id, turn_id };
    // Keep only the saved head binding for native discovery. No saved error
    // payload is read into Rust or treated as evidence of a usage limit.
    if !error_is_absent {
        return Ok(SavedInterruptedPoint::ErrorProbe(head));
    }
    // A valid interrupted row with no projection cursor, or a cursor that has
    // not reached the turn's persisted end, remains visible as unconfirmed.
    // Keep the path/session ownership check above before exposing that state.
    let Some((next_ordinal, next_offset)) = next_ordinal.zip(next_offset) else {
        return Ok(Unconfirmed(head, UnconfirmedReason::MissingCursor));
    };
    if next_ordinal <= end_ordinal || next_offset < end_offset {
        return Ok(Unconfirmed(head, UnconfirmedReason::LaggingCursor));
    }
    if let Err(reason) = check_rollout_cursor_boundary(&mut rollout, (next_offset - 1) as u64) {
        return Ok(Unconfirmed(head, reason));
    }
    Ok(Confirmed(head))
}

// A lazy projection can end before EOF. Read only the last projected byte to
// distinguish an interior offset or an unterminated record from a cursor past EOF.
fn check_rollout_cursor_boundary(
    file: &mut File,
    last_projected_byte: u64,
) -> Result<(), UnconfirmedReason> {
    file.seek(SeekFrom::Start(last_projected_byte))
        .map_err(|_| UnconfirmedReason::CursorReadFailed)?;
    let mut byte = [0_u8; 1];
    match file.read_exact(&mut byte) {
        Ok(()) if byte[0] == b'\n' => Ok(()),
        Ok(()) => Err(UnconfirmedReason::CursorInsideRecord),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
            Err(UnconfirmedReason::CursorPastEof)
        }
        Err(_) => Err(UnconfirmedReason::CursorReadFailed),
    }
}

fn open_saved_rollout(config_dir: &Path, raw_path: &str, thread_id: &str) -> Option<File> {
    let config_root = config_dir.canonicalize().ok()?;
    let sessions = config_dir.join("sessions").canonicalize().ok()?;
    if !sessions.starts_with(&config_root) || sessions == config_root {
        return None;
    }
    let raw_path = Path::new(raw_path.trim_start_matches(r"\\?\"));
    if !raw_path.is_absolute() || !is_rollout_file_name(raw_path) {
        return None;
    }
    let rollout = raw_path.canonicalize().ok()?;
    if !rollout.starts_with(&sessions) || !is_rollout_file_name(&rollout) || !rollout.is_file() {
        return None;
    }
    let mut file = File::open(&rollout).ok()?;
    (read_rollout_session_id(&mut file)?.as_str() == thread_id).then_some(file)
}

/// Read the recorded logical effort for one exact turn from its active rollout.
pub(crate) fn codex_turn_reasoning_effort(
    thread_id: &str,
    turn_id: &str,
    model: &str,
) -> Option<CodexReasoningEffort> {
    let (config_dir, db_path) = active_codex_state_db()?;
    codex_turn_reasoning_effort_from_db(&config_dir, &db_path, thread_id, turn_id, model)
}

fn codex_turn_reasoning_effort_from_db(
    config_dir: &Path,
    db_path: &Path,
    thread_id: &str,
    turn_id: &str,
    model: &str,
) -> Option<CodexReasoningEffort> {
    if uuid::Uuid::parse_str(thread_id).ok()?.to_string() != thread_id
        || turn_id.is_empty()
        || model.is_empty()
    {
        return None;
    }

    let conn = open_read_only(db_path)?;
    let raw_path: String = conn
        .query_row(
            "SELECT rollout_path FROM threads WHERE id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .ok()?;
    let config_root = config_dir.canonicalize().ok()?;
    let sessions = config_dir.join("sessions").canonicalize().ok()?;
    if !sessions.starts_with(&config_root) || sessions == config_root {
        return None;
    }
    let raw_path = Path::new(&raw_path);
    if !raw_path.is_absolute() || !is_rollout_file_name(raw_path) {
        return None;
    }
    let rollout = raw_path.canonicalize().ok()?;
    if !rollout.starts_with(&sessions) || !is_rollout_file_name(&rollout) || !rollout.is_file() {
        return None;
    }

    let mut file = File::open(rollout).ok()?;
    if read_rollout_session_id(&mut file)?.as_str() != thread_id {
        return None;
    }
    read_turn_context_effort(file, turn_id, model)
}

fn is_rollout_file_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}

fn read_rollout_session_id(file: &mut File) -> Option<String> {
    let mut reader = BufReader::new(file.take(SESSION_META_HEAD_BYTES));
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).ok()?;
    if line.last() != Some(&b'\n') {
        return None;
    }
    let entry: serde_json::Value = serde_json::from_slice(&line).ok()?;
    if entry.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    Some(entry.get("payload")?.get("id")?.as_str()?.to_owned())
}

const ROLLOUT_MARKER_OVERLAP_BYTES: usize = b"turn_context".len() - 1;

#[derive(Default)]
struct PendingRolloutLine {
    // Chunks are encountered newest-first. Only a chunk's leading fragment can
    // cross into the next read; retain its buffer rather than copy/reverse it.
    fragments: Vec<(Vec<u8>, usize)>,
    len: usize,
    has_marker: bool,
    head: [u8; ROLLOUT_MARKER_OVERLAP_BYTES],
    head_len: usize,
    discard: bool,
}

impl PendingRolloutLine {
    fn reset(&mut self, reusable: &mut Vec<Vec<u8>>) {
        reusable.extend(self.fragments.drain(..).map(|(chunk, _)| chunk));
        self.len = 0;
        self.has_marker = false;
        self.head_len = 0;
        self.discard = false;
    }

    fn marker_with_earlier(&self, earlier: &[u8]) -> bool {
        if self.has_marker || rollout_marker_in(earlier) {
            return true;
        }
        // This overlap only joins fragments of the same logical line. Reset at
        // every newline so marker bytes never join across separate JSON rows.
        let tail_len = earlier.len().min(ROLLOUT_MARKER_OVERLAP_BYTES);
        let mut boundary = [0; 2 * ROLLOUT_MARKER_OVERLAP_BYTES];
        boundary[..tail_len].copy_from_slice(&earlier[earlier.len() - tail_len..]);
        boundary[tail_len..tail_len + self.head_len].copy_from_slice(&self.head[..self.head_len]);
        rollout_marker_in(&boundary[..tail_len + self.head_len])
    }

    fn retain_prefix(&mut self, chunk: Vec<u8>, len: usize, reusable: &mut Vec<Vec<u8>>) {
        if self.discard || self.len + len > MAX_TURN_CONTEXT_LINE_BYTES {
            self.reset(reusable);
            self.discard = true;
            reusable.push(chunk);
            return;
        }
        if len == 0 {
            reusable.push(chunk);
            return;
        }
        let prefix = &chunk[..len];
        self.has_marker = self.marker_with_earlier(prefix);
        let mut head = [0; ROLLOUT_MARKER_OVERLAP_BYTES];
        let own_len = prefix.len().min(head.len());
        head[..own_len].copy_from_slice(&prefix[..own_len]);
        let carry_len = (head.len() - own_len).min(self.head_len);
        head[own_len..own_len + carry_len].copy_from_slice(&self.head[..carry_len]);
        self.head = head;
        self.head_len = own_len + carry_len;
        self.len += len;
        self.fragments.push((chunk, len));
        #[cfg(test)]
        record_rollout_proof_work(|work| {
            work.peak_retained_bytes = work
                .peak_retained_bytes
                .max(self.fragments.len() * ROLLOUT_READ_CHUNK_BYTES);
        });
    }

    fn matching_effort(
        &self,
        earlier: &[u8],
        turn_id: &str,
        model: &str,
    ) -> Option<Option<CodexReasoningEffort>> {
        let len = self.len + earlier.len();
        if self.discard
            || len == 0
            || len > MAX_TURN_CONTEXT_LINE_BYTES
            || !self.marker_with_earlier(earlier)
        {
            return None;
        }
        if self.fragments.is_empty() {
            return matching_turn_context_effort(earlier, turn_id, model);
        }
        // Only a candidate that spans read chunks needs a contiguous copy.
        // Parse exactly the bytes already screened; do not reread or cache proof.
        let mut line = Vec::with_capacity(len);
        line.extend_from_slice(earlier);
        for (chunk, used) in self.fragments.iter().rev() {
            line.extend_from_slice(&chunk[..*used]);
        }
        #[cfg(test)]
        record_rollout_proof_work(|work| work.assembled_bytes += line.len());
        matching_turn_context_effort(&line, turn_id, model)
    }
}

fn rollout_marker_in(bytes: &[u8]) -> bool {
    // A valid JSON string spelling turn_context contains either its literal
    // ASCII spelling or at least one ASCII Unicode escape beginning with \u00.
    memchr::memmem::find(bytes, b"turn_context").is_some()
        || memchr::memmem::find(bytes, br"\u00").is_some()
}

fn read_turn_context_effort(
    mut file: File,
    turn_id: &str,
    model: &str,
) -> Option<CodexReasoningEffort> {
    let mut end = file.metadata().ok()?.len();
    let mut reusable = Vec::new();
    let mut pending = PendingRolloutLine {
        // The EOF suffix is not a complete record, even when it looks like JSON.
        discard: true,
        ..Default::default()
    };
    while end > 0 {
        let mut chunk = reusable.pop().unwrap_or_else(|| {
            #[cfg(test)]
            record_rollout_proof_work(|work| work.chunks_allocated += 1);
            vec![0; ROLLOUT_READ_CHUNK_BYTES]
        });
        let start = end.saturating_sub(ROLLOUT_READ_CHUNK_BYTES as u64);
        let bytes = &mut chunk[..(end - start) as usize];
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(bytes).ok()?;
        #[cfg(test)]
        record_rollout_proof_work(|work| work.read_bytes += bytes.len());

        let mut line_end = bytes.len();
        for newline in memchr::memrchr_iter(b'\n', bytes) {
            if let Some(effort) =
                pending.matching_effort(&bytes[newline + 1..line_end], turn_id, model)
            {
                // Some(None) is a latest exact record with unknown/absent
                // effort. It must deny proof rather than scan to an older Ultra.
                return effort;
            }
            pending.reset(&mut reusable);
            line_end = newline;
        }
        pending.retain_prefix(chunk, line_end, &mut reusable);
        end = start;
    }
    // The remaining first line was already validated as session_meta.
    None
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct RolloutProofWork {
    read_bytes: usize,
    chunks_allocated: usize,
    assembled_bytes: usize,
    json_bytes: usize,
    peak_retained_bytes: usize,
}

#[cfg(test)]
thread_local! {
    static ROLLOUT_PROOF_WORK: std::cell::Cell<RolloutProofWork> = const { std::cell::Cell::new(RolloutProofWork {
        read_bytes: 0,
        chunks_allocated: 0,
        assembled_bytes: 0,
        json_bytes: 0,
        peak_retained_bytes: 0,
    }) };
    static TURN_CONTEXT_JSON_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_rollout_proof_work(update: impl FnOnce(&mut RolloutProofWork)) {
    ROLLOUT_PROOF_WORK.with(|work| {
        let mut current = work.get();
        update(&mut current);
        work.set(current);
    });
}

fn matching_turn_context_effort(
    line: &[u8],
    turn_id: &str,
    model: &str,
) -> Option<Option<CodexReasoningEffort>> {
    let line = std::str::from_utf8(line).ok()?;
    // A JSON string spelling turn_context contains either the literal or a
    // Unicode escape for one of its ASCII characters. Only these lines can match.
    if !line.contains("turn_context") && !line.contains(r"\u00") {
        return None;
    }
    #[cfg(test)]
    {
        TURN_CONTEXT_JSON_PARSES.set(TURN_CONTEXT_JSON_PARSES.get() + 1);
        record_rollout_proof_work(|work| work.json_bytes += line.len());
    }
    let entry: serde_json::Value = serde_json::from_str(line).ok()?;
    let payload = entry.get("payload")?;
    if entry.get("type")?.as_str()? != "turn_context"
        || payload.get("turn_id")?.as_str()? != turn_id
        || payload.get("model")?.as_str()? != model
    {
        return None;
    }
    // A matching record with an absent/unknown effort supersedes older ones.
    Some(
        payload
            .get("effort")
            .and_then(serde_json::Value::as_str)
            .and_then(|effort| effort.parse().ok()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    const THREAD_ID: &str = "019c0000-0000-7000-8000-000000000001";
    const OTHER_THREAD_ID: &str = "019c0000-0000-7000-8000-000000000002";
    const MODEL: &str = "gpt-6.2-sol-sublyx";

    fn turn_context(turn_id: &str, model: &str, effort: &str) -> String {
        format!(
            "{}\n",
            json!({"type": "turn_context", "payload": {
                "turn_id": turn_id, "model": model, "effort": effort,
            }})
        )
    }

    fn session_meta(thread_id: &str) -> String {
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": thread_id}})
        )
    }

    fn rollout_in(directory: &Path) -> PathBuf {
        fs::create_dir_all(directory).expect("create rollout directory");
        directory.join("rollout-2026-11-20T12-30-00.jsonl")
    }

    fn state_db_with_rollout(config_dir: &Path, rollout: &Path) -> PathBuf {
        let db_path = config_dir.join(CODEX_STATE_DB_FILENAME);
        let conn = rusqlite::Connection::open(&db_path).expect("open fixture state db");
        conn.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT);")
            .expect("create state db tables");
        conn.execute(
            "INSERT INTO threads (id, rollout_path) VALUES (?1, ?2)",
            [THREAD_ID, rollout.to_str().expect("rollout fixture path")],
        )
        .expect("seed state db");
        db_path
    }

    #[test]
    fn includes_config_sqlite_home() {
        let temp = tempdir().expect("tempdir");
        let sqlite_home = temp.path().join("sqlite-home");
        // TOML literal strings preserve Windows backslashes without escape parsing.
        let config_text = format!("sqlite_home = '''{}'''\n", sqlite_home.display());

        let paths = codex_state_db_paths(temp.path(), &config_text);

        assert_eq!(
            paths,
            vec![
                temp.path().join(CODEX_STATE_DB_FILENAME),
                sqlite_home.join(CODEX_STATE_DB_FILENAME),
            ]
        );
    }

    #[test]
    fn active_state_db_prefers_configured_home_and_query_reads_thread_model() {
        let temp = tempdir().expect("tempdir");
        let sqlite_home = temp.path().join("sqlite-home");
        std::fs::create_dir_all(&sqlite_home).expect("create sqlite home");
        let db_path = sqlite_home.join(CODEX_STATE_DB_FILENAME);
        let conn = rusqlite::Connection::open(&db_path).expect("open state db");
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model TEXT); \
             INSERT INTO threads (id, model) VALUES ('t1', 'deepseek-v4-flash');",
        )
        .expect("seed state db");
        drop(conn);

        let config_text = format!("sqlite_home = '''{}'''\n", sqlite_home.display());
        let active =
            resolve_active_codex_state_db_path(temp.path(), &config_text).expect("active state db");
        assert_eq!(active, db_path);
        assert_eq!(
            codex_thread_model_from_db("t1", &db_path).as_deref(),
            Some("deepseek-v4-flash")
        );
        assert_eq!(codex_thread_model_from_db("missing", &db_path), None);
    }

    #[test]
    fn active_state_db_prefers_codex_root_when_no_override() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join(CODEX_STATE_DB_FILENAME);
        std::fs::write(&db_path, b"root").expect("write root state db");

        let active = resolve_active_codex_state_db_path(temp.path(), "").expect("active state db");
        assert_eq!(active, db_path);
    }

    #[test]
    fn finds_exact_turn_effort_without_writing_state_or_rollout() {
        let temp = tempdir().expect("tempdir");
        let rollout = rollout_in(&temp.path().join("sessions/2026/11/20"));
        let mut contents = session_meta(THREAD_ID);
        contents.push_str(&turn_context("ordinary", MODEL, "xhigh"));
        contents.push_str(&turn_context("target", MODEL, "ultra"));
        contents.push_str(&turn_context("other", MODEL, "max"));
        contents.push_str(&turn_context("target", "another-model", "low"));
        contents.push_str(&turn_context("unknown-effort", MODEL, "unknown"));
        // An in-progress append cannot override a prior complete record.
        contents.push_str(turn_context("target", MODEL, "high").trim_end());
        fs::write(&rollout, &contents).expect("write fixture rollout");
        let db_path = state_db_with_rollout(temp.path(), &rollout);
        let db_before = fs::read(&db_path).expect("read fixture db bytes");
        let lookup = |thread_id, turn_id, model| {
            codex_turn_reasoning_effort_from_db(temp.path(), &db_path, thread_id, turn_id, model)
        };

        assert_eq!(
            lookup(THREAD_ID, "target", MODEL),
            Some(CodexReasoningEffort::Ultra)
        );
        assert_eq!(
            lookup(THREAD_ID, "ordinary", MODEL),
            Some(CodexReasoningEffort::XHigh)
        );
        assert_eq!(lookup(THREAD_ID, "unknown-effort", MODEL), None);
        assert_eq!(lookup(THREAD_ID, "missing-turn", MODEL), None);
        assert_eq!(lookup(THREAD_ID, "target", "missing-model"), None);
        assert_eq!(lookup(OTHER_THREAD_ID, "target", MODEL), None);
        assert_eq!(fs::read(&db_path).expect("read state db"), db_before);
        assert_eq!(fs::read_to_string(rollout).expect("read rollout"), contents);
    }

    #[test]
    fn ignores_rollouts_outside_sessions_or_with_invalid_first_session_meta() {
        for (directory, first_line) in [
            ("outside", session_meta(THREAD_ID)),
            ("sessions", session_meta(OTHER_THREAD_ID)),
            (
                "sessions",
                "{\"type\":\"session_meta\",\"payload\":{}}\n".into(),
            ),
            ("sessions", turn_context("earlier", MODEL, "high")),
        ] {
            let temp = tempdir().expect("tempdir");
            let rollout = rollout_in(&temp.path().join(directory));
            fs::create_dir_all(temp.path().join("sessions")).expect("create sessions directory");
            let contents =
                first_line + &session_meta(THREAD_ID) + &turn_context("target", MODEL, "ultra");
            fs::write(&rollout, contents).expect("write rollout");
            let db_path = state_db_with_rollout(temp.path(), &rollout);

            assert_eq!(
                codex_turn_reasoning_effort_from_db(
                    temp.path(),
                    &db_path,
                    THREAD_ID,
                    "target",
                    MODEL
                ),
                None
            );
        }
    }

    #[test]
    fn rollout_effort_skips_json_parsing_for_replayed_tool_outputs() {
        let temp = tempdir().unwrap();
        let rollout = rollout_in(temp.path());
        let target_line = turn_context("target", MODEL, "ultra");

        for output_bytes in [128, 3 * ROLLOUT_READ_CHUNK_BYTES] {
            let mut contents = session_meta(THREAD_ID);
            contents.push_str(&target_line);
            let output = json!({"type":"response_item","payload":{
                "type":"function_call_output","output":"x".repeat(output_bytes)
            }})
            .to_string();
            assert!(output.len() < MAX_TURN_CONTEXT_LINE_BYTES);
            for _ in 0..24 {
                contents.push_str(&output);
                contents.push('\n');
            }
            fs::write(&rollout, &contents).unwrap();

            for _ in 0..3 {
                TURN_CONTEXT_JSON_PARSES.set(0);
                ROLLOUT_PROOF_WORK.set(RolloutProofWork::default());
                let effort =
                    read_turn_context_effort(File::open(&rollout).unwrap(), "target", MODEL);
                assert_eq!(effort, Some(CodexReasoningEffort::Ultra));
                assert_eq!(TURN_CONTEXT_JSON_PARSES.get(), 1);
                let work = ROLLOUT_PROOF_WORK.get();
                assert_eq!(work.read_bytes, contents.len());
                assert!(
                    work.chunks_allocated
                        <= MAX_TURN_CONTEXT_LINE_BYTES / ROLLOUT_READ_CHUNK_BYTES + 2,
                    "{work:?}"
                );
                assert!(
                    work.assembled_bytes <= target_line.trim_end().len(),
                    "{work:?}"
                );
                assert_eq!(work.json_bytes, target_line.trim_end().len());
                assert!(
                    work.peak_retained_bytes
                        <= MAX_TURN_CONTEXT_LINE_BYTES + ROLLOUT_READ_CHUNK_BYTES,
                    "{work:?}"
                );
            }
        }
    }

    fn reference_rollout_effort(
        contents: &[u8],
        turn: &str,
        model: &str,
    ) -> Option<CodexReasoningEffort> {
        let mut effort = None;
        for line in contents.split_inclusive(|byte| *byte == b'\n').skip(1) {
            if line.last() != Some(&b'\n') || line.len() - 1 > MAX_TURN_CONTEXT_LINE_BYTES {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<serde_json::Value>(line) else {
                continue;
            };
            if entry.get("type").and_then(serde_json::Value::as_str) != Some("turn_context")
                || entry
                    .pointer("/payload/turn_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(turn)
                || entry
                    .pointer("/payload/model")
                    .and_then(serde_json::Value::as_str)
                    != Some(model)
            {
                continue;
            }
            effort = entry
                .pointer("/payload/effort")
                .and_then(serde_json::Value::as_str)
                .and_then(|effort| effort.parse().ok());
        }
        effort
    }

    #[test]
    fn rollout_effort_screens_literal_and_escaped_markers_across_chunk_boundaries() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let rollout = rollout_in(temp.path());
        for (marker, line) in [
            ("turn_context", turn_context("target", MODEL, "ultra")),
            (
                r"\u00",
                turn_context("target", MODEL, "ultra")
                    .replace("turn_context", r"tu\u0072n_context"),
            ),
        ] {
            for split in 0..=marker.len() {
                let mut contents = session_meta(THREAD_ID);
                let boundary = contents.len() + line.find(marker).unwrap() + split;
                contents.push_str(&line);
                let tail = "{\"type\":\"response_item\",\"payload\":\"";
                let end = "\"}\n";
                let padding = (boundary + ROLLOUT_READ_CHUNK_BYTES
                    - (contents.len() + tail.len() + end.len()) % ROLLOUT_READ_CHUNK_BYTES)
                    % ROLLOUT_READ_CHUNK_BYTES;
                contents.push_str(tail);
                contents.push_str(&"x".repeat(padding + ROLLOUT_READ_CHUNK_BYTES));
                contents.push_str(end);
                assert_eq!((contents.len() - boundary) % ROLLOUT_READ_CHUNK_BYTES, 0);
                fs::write(&rollout, &contents).unwrap();
                TURN_CONTEXT_JSON_PARSES.set(0);
                ROLLOUT_PROOF_WORK.set(RolloutProofWork::default());
                assert_eq!(
                    reference_rollout_effort(contents.as_bytes(), "target", MODEL),
                    Some(CodexReasoningEffort::Ultra)
                );
                assert_eq!(
                    read_turn_context_effort(File::open(&rollout).unwrap(), "target", MODEL),
                    Some(CodexReasoningEffort::Ultra)
                );
                assert_eq!(TURN_CONTEXT_JSON_PARSES.get(), 1);
                assert!(ROLLOUT_PROOF_WORK.get().assembled_bytes <= line.len());
            }
        }
    }

    #[test]
    fn rollout_effort_matches_reference_at_line_limits_and_delimiter_edges() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let rollout = rollout_in(temp.path());
        let mut contents = session_meta(THREAD_ID);
        contents.push_str(&turn_context("target", MODEL, "high"));
        let mut exact = turn_context("target", MODEL, "ultra").trim_end().to_owned();
        exact.push_str(&" ".repeat(MAX_TURN_CONTEXT_LINE_BYTES - exact.len()));
        contents.push_str(&exact);
        contents.push('\n');
        let mut oversized = turn_context("target", MODEL, "low").trim_end().to_owned();
        oversized.push_str(&" ".repeat(MAX_TURN_CONTEXT_LINE_BYTES + 1 - oversized.len()));
        contents.push_str(&oversized);
        contents.push('\n');
        // A malformed newer candidate must not hide the last valid exact row.
        contents.push_str("{\"type\":\"turn_context\",not-json}\n\n");
        for suffix in ["", "\n", "{\"type\":\"turn_context\"}"] {
            let fixture = format!("{contents}{suffix}");
            fs::write(&rollout, fixture.as_bytes()).unwrap();
            assert_eq!(
                reference_rollout_effort(fixture.as_bytes(), "target", MODEL),
                Some(CodexReasoningEffort::Ultra)
            );
            assert_eq!(
                read_turn_context_effort(File::open(&rollout).unwrap(), "target", MODEL),
                Some(CodexReasoningEffort::Ultra)
            );
        }
        for effort in [serde_json::Value::Null, json!(17), json!("future-tier")] {
            let latest = json!({"type":"turn_context","payload": {
                "turn_id":"target", "model":MODEL, "effort":effort
            }});
            let fixture = format!("{contents}{latest}\n");
            fs::write(&rollout, fixture.as_bytes()).unwrap();
            assert_eq!(
                reference_rollout_effort(fixture.as_bytes(), "target", MODEL),
                None
            );
            assert_eq!(
                read_turn_context_effort(File::open(&rollout).unwrap(), "target", MODEL),
                None
            );
        }
        let absent = json!({"type":"turn_context","payload": {"turn_id":"target", "model":MODEL}});
        let fixture = format!("{contents}{absent}\n");
        fs::write(&rollout, fixture.as_bytes()).unwrap();
        assert_eq!(
            reference_rollout_effort(fixture.as_bytes(), "target", MODEL),
            None
        );
        assert_eq!(
            read_turn_context_effort(File::open(&rollout).unwrap(), "target", MODEL),
            None
        );
        // End a record exactly at each side of a reverse-read boundary.
        for length in [
            ROLLOUT_READ_CHUNK_BYTES - 1,
            ROLLOUT_READ_CHUNK_BYTES,
            ROLLOUT_READ_CHUNK_BYTES + 1,
        ] {
            let mut fixture = session_meta(THREAD_ID);
            fixture.push_str(&turn_context("target", MODEL, "ultra"));
            fixture.push_str(&"\n".repeat(length));
            fs::write(&rollout, fixture.as_bytes()).unwrap();
            assert_eq!(
                read_turn_context_effort(File::open(&rollout).unwrap(), "target", MODEL),
                reference_rollout_effort(fixture.as_bytes(), "target", MODEL)
            );
        }
    }

    #[test]
    fn rollout_effort_fresh_lookup_observes_same_stamp_rewrites_appends_and_replacement() {
        use std::io::Write;
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let rollout = rollout_in(&temp.path().join("sessions"));
        let contents = session_meta(THREAD_ID)
            + &turn_context("target", MODEL, "ultra")
            + &turn_context("other_", MODEL, "low");
        fs::write(&rollout, session_meta(THREAD_ID)).unwrap();
        let db_path = state_db_with_rollout(temp.path(), &rollout);
        let lookup = || {
            codex_turn_reasoning_effort_from_db(temp.path(), &db_path, THREAD_ID, "target", MODEL)
        };
        assert_eq!(lookup(), None);
        let mut initial_append = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        initial_append
            .write_all(&contents.as_bytes()[session_meta(THREAD_ID).len()..])
            .unwrap();
        initial_append.flush().unwrap();
        drop(initial_append);
        assert_eq!(lookup(), Some(CodexReasoningEffort::Ultra));
        let stamp =
            filetime::FileTime::from_last_modification_time(&fs::metadata(&rollout).unwrap());
        let rewritten = contents.replace("other_", "target");
        assert_eq!(rewritten.len(), contents.len());
        fs::write(&rollout, &rewritten).unwrap();
        filetime::set_file_mtime(&rollout, stamp).unwrap();
        assert_eq!(lookup(), Some(CodexReasoningEffort::Low));
        assert_eq!(lookup(), Some(CodexReasoningEffort::Low));
        let mut writer = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        writer
            .write_all(turn_context("target", MODEL, "high").trim_end().as_bytes())
            .unwrap();
        writer.flush().unwrap();
        assert_eq!(lookup(), Some(CodexReasoningEffort::Low));
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert_eq!(lookup(), Some(CodexReasoningEffort::High));
        let replacement = rollout.with_file_name("rollout-replacement.jsonl");
        fs::write(
            &replacement,
            session_meta(THREAD_ID) + &turn_context("target", MODEL, "xhigh"),
        )
        .unwrap();
        fs::remove_file(&rollout).unwrap();
        fs::rename(&replacement, &rollout).unwrap();
        assert_eq!(lookup(), Some(CodexReasoningEffort::XHigh));
        let relocated = rollout.with_file_name("rollout-relocated.jsonl");
        fs::write(
            &relocated,
            session_meta(THREAD_ID) + &turn_context("target", MODEL, "max"),
        )
        .unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE threads SET rollout_path = ?1 WHERE id = ?2",
            [relocated.to_str().unwrap(), THREAD_ID],
        )
        .unwrap();
        drop(conn);
        assert_eq!(lookup(), Some(CodexReasoningEffort::Max));
        fs::write(
            &relocated,
            session_meta(OTHER_THREAD_ID) + &turn_context("target", MODEL, "ultra"),
        )
        .unwrap();
        assert_eq!(lookup(), None);
    }

    #[test]
    fn rollout_effort_respects_escaped_keys_duplicate_types_and_latest_unknown_effort() {
        let temp = tempdir().unwrap();
        let rollout = rollout_in(temp.path());
        let mut contents = session_meta(THREAD_ID);
        contents.push_str(&turn_context("target", "m", "high"));
        contents.push_str(concat!(
            r#"{"type":"response_item","ty\u0070e":"tu\u0072n_context","pay\u006coad":{"turn_id":"target","model":"m","effort":"ultra"}}"#,
            "\n",
            r#"{"type":"turn_context","type":"event_msg","payload":{"turn_id":"target","model":"m","effort":"low"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"turn_context","turn_id":"target","model":"m","effort":"low"}}"#,
            "\n"
        ));
        fs::write(&rollout, &contents).unwrap();
        let read = || read_turn_context_effort(File::open(&rollout).unwrap(), "target", "m");
        assert_eq!(read(), Some(CodexReasoningEffort::Ultra));

        contents.push_str(&turn_context("target", "m", "future-tier"));
        fs::write(&rollout, contents).unwrap();
        assert_eq!(read(), None);
    }

    #[test]
    fn rollout_effort_rejects_malformed_candidate_records() {
        let temp = tempdir().unwrap();
        let rollout = rollout_in(temp.path());
        let mut contents = session_meta(THREAD_ID).into_bytes();
        contents.extend_from_slice(turn_context("target", "m", "high").as_bytes());
        let prefix = br#"{"type":"turn_context","payload":{"turn_id":"target","model":"m","effort":"ultra"},"other":"#;
        for malformed in [
            b"1e9999".to_vec(),
            [b"\"".as_slice(), &[0xff], b"\""].concat(),
            format!("{}0{}", "[".repeat(150), "]".repeat(150)).into_bytes(),
        ] {
            contents.extend_from_slice(prefix);
            contents.extend_from_slice(&malformed);
            contents.extend_from_slice(b"}\n");
        }
        fs::write(&rollout, contents).unwrap();
        assert_eq!(
            read_turn_context_effort(File::open(&rollout).unwrap(), "target", "m"),
            Some(CodexReasoningEffort::High)
        );
    }

    #[test]
    fn finds_current_turn_effort_behind_a_large_tool_result() {
        let temp = tempdir().expect("tempdir");
        let rollout = rollout_in(&temp.path().join("sessions"));
        let mut contents = session_meta(THREAD_ID);
        contents.push_str(&turn_context("target", MODEL, "xhigh"));
        contents.push_str(&turn_context("target", MODEL, "ultra"));
        contents.push_str(
            &json!({"type": "response_item", "payload": {
                "type": "function_call_output", "output": "x".repeat(2 * 1024 * 1024),
            }})
            .to_string(),
        );
        contents.push('\n');
        contents.push_str(&turn_context("recent", MODEL, "max"));
        contents.push_str(turn_context("target", MODEL, "high").trim_end());
        fs::write(&rollout, contents).expect("write rollout");

        let open = || File::open(&rollout).expect("open rollout");
        assert_eq!(
            read_turn_context_effort(open(), "target", MODEL),
            Some(CodexReasoningEffort::Ultra)
        );
        assert_eq!(
            read_turn_context_effort(open(), "recent", MODEL),
            Some(CodexReasoningEffort::Max)
        );
    }

    fn interrupted_projection_fixture(
        directory: &Path,
        rows: &[(&str, &str, &str, &str, i64, i64, i64)],
    ) -> (rusqlite::Connection, rusqlite::Connection) {
        let state = rusqlite::Connection::open(directory.join(CODEX_STATE_DB_FILENAME)).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL,
                    archived INTEGER NOT NULL DEFAULT 0,
                    attached_thread_parent_id TEXT, agent_role TEXT, agent_nickname TEXT,
                    thread_source TEXT, source TEXT, recency_at_ms INTEGER,
                    updated_at_ms INTEGER, created_at_ms INTEGER
                );",
            )
            .unwrap();
        let history =
            rusqlite::Connection::open(directory.join(CODEX_THREAD_HISTORY_DB_FILENAME)).unwrap();
        history
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT NOT NULL, turn_id TEXT NOT NULL,
                    rollout_ordinal INTEGER NOT NULL, status TEXT NOT NULL, error_json TEXT,
                    completed_at INTEGER,
                    rollout_end_ordinal INTEGER, rollout_end_byte_offset INTEGER
                );
                 CREATE TABLE thread_history_projection_state (
                    thread_id TEXT PRIMARY KEY, next_rollout_byte_offset INTEGER NOT NULL,
                    next_rollout_ordinal INTEGER NOT NULL
                );",
            )
            .unwrap();
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        for (thread, turn, source, thread_source, end_ordinal, end_offset, next_ordinal) in rows {
            let rollout_path = sessions.join(format!("rollout-{thread}.jsonl"));
            let session_meta = serde_json::json!({
                "type": "session_meta",
                "payload": { "id": thread },
            })
            .to_string()
                + "\n";
            let padding = (*end_offset as usize) - session_meta.len() - 2;
            let rollout = format!("{session_meta}\"{}\"\n", "x".repeat(padding));
            fs::write(&rollout_path, rollout).unwrap();
            state
                .execute(
                    "INSERT INTO threads
                     (id, rollout_path, source, thread_source, recency_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        thread,
                        rollout_path.to_str().unwrap(),
                        source,
                        thread_source,
                        next_ordinal
                    ],
                )
                .unwrap();
            history
                .execute(
                    "INSERT INTO thread_turns
                     (thread_id, turn_id, rollout_ordinal, status, completed_at,
                      rollout_end_ordinal, rollout_end_byte_offset)
                     VALUES (?1, ?2, ?3, 'interrupted', ?4, ?5, ?6)",
                    rusqlite::params![thread, turn, next_ordinal - 1, 1, end_ordinal, end_offset],
                )
                .unwrap();
            history
                .execute(
                    "INSERT INTO thread_history_projection_state
                     (thread_id, next_rollout_byte_offset, next_rollout_ordinal)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![thread, end_offset + 1, next_ordinal],
                )
                .unwrap();
        }
        (state, history)
    }

    #[test]
    fn saved_interrupted_reader_returns_bounded_main_rows_and_exact_rechecks() {
        let temp = tempdir().unwrap();
        let rows: Vec<_> = (1..=6)
            .map(|index| {
                let thread = format!("019c0000-0000-7000-8000-{index:012x}");
                let turn = format!("019c0000-0001-7000-8000-{index:012x}");
                (thread, turn)
            })
            .collect();
        let fixture: Vec<_> = rows
            .iter()
            .map(|(thread, turn)| {
                (
                    thread.as_str(),
                    turn.as_str(),
                    "vscode",
                    "user",
                    10,
                    100,
                    11,
                )
            })
            .collect();
        let (state, history) = interrupted_projection_fixture(temp.path(), &fixture);
        let read = read_saved_interrupted_from_dbs(temp.path(), &state, &history).unwrap();
        assert_eq!(read.len(), 6);
        let exact = read_saved_interrupted_point(
            temp.path(),
            &state,
            &history,
            uuid::Uuid::parse_str(&rows[2].0).unwrap(),
        )
        .unwrap();
        let SavedInterruptedPoint::Confirmed(head) = exact else {
            panic!("expected an exact confirmed interruption");
        };
        assert_eq!(head.turn_id.to_string(), rows[2].1);
    }

    #[test]
    fn saved_interrupted_reader_accepts_a_lazy_materialization_boundary_before_eof() {
        let temp = tempdir().unwrap();
        let thread = "019c0000-0000-7000-8000-000000000021";
        let turn = "019c0000-0001-7000-8000-000000000021";
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[(thread, turn, "appServer", "user", 10, 100, 11)],
        );
        let rollout = temp
            .path()
            .join("sessions")
            .join(format!("rollout-{thread}.jsonl"));
        let mut contents = fs::read(&rollout).unwrap();
        let mut sweep = SavedInterruptedSweep::default();
        for tail_bytes in [32, 2 * 1024 * 1024] {
            contents.extend_from_slice(format!("\"{}\"\n", "x".repeat(tail_bytes)).as_bytes());
            fs::write(&rollout, &contents).unwrap();
            let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
            assert!(scan.unconfirmed_heads.is_empty());
            assert_eq!(scan.heads.len(), 1);
            assert_eq!(scan.heads[0].thread_id.to_string(), thread);
            assert_eq!(scan.heads[0].turn_id.to_string(), turn);
        }
    }

    #[test]
    fn damaged_saved_interruptions_are_counted_as_unconfirmed() {
        let temp = tempdir().unwrap();
        let thread = "019c0000-0000-7000-8000-000000000022";
        let turn = "019c0000-0001-7000-8000-000000000022";
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[(thread, turn, "vscode", "user", 4, 100, 5)],
        );
        let rollout = temp
            .path()
            .join("sessions")
            .join(format!("rollout-{thread}.jsonl"));
        let healthy = fs::read(&rollout).unwrap();
        let mut damaged = healthy.clone();
        *damaged.last_mut().unwrap() = b'x';
        fs::write(&rollout, damaged).unwrap();
        let mut sweep = SavedInterruptedSweep::default();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert_eq!(scan.unconfirmed_heads.len(), 1);
        assert_eq!(sweep.unconfirmed.cursor_inside_record, 1);
        assert_eq!(sweep.unconfirmed.cursor_past_eof, 0);
        assert_eq!(sweep.probe_ids(), [thread]);

        fs::write(&rollout, healthy).unwrap();
        history
            .execute(
                "UPDATE thread_history_projection_state
                 SET next_rollout_byte_offset = 100 WHERE thread_id = ?1",
                [thread],
            )
            .unwrap();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert_eq!(scan.unconfirmed_heads.len(), 1);
        assert_eq!(sweep.unconfirmed.cursor_inside_record, 1);
        assert_eq!(sweep.unconfirmed.cursor_past_eof, 0);

        history
            .execute(
                "UPDATE thread_history_projection_state
                 SET next_rollout_byte_offset = 102 WHERE thread_id = ?1",
                [thread],
            )
            .unwrap();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert_eq!(scan.unconfirmed_heads.len(), 1);
        assert_eq!(sweep.unconfirmed.cursor_inside_record, 0);
        assert_eq!(sweep.unconfirmed.cursor_past_eof, 1);
        assert_eq!(sweep.probe_ids(), [thread]);

        history
            .execute(
                "INSERT INTO thread_turns (thread_id, turn_id, rollout_ordinal, status)
             VALUES (?1, '019c0000-0001-7000-8000-000000000023', 5, 'inProgress')",
                [thread],
            )
            .unwrap();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert!(scan.unconfirmed_heads.is_empty());
        assert_eq!(sweep.unconfirmed.cursor_past_eof, 0);
        assert!(sweep.probe_ids().is_empty());
    }

    #[test]
    fn saved_recovery_probes_are_bounded_rotating_and_scoped_to_a_fresh_sweep() {
        let root = Path::new("fixture");
        for size in [1, 16, 17, 4097] {
            let mut inventory = SavedInventory {
                root: root.to_owned(),
                state_path: root.join(CODEX_STATE_DB_FILENAME),
                last_poll: std::time::Instant::now(),
                sweep: SavedInterruptedSweep::default(),
            };
            let ids: Vec<_> = (1..=size).rev().map(uuid::Uuid::from_u128).collect();
            for &thread_id in &ids {
                let head = SavedThreadHead {
                    thread_id,
                    turn_id: uuid::Uuid::from_u128(thread_id.as_u128() + size),
                };
                inventory
                    .sweep
                    .points
                    .insert(thread_id, SavedInterruptedPoint::ErrorProbe(head));
            }
            assert!(inventory.probes(Path::new("other")).is_empty());
            let mut expected = ids.iter().cycle();
            for _ in 0..(ids.len() / 16 + 3) {
                let probes = inventory.probes(root);
                assert_eq!(probes.len(), ids.len().min(16));
                for probe in probes {
                    assert_eq!(probe.thread_id, *expected.next().unwrap());
                    assert_eq!(probe.turn_id.as_u128(), probe.thread_id.as_u128() + size);
                }
            }
            inventory.last_poll -= SAVED_SWEEP_MAX_AGE + std::time::Duration::from_secs(1);
            assert!(inventory.probes(root).is_empty());
        }
    }

    #[test]
    fn saved_interrupted_sweep_advances_past_both_limits_and_retires_stale_heads() {
        let temp = tempdir().unwrap();
        let count = SAVED_INTERRUPTION_SCAN_LIMIT + SAVED_INTERRUPTION_RESULT_LIMIT + 1;
        let ids: Vec<_> = (1..=count)
            .map(|index| {
                (
                    format!("019c0000-0000-7000-8000-{index:012x}"),
                    format!("019c0000-0001-7000-8000-{index:012x}"),
                )
            })
            .collect();
        let fixture: Vec<_> = ids
            .iter()
            .map(|(thread, turn)| {
                (
                    thread.as_str(),
                    turn.as_str(),
                    "appServer",
                    "user",
                    10,
                    100,
                    11,
                )
            })
            .collect();
        let (state, history) = interrupted_projection_fixture(temp.path(), &fixture);
        history.execute(
            "UPDATE thread_turns SET status='completed' WHERE thread_id >= ?1 AND thread_id < ?2",
            [&ids[SAVED_INTERRUPTION_RESULT_LIMIT + 1].0, &ids[count - 2].0],
        ).unwrap();
        let mut sweep = SavedInterruptedSweep::default();
        let poll = |sweep: &mut SavedInterruptedSweep| {
            sweep.read_page(temp.path(), &state, &history).unwrap()
        };
        let first = poll(&mut sweep);
        assert_eq!(first.heads.len(), 2);
        assert_eq!(
            sweep.probe_ids(),
            [ids[count - 1].0.as_str(), ids[count - 2].0.as_str()]
        );
        assert!(first.in_progress);
        assert_eq!(
            sweep.before.as_deref(),
            Some(ids[SAVED_INTERRUPTION_RESULT_LIMIT + 1].0.as_str())
        );
        let second = poll(&mut sweep);
        assert_eq!(second.heads.len(), 2 + SAVED_INTERRUPTION_RESULT_LIMIT);
        assert!(second.heads.starts_with(&first.heads));
        assert!(second.in_progress);
        let last = poll(&mut sweep);
        assert!(!last.in_progress);
        assert_eq!(last.heads.len(), 3 + SAVED_INTERRUPTION_RESULT_LIMIT);
        assert!(last.heads.starts_with(&second.heads));
        assert_eq!(last.heads.last().unwrap().thread_id.to_string(), ids[0].0);

        // A repeat scan must not make previously verified chats blink out
        // while the next pages are being checked.
        for in_progress in [true, true, false] {
            let repeated = poll(&mut sweep);
            assert_eq!(repeated.in_progress, in_progress);
            assert_eq!(repeated.heads, last.heads);
        }

        state
            .execute("DELETE FROM threads WHERE id = ?1", [&ids[count - 1].0])
            .unwrap();
        state
            .execute(
                "UPDATE threads SET archived = 1 WHERE id = ?1",
                [&ids[count - 2].0],
            )
            .unwrap();
        history
            .execute(
                "UPDATE thread_turns SET status='completed' WHERE thread_id = ?1",
                [&ids[0].0],
            )
            .unwrap();
        let next = poll(&mut sweep);
        assert!(next.in_progress);
        assert_eq!(next.heads.len(), SAVED_INTERRUPTION_RESULT_LIMIT + 1);
        assert_eq!(next.heads, last.heads[2..]);
        assert_eq!(sweep.probe_ids()[0], ids[SAVED_INTERRUPTION_RESULT_LIMIT].0);
        let done = poll(&mut sweep);
        assert!(!done.in_progress);
        assert_eq!(done.heads.len(), SAVED_INTERRUPTION_RESULT_LIMIT);
        assert_eq!(done.heads, last.heads[2..last.heads.len() - 1]);
        assert_eq!(done.heads.last().unwrap().thread_id.to_string(), ids[1].0);
    }

    #[test]
    fn saved_interrupted_reader_skips_active_stale_and_worker_rows() {
        let temp = tempdir().unwrap();
        let main = "019c0000-0000-7000-8000-000000000011";
        let active = "019c0000-0000-7000-8000-000000000012";
        let worker = "019c0000-0000-7000-8000-000000000013";
        let main_turn = "019c0000-0001-7000-8000-000000000011";
        let active_turn = "019c0000-0001-7000-8000-000000000012";
        let worker_turn = "019c0000-0001-7000-8000-000000000013";
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[
                (main, main_turn, "cli", "user", 4, 100, 5),
                (active, active_turn, "cli", "user", 4, 100, 5),
                (
                    worker,
                    worker_turn,
                    "{\"subagent\":true}",
                    "subagent",
                    4,
                    100,
                    5,
                ),
            ],
        );
        history
            .execute(
                "UPDATE thread_turns SET status='inProgress' WHERE thread_id=?1",
                [active],
            )
            .unwrap();
        let mut sweep = SavedInterruptedSweep::default();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert_eq!(scan.heads.len(), 1);
        assert_eq!(scan.heads[0].thread_id.to_string(), main);
        assert_eq!(sweep.probe_ids(), [main]);
        history
            .execute("UPDATE thread_turns SET error_json='{}'", [])
            .unwrap();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert_eq!(sweep.probe_ids(), [main]);
    }

    #[test]
    fn saved_interrupted_reader_requires_the_latest_turn_to_be_error_free() {
        let temp = tempdir().unwrap();
        let thread = "019c0000-0000-7000-8000-000000000031";
        let first_turn = "019c0000-0001-7000-8000-000000000031";
        let latest_turn = "019c0000-0001-7000-8000-000000000032";
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[(thread, first_turn, "cli", "user", 4, 100, 5)],
        );
        let thread_id = uuid::Uuid::parse_str(thread).unwrap();
        let read_point =
            || read_saved_interrupted_point(temp.path(), &state, &history, thread_id).unwrap();
        let mut sweep = SavedInterruptedSweep::default();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert_eq!(scan.heads.len(), 1);
        assert_eq!(scan.heads[0].turn_id.to_string(), first_turn);

        history
            .execute(
                "INSERT INTO thread_turns
                 (thread_id, turn_id, rollout_ordinal, status, error_json, completed_at,
                  rollout_end_ordinal, rollout_end_byte_offset)
                 VALUES (?1, ?2, 5, 'interrupted', ?3, 2, 5, 101)",
                [thread, latest_turn, r#"{"message":"fixture error"}"#],
            )
            .unwrap();
        history
            .execute(
                "UPDATE thread_history_projection_state SET next_rollout_ordinal = 6
                 WHERE thread_id = ?1",
                [thread],
            )
            .unwrap();
        assert!(matches!(read_point(), SavedInterruptedPoint::ErrorProbe(_)));
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert!(scan.unconfirmed_heads.is_empty());
        assert_eq!(
            sweep.probes(),
            [SavedThreadHead {
                thread_id,
                turn_id: uuid::Uuid::parse_str(latest_turn).unwrap(),
            }]
        );

        history
            .execute(
                "UPDATE thread_turns SET error_json = ?1 WHERE turn_id = ?2",
                [" \tnull\r\n", latest_turn],
            )
            .unwrap();
        let SavedInterruptedPoint::Confirmed(head) = read_point() else {
            panic!("expected a confirmed interruption for a JSON null error");
        };
        assert_eq!(head.turn_id.to_string(), latest_turn);
        assert_eq!(
            sweep
                .read_page(temp.path(), &state, &history)
                .unwrap()
                .heads,
            vec![head]
        );
    }

    #[test]
    fn saved_recovery_probes_require_the_latest_owned_failed_turn_with_an_error() {
        let temp = tempdir().unwrap();
        let thread = THREAD_ID;
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[(thread, OTHER_THREAD_ID, "cli", "user", 4, 100, 5)],
        );
        let mut sweep = SavedInterruptedSweep::default();
        let mut probes = || {
            let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
            assert!(scan.heads.is_empty());
            assert!(scan.unconfirmed_heads.is_empty());
            sweep.probe_ids()
        };
        history
            .execute("UPDATE thread_turns SET status='failed'", [])
            .unwrap();
        assert!(probes().is_empty());
        history
            .execute("UPDATE thread_turns SET error_json='{}'", [])
            .unwrap();
        assert_eq!(probes(), [thread]);
        let path = temp
            .path()
            .join("sessions")
            .join(format!("rollout-{thread}.jsonl"));
        let healthy = fs::read(&path).unwrap();
        fs::write(&path, session_meta(OTHER_THREAD_ID)).unwrap();
        assert!(probes().is_empty());
        fs::write(&path, healthy).unwrap();
        assert_eq!(probes(), [thread]);
        history
            .execute(
                "INSERT INTO thread_turns (thread_id, turn_id, rollout_ordinal, status)
                 VALUES (?1, ?2, 5, 'completed')",
                [thread, "019c0000-0001-7000-8000-000000000033"],
            )
            .unwrap();
        assert!(probes().is_empty());
    }

    #[test]
    fn saved_interrupted_reader_marks_lagging_or_missing_projection_as_unconfirmed() {
        let temp = tempdir().unwrap();
        let thread = "019c0000-0000-7000-8000-000000000021";
        let turn = "019c0000-0001-7000-8000-000000000021";
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[(thread, turn, "cli", "user", 4, 100, 5)],
        );
        history
            .execute(
                "UPDATE thread_history_projection_state
                 SET next_rollout_ordinal=5, next_rollout_byte_offset=99
                 WHERE thread_id=?1",
                [thread],
            )
            .unwrap();
        let mut sweep = SavedInterruptedSweep::default();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        let thread_id = uuid::Uuid::parse_str(thread).unwrap();
        let head = SavedThreadHead {
            thread_id,
            turn_id: uuid::Uuid::parse_str(turn).unwrap(),
        };
        assert_eq!(scan.unconfirmed_heads, [head]);
        assert!(matches!(
            read_saved_interrupted_point(temp.path(), &state, &history, thread_id,).unwrap(),
            SavedInterruptedPoint::Unconfirmed(_, UnconfirmedReason::LaggingCursor)
        ));
        assert_eq!(sweep.unconfirmed.lagging_cursor, 1);
        assert_eq!(sweep.probes(), [head]);

        history
            .execute(
                "DELETE FROM thread_history_projection_state WHERE thread_id=?1",
                [thread],
            )
            .unwrap();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert!(scan.heads.is_empty());
        assert_eq!(scan.unconfirmed_heads, [head]);
        assert_eq!(sweep.unconfirmed.lagging_cursor, 0);
        assert_eq!(sweep.unconfirmed.missing_cursor, 1);
        assert_eq!(sweep.probe_ids(), [thread]);

        history
            .execute(
                "INSERT INTO thread_history_projection_state
                 (thread_id, next_rollout_ordinal, next_rollout_byte_offset)
                 VALUES (?1, 5, 101)",
                [thread],
            )
            .unwrap();
        let scan = sweep.read_page(temp.path(), &state, &history).unwrap();
        assert_eq!(scan.heads.len(), 1);
        assert!(scan.unconfirmed_heads.is_empty());
        assert_eq!(sweep.unconfirmed.missing_cursor, 0);
        assert_eq!(sweep.probe_ids(), [thread]);
    }

    #[test]
    fn saved_interrupted_reader_rejects_rollouts_outside_the_sessions_root() {
        let temp = tempdir().unwrap();
        let thread = "019c0000-0000-7000-8000-000000000031";
        let turn = "019c0000-0001-7000-8000-000000000031";
        let (state, history) = interrupted_projection_fixture(
            temp.path(),
            &[(thread, turn, "cli", "user", 4, 100, 5)],
        );
        let outside = temp.path().join("rollout-outside.jsonl");
        fs::write(&outside, vec![b'x'; 101]).unwrap();
        state
            .execute(
                "UPDATE threads SET rollout_path=?1 WHERE id=?2",
                rusqlite::params![outside.to_str().unwrap(), thread],
            )
            .unwrap();

        history
            .execute(
                "DELETE FROM thread_history_projection_state WHERE thread_id=?1",
                [thread],
            )
            .unwrap();
        let scan = SavedInterruptedSweep::default()
            .read_page(temp.path(), &state, &history)
            .unwrap();
        assert!(scan.heads.is_empty());
        assert!(scan.unconfirmed_heads.is_empty());
    }
}
