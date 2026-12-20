use futures::future::join_all;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};
use uuid::Uuid;

use crate::codex_desktop::{
    codex_renderer_compatibility_probe_script, collect_native_usage_limit_candidates,
    deactivate_codex_model_picker, detect_running_codex_main_process_for_guardian,
    discover_codex_page_targets, inspect_codex_renderer_compatibility,
    launch_codex_with_debug_port, load_cc_switch_model_catalog_projection_outcome,
    resolve_codex_executable, try_inject_on_guardian_targets, CdpTarget, CodexCdpDiscovery,
    CodexComposerEffortOptions, CodexModelCatalogLoadOutcome, CodexModelPickerDiagnosticsCounts,
    CodexModelPickerReadiness, CodexRendererCompatibilityObservation, NativeUsageLimitPeerHead,
    NativeUsageLimitSnapshot, DEFAULT_CODEX_DEBUG_PORT,
};
use crate::proxy::codex_turn_recovery::{
    clear_native_usage_limit_candidates, proxy_recovery_scan_turns,
    record_native_usage_limit_scan_result, ProxyUsageLimitTurn, UnreadyUsageLimitTurn,
};

const GUARDIAN_CHECK_INTERVAL: Duration = Duration::from_secs(3);
const GUARDIAN_IDLE_MAX_INTERVAL: Duration = Duration::from_secs(12);
const GUARDIAN_LAUNCH_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const GUARDIAN_LAUNCH_CHECK_WINDOW: Duration = Duration::from_secs(15);
// Native usage-limit scans enumerate every loaded thread. Keep renderer and
// picker verification at the normal cadence, but bound this heavier observer
// to one scan per three guardian cycles unless its source set changes.
const NATIVE_USAGE_SCAN_INTERVAL: Duration = Duration::from_secs(9);
// A refresh may queue behind a running cycle before probing the renderer.
const NATIVE_USAGE_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardianCycleState {
    DesktopMissing,
    DesktopLaunched,
    VerifiedRendererUnavailable,
    WaitingForRenderer,
    WatchingRenderer,
}

#[derive(Default)]
struct GuardianCadence {
    previous: Option<(GuardianCycleState, Duration)>,
    launch_check_until: Option<Instant>,
}

impl GuardianCadence {
    fn after_cycle(
        &mut self,
        state: GuardianCycleState,
        management: PickerManagement,
        now: Instant,
    ) -> Duration {
        if state == GuardianCycleState::WatchingRenderer || management != PickerManagement::Manage {
            self.launch_check_until = None;
        } else if state == GuardianCycleState::DesktopLaunched {
            self.launch_check_until = Some(now + GUARDIAN_LAUNCH_CHECK_WINDOW);
        }
        if self.launch_check_until.is_some_and(|until| now < until) {
            // A launch and its follow-up probes share one guardian loop. Keep
            // the startup cadence bounded even if CDP never becomes available.
            self.previous = None;
            return GUARDIAN_LAUNCH_CHECK_INTERVAL;
        }
        self.launch_check_until = None;

        // Keep live renderer verification at full cadence. Only consecutive
        // equivalent idle checks back off the native process/listener probes.
        let delay = match (state, self.previous) {
            (_, Some((previous, delay)))
                if state != GuardianCycleState::WatchingRenderer && state == previous =>
            {
                (delay * 2).min(GUARDIAN_IDLE_MAX_INTERVAL)
            }
            _ => GUARDIAN_CHECK_INTERVAL,
        };
        self.previous = Some((state, delay));
        delay
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CodexDesktopConnectionState {
    Closed,
    Connecting,
    Connected,
    Unconfirmed,
    NoListener,
}

impl CodexDesktopConnectionState {
    pub(crate) fn from_discovery(
        has_renderer: bool,
        pending_port: Option<u16>,
        complete: bool,
    ) -> Self {
        if has_renderer {
            Self::Connected
        } else if pending_port.is_some() {
            Self::Connecting
        } else if complete {
            Self::NoListener
        } else {
            Self::Unconfirmed
        }
    }
}

/// 守护上报给前端的即时状态。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexGuardianStatus {
    pub active: bool,
    pub codex_running: bool,
    pub cdp_available: bool,
    pub desktop_connection_state: CodexDesktopConnectionState,
    pub injected_target_count: usize,
    pub injected: bool,
    pub picker_ready_target_count: usize,
    pub picker_status: CodexModelPickerReadiness,
    pub picker_diagnostics: Option<CodexModelPickerDiagnosticsCounts>,
    pub composer_effort_options: Option<CodexComposerEffortOptions>,
    pub picker_verification_issues: Vec<String>,
    pub last_event: String,
    pub message: String,
}

/// 守护内部持有的可变更状态。
struct GuardianInner {
    injected_target_urls: Vec<String>,
    injected_catalog_fingerprint: Option<String>,
    inject_generation: u64,
    last_picker_readiness_signature: Option<String>,
    native_usage_scan: NativeUsageScanCadence,
}

#[derive(Default)]
struct NativeUsageScanCadence {
    next_due_at: Option<Instant>,
    source_signature: Vec<String>,
    source_enumeration_complete: bool,
    shared_scan_id: Option<Uuid>,
    expedited_incomplete: bool,
    source_set_shrank: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum NativeUsageScan {
    Skip,
    Scan,
    Clear,
    Incomplete,
}

impl NativeUsageScanCadence {
    fn next_scan(
        &mut self,
        sources: &[&str],
        source_enumeration_complete: bool,
        force: bool,
        now: Instant,
    ) -> NativeUsageScan {
        if sources.is_empty() {
            if !source_enumeration_complete {
                // No known source could be verified this cycle. Withdraw
                // coverage without discarding the source identity or scan id,
                // then re-arm discovery for a returning source.
                self.rearm_after_transient_loss();
                return if force || !self.source_signature.is_empty() {
                    NativeUsageScan::Incomplete
                } else {
                    NativeUsageScan::Skip
                };
            }
            if self.source_signature.is_empty() && !force {
                return NativeUsageScan::Skip;
            }
            // Losing every verified destination invalidates its native proof.
            // A failed read from a still verified destination remains partial.
            self.reset();
            return NativeUsageScan::Clear;
        }
        if self.source_enumeration_complete != source_enumeration_complete {
            // Listener coverage can change while the same renderer stays open.
            self.source_enumeration_complete = source_enumeration_complete;
            self.expedite();
        } else if force {
            self.next_due_at = None;
        }
        if self.should_scan(sources, now) {
            self.shared_scan_id.get_or_insert_with(Uuid::new_v4);
            NativeUsageScan::Scan
        } else {
            NativeUsageScan::Skip
        }
    }

    fn should_scan(&mut self, sources: &[&str], now: Instant) -> bool {
        let mut signature = sources
            .iter()
            .map(|source| (*source).to_string())
            .collect::<Vec<_>>();
        signature.sort_unstable();
        self.source_set_shrank = !self.source_signature.is_empty()
            && self
                .source_signature
                .iter()
                .any(|source| signature.binary_search(source).is_err());
        let source_changed = self.source_signature != signature;
        let due = self
            .next_due_at
            .is_none_or(|next_due_at| now >= next_due_at);
        if source_changed || due {
            if source_changed {
                self.shared_scan_id = None;
                self.expedited_incomplete = false;
            }
            self.source_signature = signature;
            self.next_due_at = Some(now + NATIVE_USAGE_SCAN_INTERVAL);
            true
        } else {
            false
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
    }

    fn expedite(&mut self) {
        self.next_due_at = None;
        self.expedited_incomplete = false;
    }

    fn rearm_after_transient_loss(&mut self) {
        if !self.source_signature.is_empty() {
            self.expedite();
        }
    }

    fn finish_scan(&mut self, complete: bool) {
        if complete {
            self.expedited_incomplete = false;
        } else if !self.expedited_incomplete {
            self.expedited_incomplete = true;
            self.next_due_at = None;
        }
    }

    fn finish_source_scan(
        &mut self,
        snapshots: Vec<Option<NativeUsageLimitSnapshot>>,
        source_enumeration_complete: bool,
    ) -> Option<NativeUsageLimitSnapshot> {
        let renderer_in_progress = snapshots
            .iter()
            .flatten()
            .any(|snapshot| snapshot.scan_in_progress);
        let combined = combine_native_usage_limit_snapshots(
            snapshots,
            source_enumeration_complete,
            !self.source_set_shrank,
        );
        if combined
            .as_ref()
            .is_some_and(|snapshot| snapshot.scan_in_progress)
        {
            // Pick up pending work at the next regular guardian tick.
            self.expedite();
        } else {
            // Keep pending renderer work while unavailable peers back off.
            if !renderer_in_progress {
                self.shared_scan_id = None;
            }
            // Incomplete scans get one expedited retry before returning to
            // the normal native scan interval.
            self.finish_scan(combined.as_ref().is_some_and(|snapshot| snapshot.complete));
        }
        combined
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickerManagement {
    Observe,
    Manage,
    ReleaseRestoredPicker,
}

/// 守护的外部句柄；丢弃后守护自动停止。
pub(crate) struct GuardianHandle {
    shutdown_tx: watch::Sender<bool>,
    picker_management: watch::Sender<PickerManagement>,
    picker_repair: watch::Sender<bool>,
    native_usage_refresh: watch::Sender<Option<NativeUsageRefresh>>,
    pub(crate) status: Arc<Mutex<CodexGuardianStatus>>,
}

type NativeUsageRefreshResult = Result<(), NativeUsageRefreshError>;
type NativeUsageRefresh = watch::Sender<Option<NativeUsageRefreshResult>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NativeUsageRefreshError {
    ScanTimedOut,
    ObserverStopped,
    ObserverUnavailable,
    DesktopNotRunning,
    DesktopNotLinked,
    DesktopConnecting,
}

fn take_native_usage_refresh(
    pending: &watch::Sender<Option<NativeUsageRefresh>>,
) -> Option<NativeUsageRefresh> {
    let mut refresh = None;
    pending.send_if_modified(|state| {
        refresh = state.take();
        refresh.is_some()
    });
    refresh
}

fn take_picker_repair_request(pending: &watch::Sender<bool>) -> bool {
    pending.send_if_modified(std::mem::take)
}

async fn wait_for_native_usage_refresh(
    mut refresh: watch::Receiver<Option<NativeUsageRefreshResult>>,
    mut shutdown: watch::Receiver<bool>,
) -> NativeUsageRefreshResult {
    if *shutdown.borrow() {
        return Err(NativeUsageRefreshError::ObserverStopped);
    }
    let completion = async {
        let result = refresh
            .wait_for(Option::is_some)
            .await
            .map_err(|_| NativeUsageRefreshError::ObserverStopped)?;
        (*result).expect("refresh completed")
    };
    tokio::select! {
        biased;
        _ = shutdown.changed() => Err(NativeUsageRefreshError::ObserverStopped),
        result = tokio::time::timeout(NATIVE_USAGE_REFRESH_TIMEOUT, completion) => {
            result.map_err(|_| NativeUsageRefreshError::ScanTimedOut)?
        }
    }
}

/// 启动 Codex 桌面模型菜单生命周期守护。
///
/// 守护不会静默终止正在工作的 Codex。
/// 在检测到新 renderer target、目录变化或 renderer 重载时幂等重新注入；
/// 若 CDP 不可用则记录原因并等待。
pub(crate) fn start_codex_guardian(manage_model_picker: bool) -> GuardianHandle {
    let (handle, shutdown_rx) = GuardianHandle::new(manage_model_picker);
    let native_usage_refresh = handle.native_usage_refresh.clone();
    let inner = Arc::new(Mutex::new(GuardianInner {
        injected_target_urls: Vec::new(),
        injected_catalog_fingerprint: None,
        inject_generation: 0,
        last_picker_readiness_signature: None,
        native_usage_scan: NativeUsageScanCadence::default(),
    }));

    let status = handle.status.clone();
    let management = handle.picker_management.clone();
    let picker_repair = handle.picker_repair.clone();
    tauri::async_runtime::spawn(async move {
        guardian_loop(
            status,
            inner,
            shutdown_rx,
            management,
            picker_repair,
            native_usage_refresh,
        )
        .await;
    });

    handle
}

impl GuardianHandle {
    fn new(manage_model_picker: bool) -> (Self, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let status = Arc::new(Mutex::new(CodexGuardianStatus {
            active: true,
            codex_running: false,
            cdp_available: false,
            desktop_connection_state: CodexDesktopConnectionState::Unconfirmed,
            injected_target_count: 0,
            injected: false,
            picker_ready_target_count: 0,
            picker_status: CodexModelPickerReadiness::Unverified,
            picker_diagnostics: None,
            composer_effort_options: None,
            picker_verification_issues: Vec::new(),
            last_event: "守护已启动".into(),
            message: "守护已启动，等待 Codex Desktop...".into(),
        }));
        (
            Self {
                shutdown_tx,
                picker_management: watch::Sender::new(if manage_model_picker {
                    PickerManagement::Manage
                } else {
                    PickerManagement::Observe
                }),
                picker_repair: watch::Sender::new(false),
                native_usage_refresh: watch::Sender::new(None),
                status,
            },
            shutdown_rx,
        )
    }

    #[cfg(test)]
    pub(crate) fn for_test(manage_model_picker: bool) -> Self {
        Self::new(manage_model_picker).0
    }

    #[cfg(test)]
    pub(crate) fn manages_model_picker(&self) -> bool {
        *self.picker_management.borrow() == PickerManagement::Manage
    }

    pub(crate) fn set_model_picker_management(&self, enabled: bool) {
        self.picker_management.send_modify(|mode| {
            if enabled {
                *mode = PickerManagement::Manage;
            } else if *mode == PickerManagement::Manage {
                *mode = PickerManagement::ReleaseRestoredPicker;
            }
        });
        if !enabled {
            take_picker_repair_request(&self.picker_repair);
        }
    }

    pub(crate) fn request_model_picker_repair(&self) {
        if *self.picker_management.borrow() == PickerManagement::Manage {
            self.picker_repair.send_if_modified(|pending| {
                let changed = !*pending;
                *pending = true;
                changed
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pending_model_picker_repair(&self) -> bool {
        *self.picker_repair.borrow()
    }

    pub(crate) fn request_native_usage_scan(
        &self,
    ) -> impl Future<Output = Result<(), NativeUsageRefreshError>> + Send + 'static {
        let mut receiver = None;
        self.native_usage_refresh.send_if_modified(|pending| {
            let is_new = pending.is_none();
            let refresh = pending.get_or_insert_with(|| watch::Sender::new(None));
            receiver = Some(refresh.subscribe());
            is_new
        });
        wait_for_native_usage_refresh(
            receiver.expect("refresh subscribed"),
            self.shutdown_tx.subscribe(),
        )
    }

    pub(crate) fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        clear_native_usage_limit_candidates();
    }
}

async fn guardian_loop(
    status: Arc<Mutex<CodexGuardianStatus>>,
    inner: Arc<Mutex<GuardianInner>>,
    mut shutdown: watch::Receiver<bool>,
    picker_management: watch::Sender<PickerManagement>,
    picker_repair: watch::Sender<bool>,
    native_usage_refresh: watch::Sender<Option<NativeUsageRefresh>>,
) {
    let mut cadence = GuardianCadence::default();
    let mut refresh_requests = native_usage_refresh.subscribe();
    let mut picker_repairs = picker_repair.subscribe();
    while !*shutdown.borrow() {
        let state = run_guardian_cycle(
            &status,
            &inner,
            &shutdown,
            &picker_management,
            &picker_repair,
            &native_usage_refresh,
        )
        .await;
        let delay = cadence.after_cycle(state, *picker_management.borrow(), Instant::now());

        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = refresh_requests.wait_for(Option::is_some) => {},
            _ = picker_repairs.wait_for(|pending| *pending) => {},
            _ = shutdown.changed() => break,
        }
    }

    let mut s = status.lock().await;
    s.active = false;
    s.desktop_connection_state = CodexDesktopConnectionState::Unconfirmed;
    s.picker_ready_target_count = 0;
    s.picker_status = CodexModelPickerReadiness::Unverified;
    s.picker_diagnostics = None;
    s.composer_effort_options = None;
    s.picker_verification_issues.clear();
    s.last_event = "守护已停止".into();
    s.message = "守护已停止".into();
}

struct GuardianTargetDestinations<'a> {
    websocket_urls: Vec<&'a str>,
    native_usage_enumeration_complete: bool,
}

/// Re-add `max` to Codex's hidden effort list when the live config lost it.
/// Only writes when the list is incomplete, so idle cycles stay read-only.
fn repair_codex_desktop_reasoning_efforts() {
    let live = match crate::codex_config::read_codex_config_text() {
        Ok(text) => text,
        Err(error) => {
            log::debug!("[Codex] Skipped desktop.enabled-reasoning-efforts check: {error}");
            return;
        }
    };
    if crate::codex_config::codex_desktop_reasoning_efforts_complete(&live) {
        return;
    }
    match crate::codex_config::reconcile_codex_live_config_atomic(
        crate::codex_config::ensure_codex_desktop_reasoning_efforts,
    ) {
        Ok(_) => log::info!(
            "[Codex] Repaired desktop.enabled-reasoning-efforts so managed Max efforts stay visible"
        ),
        Err(error) => {
            log::warn!("[Codex] Could not repair desktop.enabled-reasoning-efforts: {error}")
        }
    }
}

fn collect_guardian_target_destinations(
    verified_pages: &[CdpTarget],
) -> GuardianTargetDestinations<'_> {
    let mut websocket_urls = Vec::new();
    let mut native_usage_enumeration_complete = true;
    let mut seen_websocket_urls = HashSet::new();
    for page in verified_pages {
        let Some(websocket_url) = page.web_socket_debugger_url.as_deref() else {
            native_usage_enumeration_complete = false;
            continue;
        };
        // Different verified listeners can report the same target ID. Observe
        // each distinct WebSocket destination once, even across debug ports.
        if seen_websocket_urls.insert(websocket_url) {
            websocket_urls.push(websocket_url);
        }
    }
    GuardianTargetDestinations {
        websocket_urls,
        native_usage_enumeration_complete,
    }
}

fn publish_native_usage_limit_candidates(
    shutdown: &watch::Receiver<bool>,
    scan: Result<NativeUsageLimitSnapshot, NativeUsageRefreshError>,
    refresh: Option<&NativeUsageRefresh>,
) {
    // Serialize publication and acknowledgement with shutdown. A stopped
    // observer cannot replace the cleared snapshot or acknowledge a refresh.
    let stopped = shutdown.borrow();
    if !*stopped {
        let result = scan.as_ref().map(|_| ()).map_err(|error| *error);
        record_native_usage_limit_scan_result(scan);
        if let Some(refresh) = refresh {
            refresh.send_replace(Some(result));
        }
    }
}

async fn scan_native_usage_limit_sources(
    inner: &Arc<Mutex<GuardianInner>>,
    shutdown: &watch::Receiver<bool>,
    sources: &[&str],
    source_enumeration_complete: bool,
    desktop_connection_state: CodexDesktopConnectionState,
    force: bool,
    refresh: Option<&NativeUsageRefresh>,
) {
    let (scan, shared_scan_id) = {
        let mut guard = inner.lock().await;
        let scan = guard.native_usage_scan.next_scan(
            sources,
            source_enumeration_complete,
            force || refresh.is_some(),
            Instant::now(),
        );
        (scan, guard.native_usage_scan.shared_scan_id)
    };
    let result = match scan {
        NativeUsageScan::Skip if !sources.is_empty() => return,
        NativeUsageScan::Skip | NativeUsageScan::Clear | NativeUsageScan::Incomplete => {
            // An empty inventory can diagnose the connection without scanning
            // renderer sessions. Use the same result for polling and refresh.
            Err(match desktop_connection_state {
                CodexDesktopConnectionState::Connecting => {
                    NativeUsageRefreshError::DesktopConnecting
                }
                CodexDesktopConnectionState::NoListener => {
                    NativeUsageRefreshError::DesktopNotLinked
                }
                _ => NativeUsageRefreshError::ObserverUnavailable,
            })
        }
        NativeUsageScan::Scan => {
            let proxy_turns_json = serde_json::to_string(&proxy_recovery_scan_turns())
                .expect("serializing proxy recovery scan tickets cannot fail");
            // Every renderer gets the same discovery hints. Only its own
            // verified thread reads can produce recovery evidence.
            let saved_probes_json =
                serde_json::to_string(&crate::codex_state_db::saved_recovery_probes())
                    .expect("serializing saved thread heads cannot fail");
            let authorize = |_| !*shutdown.borrow();
            let snapshots = join_all(sources.iter().copied().map(|source| {
                collect_native_usage_limit_candidates(
                    source,
                    &proxy_turns_json,
                    shared_scan_id,
                    sources.len() > 1,
                    &saved_probes_json,
                    &authorize,
                )
            }))
            .await;
            let mut guard = inner.lock().await;
            guard
                .native_usage_scan
                .finish_source_scan(snapshots, source_enumeration_complete)
                .ok_or(NativeUsageRefreshError::ObserverUnavailable)
        }
    };
    publish_native_usage_limit_candidates(shutdown, result, refresh);
}

fn combine_native_usage_limit_snapshots(
    mut snapshots: Vec<Option<NativeUsageLimitSnapshot>>,
    source_enumeration_complete: bool,
    source_set_complete: bool,
) -> Option<NativeUsageLimitSnapshot> {
    let complete = source_enumeration_complete
        && source_set_complete
        && snapshots
            .iter()
            .all(|snapshot| snapshot.as_ref().is_some_and(|snapshot| snapshot.complete));
    let all_sources_progressing = snapshots.iter().all(|snapshot| {
        snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.complete || snapshot.scan_in_progress)
    });
    let completed_proxy_turns = if complete {
        agreed_completed_proxy_turns(&snapshots)
    } else {
        Vec::new()
    };
    let (peer_vetoes, current_thread_heads) =
        withhold_candidates_with_dissenting_heads(&mut snapshots);
    // A fresh completed head vetoes the exact ticket now, even if other
    // renderers still report a failure or could not complete their scans.
    // Only all-source agreement above can retire the ticket durably.
    let blocked_proxy_turns = {
        let mut seen = HashSet::new();
        snapshots
            .iter()
            .flatten()
            .flat_map(|snapshot| {
                snapshot
                    .completed_proxy_turns
                    .iter()
                    .chain(&snapshot.blocked_proxy_turns)
            })
            .filter(|&turn| seen.insert(proxy_turn_key(turn)))
            .cloned()
            .collect()
    };
    let mut snapshots = snapshots.into_iter().flatten();
    let mut combined = snapshots.next()?;
    combined.complete = complete;
    // Keep verified peer heads in the projection. A partial scan can use a
    // fresh head to fence a cached Rust receipt even when that thread emitted
    // no candidate in this pass.
    combined.current_thread_heads = current_thread_heads;
    combined.blocked_proxy_turns = blocked_proxy_turns;
    combined.completed_proxy_turns.clear();
    combined.unlisted_proxy_turns.clear();
    for snapshot in snapshots {
        combined.candidates.extend(snapshot.candidates);
        combined
            .main_chat_proxy_turns
            .extend(snapshot.main_chat_proxy_turns);
        combined.unready_turns.extend(snapshot.unready_turns);
        combined
            .interrupted_turns
            .extend(snapshot.interrupted_turns);
        combined
            .ready_interrupted_turns
            .extend(snapshot.ready_interrupted_turns);
        combined
            .loadable_interrupted_turns
            .extend(snapshot.loadable_interrupted_turns);
        combined
            .loadable_usage_limit_turns
            .extend(snapshot.loadable_usage_limit_turns);
        combined
            .unloaded_failure_turns
            .extend(snapshot.unloaded_failure_turns);
        combined
            .conflicting_thread_ids
            .extend(snapshot.conflicting_thread_ids);
        combined
            .displaced_saved_interruptions
            .extend(snapshot.displaced_saved_interruptions);
        combined
            .stale_proxy_turns
            .extend(snapshot.stale_proxy_turns);
    }
    combined.stale_proxy_turns.extend(completed_proxy_turns);
    combined.unready_turns.extend(peer_vetoes);
    combined.scan_in_progress =
        !combined.complete && source_enumeration_complete && all_sources_progressing;
    Some(combined)
}

impl NativeUsageLimitPeerHead {
    pub(crate) fn contradicts(&self, turn_id: &str, observed_at_ms: i64) -> bool {
        self.turn.read_at_ms >= observed_at_ms
            && (self.turn.turn_id != turn_id || self.blocks_same_turn)
    }
}

fn withhold_candidates_with_dissenting_heads(
    snapshots: &mut [Option<NativeUsageLimitSnapshot>],
) -> (Vec<UnreadyUsageLimitTurn>, Vec<NativeUsageLimitPeerHead>) {
    let heads_by_source: Vec<_> = snapshots
        .iter_mut()
        .map(|snapshot| {
            snapshot.as_mut().map_or_else(Vec::new, |snapshot| {
                std::mem::take(&mut snapshot.current_thread_heads)
            })
        })
        .collect();
    let mut heads_by_thread = HashMap::<&str, Vec<_>>::new();
    for (source, heads) in heads_by_source.iter().enumerate() {
        for head in heads {
            heads_by_thread
                .entry(head.turn.thread_id.as_str())
                .or_default()
                .push((source, head));
        }
    }
    if heads_by_thread.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut peer_vetoes = Vec::new();
    for (source, snapshot) in snapshots.iter_mut().enumerate() {
        let Some(snapshot) = snapshot else { continue };
        let mut agrees = |thread_id: &str, turn_id: &str, observed_at_ms: i64| {
            let latest_dissent = heads_by_thread.get(thread_id).and_then(|heads| {
                heads
                    .iter()
                    .filter(|(peer, head)| {
                        *peer != source && head.contradicts(turn_id, observed_at_ms)
                    })
                    .map(|(_, head)| head.turn.read_at_ms)
                    .max()
            });
            let Some(read_at_ms) = latest_dissent else {
                return true;
            };
            peer_vetoes.push(UnreadyUsageLimitTurn {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.to_owned(),
                model: None,
                read_at_ms,
            });
            false
        };
        for turns in [
            &mut snapshot.candidates,
            &mut snapshot.main_chat_proxy_turns,
        ] {
            turns.retain(|candidate| {
                let (thread_id, turn_id, observed_at_ms) = candidate.binding();
                agrees(thread_id, turn_id, observed_at_ms)
            });
        }
        for turns in [
            &mut snapshot.interrupted_turns,
            &mut snapshot.ready_interrupted_turns,
            &mut snapshot.unloaded_failure_turns,
        ] {
            turns.retain(|head| agrees(&head.thread_id, &head.turn_id, head.read_at_ms));
        }
        for turns in [
            &mut snapshot.loadable_interrupted_turns,
            &mut snapshot.loadable_usage_limit_turns,
        ] {
            turns.retain(|receipt| {
                agrees(
                    &receipt.turn.thread_id,
                    &receipt.turn.turn_id,
                    receipt.verified_at_ms,
                )
            });
        }
    }
    // A contradicted report cannot hide a different, independently verified
    // candidate. Preserve exact veto receipts when the thread has no survivor.
    if !peer_vetoes.is_empty() {
        let surviving_threads: HashSet<_> = snapshots
            .iter()
            .flatten()
            .flat_map(|snapshot| {
                snapshot
                    .candidates
                    .iter()
                    .chain(&snapshot.main_chat_proxy_turns)
                    .map(|candidate| candidate.thread_id())
                    .chain(
                        snapshot
                            .interrupted_turns
                            .iter()
                            .chain(&snapshot.ready_interrupted_turns)
                            .chain(&snapshot.unloaded_failure_turns)
                            .chain(
                                snapshot
                                    .loadable_interrupted_turns
                                    .iter()
                                    .chain(&snapshot.loadable_usage_limit_turns)
                                    .map(|receipt| &receipt.turn),
                            )
                            .map(|head| head.thread_id.as_str()),
                    )
            })
            .collect();
        peer_vetoes.retain(|turn| !surviving_threads.contains(turn.thread_id.as_str()));
    }
    (peer_vetoes, heads_by_source.into_iter().flatten().collect())
}

fn proxy_turn_key(turn: &ProxyUsageLimitTurn) -> (&str, &str, i64) {
    (&turn.thread_id, &turn.turn_id, turn.observed_at_ms)
}

fn agreed_completed_proxy_turns(
    snapshots: &[Option<NativeUsageLimitSnapshot>],
) -> Vec<ProxyUsageLimitTurn> {
    let mut agreements = HashMap::new();
    for snapshot in snapshots.iter().flatten() {
        for turn in &snapshot.completed_proxy_turns {
            agreements.insert(proxy_turn_key(turn), (turn, 0, None));
        }
    }
    if agreements.is_empty() {
        return Vec::new();
    }

    let mut dissenting_threads = HashSet::new();
    for (source_index, snapshot) in snapshots.iter().enumerate() {
        let Some(snapshot) = snapshot else { continue };
        dissenting_threads.extend(snapshot.conflicting_thread_ids.iter().map(String::as_str));
        dissenting_threads.extend(
            snapshot
                .candidates
                .iter()
                .chain(&snapshot.main_chat_proxy_turns)
                .map(|turn| turn.thread_id()),
        );
        dissenting_threads.extend(
            snapshot
                .unready_turns
                .iter()
                .chain(&snapshot.interrupted_turns)
                .chain(&snapshot.ready_interrupted_turns)
                .chain(&snapshot.unloaded_failure_turns)
                .chain(
                    snapshot
                        .loadable_interrupted_turns
                        .iter()
                        .chain(&snapshot.loadable_usage_limit_turns)
                        .map(|receipt| &receipt.turn),
                )
                .map(|turn| turn.thread_id.as_str()),
        );
        // Exact blockers cannot carry over to another turn or observation.
        for turn in &snapshot.blocked_proxy_turns {
            agreements.remove(&proxy_turn_key(turn));
        }

        for turn in snapshot
            .completed_proxy_turns
            .iter()
            .chain(&snapshot.unlisted_proxy_turns)
        {
            let Some((_, source_count, last_source)) = agreements.get_mut(&proxy_turn_key(turn))
            else {
                continue;
            };
            if last_source.replace(source_index) != Some(source_index) {
                *source_count += 1;
            }
        }
    }

    // A completed head retires the ticket only after every window accounts
    // for it, with no contradictory observation for the same thread.
    agreements
        .into_values()
        .filter(|(turn, source_count, _)| {
            *source_count == snapshots.len()
                && !dissenting_threads.contains(turn.thread_id.as_str())
        })
        .map(|(turn, _, _)| turn.clone())
        .collect()
}

fn finish_restored_picker_release(picker_management: &watch::Sender<PickerManagement>) {
    picker_management.send_modify(|mode| {
        if *mode == PickerManagement::ReleaseRestoredPicker {
            *mode = PickerManagement::Observe;
        }
    });
}

async fn discover_guardian_desktop<D, P>(
    cdp_first: bool,
    discover_targets: impl FnOnce() -> D,
    detect_process: impl Fn() -> P,
) -> Result<(CodexDesktopConnectionState, CodexCdpDiscovery), ()>
where
    D: Future<Output = CodexCdpDiscovery>,
    P: Future<Output = Result<Option<std::path::PathBuf>, ()>>,
{
    use CodexDesktopConnectionState::*;

    // On Unix the process check avoids running separate listener probes on
    // several ports when Desktop is closed.
    if !cdp_first && detect_process().await?.is_none() {
        return Ok((Closed, CodexCdpDiscovery::default()));
    }
    let discovery = discover_targets().await;
    let state = CodexDesktopConnectionState::from_discovery(
        !discovery.pages_by_port.is_empty(),
        discovery.pending_port,
        discovery.complete,
    );
    // Windows discovery already checks the listener's owning process. A
    // verified renderer or pending listener can proceed without another probe.
    if cdp_first && matches!(state, NoListener | Unconfirmed) && detect_process().await?.is_none() {
        return Ok((Closed, discovery));
    }
    Ok((state, discovery))
}

async fn run_guardian_cycle(
    status: &Arc<Mutex<CodexGuardianStatus>>,
    inner: &Arc<Mutex<GuardianInner>>,
    shutdown: &watch::Receiver<bool>,
    picker_management: &watch::Sender<PickerManagement>,
    picker_repair: &watch::Sender<bool>,
    native_usage_refresh: &watch::Sender<Option<NativeUsageRefresh>>,
) -> GuardianCycleState {
    // A request can only be fulfilled by discovery that starts after the click.
    // Callers queued before discovery share that scan's own completion channel.
    let refresh = take_native_usage_refresh(native_usage_refresh);
    let refresh = refresh.as_ref();

    let connection = discover_guardian_desktop(
        cfg!(target_os = "windows"),
        discover_codex_page_targets,
        detect_running_codex_main_process_for_guardian,
    )
    .await;
    let process_query_failed = connection.is_err();
    let (desktop_connection_state, discovery) = connection.unwrap_or((
        CodexDesktopConnectionState::Unconfirmed,
        CodexCdpDiscovery::default(),
    ));
    // This cycle already owns renderer discovery and repair. Any takeover
    // requests queued before discovery finished share that work.
    let picker_repair_requested = take_picker_repair_request(picker_repair);
    let confirmed_missing = desktop_connection_state == CodexDesktopConnectionState::Closed;
    if confirmed_missing || process_query_failed {
        let refresh_error = if confirmed_missing {
            NativeUsageRefreshError::DesktopNotRunning
        } else {
            NativeUsageRefreshError::ObserverUnavailable
        };
        publish_native_usage_limit_candidates(shutdown, Err(refresh_error), refresh);
        if !confirmed_missing {
            // Process discovery failed transiently. Keep the last source
            // identity and shared scan generation, but rearm rediscovery for
            // the next guardian cycle instead of waiting for the old cadence.
            let mut guard = inner.lock().await;
            guard.native_usage_scan.rearm_after_transient_loss();
        }
        let mut s = status.lock().await;
        s.desktop_connection_state = desktop_connection_state;
        if confirmed_missing {
            s.codex_running = false;
        }
        s.cdp_available = false;
        s.injected = false;
        s.injected_target_count = 0;
        s.picker_ready_target_count = 0;
        s.picker_status = CodexModelPickerReadiness::Unverified;
        s.picker_diagnostics = None;
        s.composer_effort_options = None;
        s.picker_verification_issues.clear();
        if !confirmed_missing {
            s.last_event = "Codex 运行状态未核验".into();
            s.message = "无法核验 Codex Desktop 进程，等待下次检查...".into();
            return GuardianCycleState::VerifiedRendererUnavailable;
        }
        s.last_event = "Codex 未运行".into();
        s.message = "Codex Desktop 未运行，等待用户启动...".into();
        // 进程消失时清理已知 target，下次启动不会跳过新 target。
        let mut guard = inner.lock().await;
        guard.injected_target_urls.clear();
        guard.injected_catalog_fingerprint = None;
        guard.last_picker_readiness_signature = None;
        guard.native_usage_scan.reset();
        drop(guard);
        drop(s);
        if picker_repair_requested
            && *picker_management.borrow() == PickerManagement::Manage
            && !*shutdown.borrow()
            && launch_desktop_for_picker_repair(picker_management, shutdown).await
        {
            return GuardianCycleState::DesktopLaunched;
        }
        return GuardianCycleState::DesktopMissing;
    }

    // Codex Desktop strips `max` from every model unless its hidden
    // `desktop.enabled-reasoning-efforts` list contains it, and the built-in
    // default omits it. Repair a drifted live config before the picker is
    // re-injected so a Codex restart or a fresh machine keeps managed `max`.
    if *picker_management.borrow() != PickerManagement::Observe {
        repair_codex_desktop_reasoning_efforts();
    }

    // 保留 websocket 地址，以便同一 target 重载后核验 renderer 状态。
    let mut verified_pages = Vec::new();
    let mut target_ports = Vec::new();
    for (port, pages) in discovery.pages_by_port {
        target_ports.push(port);
        verified_pages.extend(pages);
    }

    // The continuation runtime also serves native providers. Its candidates
    // are independent of the model picker catalog's availability or ownership.
    // This observer enumerates every loaded thread, so it has its own bounded
    // cadence; renderer/picker checks below still run on every guardian cycle.
    let destinations = collect_guardian_target_destinations(&verified_pages);
    let native_usage_enumeration_complete = discovery.complete
        && discovery.pending_port.is_none()
        && destinations.native_usage_enumeration_complete;
    let current_targets = destinations.websocket_urls;
    scan_native_usage_limit_sources(
        inner,
        shutdown,
        &current_targets,
        native_usage_enumeration_complete,
        desktop_connection_state,
        false,
        refresh,
    )
    .await;

    if desktop_connection_state != CodexDesktopConnectionState::Connected {
        let mut s = status.lock().await;
        s.desktop_connection_state = desktop_connection_state;
        s.codex_running = true;
        s.cdp_available = false;
        s.injected = false;
        s.injected_target_count = 0;
        s.picker_ready_target_count = 0;
        s.picker_status = CodexModelPickerReadiness::Unverified;
        s.picker_diagnostics = None;
        s.composer_effort_options = None;
        s.picker_verification_issues.clear();
        if desktop_connection_state == CodexDesktopConnectionState::Connecting {
            s.last_event = "等待 Codex Desktop 渲染器".into();
            s.message = "已核验 Codex Desktop 调试连接，正在等待渲染器就绪。".into();
        } else if desktop_connection_state == CodexDesktopConnectionState::NoListener {
            s.last_event = "Codex 运行中但无 CDP".into();
            s.message = "Codex Desktop 正在运行但未开放 CDP 调试端口；CCSM 不会静默终止 Codex，请退出后从 CCSM 启动或等待下次 CCSM 启动 Codex 时自动注入。".into();
        } else {
            s.last_event = "Codex CDP 状态未核验".into();
            s.message = "无法核验 Codex Desktop 调试端口，等待下次检查...".into();
        }
        let mut guard = inner.lock().await;
        guard.injected_target_urls.clear();
        guard.injected_catalog_fingerprint = None;
        guard.last_picker_readiness_signature = None;
        return if desktop_connection_state == CodexDesktopConnectionState::Connecting {
            GuardianCycleState::WaitingForRenderer
        } else {
            GuardianCycleState::VerifiedRendererUnavailable
        };
    }
    {
        let mut s = status.lock().await;
        s.desktop_connection_state = desktop_connection_state;
        s.codex_running = true;
        s.cdp_available = true;
    }

    // A retained observer reconciles the restored picker configuration before
    // ending picker management after takeover.
    let management = *picker_management.borrow();
    let catalog = match (management != PickerManagement::Observe)
        .then(load_cc_switch_model_catalog_projection_outcome)
    {
        Some(Ok(CodexModelCatalogLoadOutcome::Managed(catalog))) => Some(catalog),
        Some(Ok(CodexModelCatalogLoadOutcome::Unmanaged { model_provider })) => {
            if *picker_management.borrow() != PickerManagement::Observe && !*shutdown.borrow() {
                let released = release_unmanaged_picker(
                    &current_targets,
                    model_provider.as_deref(),
                    status,
                    inner,
                )
                .await;
                if released && management == PickerManagement::ReleaseRestoredPicker {
                    finish_restored_picker_release(picker_management);
                }
            }
            return GuardianCycleState::WatchingRenderer;
        }
        Some(Err(error)) => {
            let mut s = status.lock().await;
            if report_catalog_load_failure(&mut s, &error.to_string()) {
                log::warn!("Codex 守护: 模型目录加载失败: {error}");
            }
            return GuardianCycleState::WatchingRenderer;
        }
        None => None,
    };
    let Some(catalog) = catalog else {
        let mut guard = inner.lock().await;
        guard.injected_target_urls.clear();
        guard.injected_catalog_fingerprint = None;
        guard.last_picker_readiness_signature = None;
        drop(guard);
        let mut s = status.lock().await;
        s.codex_running = true;
        s.cdp_available = true;
        s.injected = false;
        s.injected_target_count = 0;
        s.picker_ready_target_count = 0;
        s.picker_status = CodexModelPickerReadiness::NotRequired;
        s.picker_diagnostics = None;
        s.composer_effort_options = None;
        s.picker_verification_issues.clear();
        s.last_event = "已核验 Codex 恢复观察目标".into();
        s.message = "正在观察 Codex Desktop 中断的会话。".into();
        return GuardianCycleState::WatchingRenderer;
    };
    let catalog_fingerprint = catalog.fingerprint();
    // New-document CDP scripts belong to the installing connection. Its socket
    // is short-lived, so an unchanged target ID cannot prove a reloaded page is
    // still patched. Check every current renderer before reporting it healthy.
    let probe_script = codex_renderer_compatibility_probe_script(&catalog);
    let mut probes = probe_renderer_targets(&current_targets, &probe_script).await;
    let (catalog_changed, mut previous_injections) = {
        let guard = inner.lock().await;
        let catalog_changed =
            guard.injected_catalog_fingerprint.as_deref() != Some(catalog_fingerprint.as_str());
        let previous_injections = if catalog_changed {
            Vec::new()
        } else {
            guard.injected_target_urls.clone()
        };
        (catalog_changed, previous_injections)
    };
    let install_targets = renderer_install_targets(&probes, &previous_injections);

    if install_targets.is_empty() {
        let observations = summarize_renderer_probes(probes);
        let mut guard = inner.lock().await;
        guard.injected_target_urls =
            retain_unverified_injections(&previous_injections, &observations);
        guard.injected_catalog_fingerprint = Some(catalog_fingerprint);
        record_picker_readiness_transition(&mut guard, &observations);
        drop(guard);
        let s = &mut *status.lock().await;
        s.codex_running = true;
        s.cdp_available = true;
        apply_renderer_observation(s, &observations);
        s.last_event = "CDP renderer 安装状态与模型选择器就绪状态已核验".into();
        s.message = renderer_observation_message(&observations);
        if management == PickerManagement::ReleaseRestoredPicker {
            finish_restored_picker_release(picker_management);
        }
        return GuardianCycleState::WatchingRenderer;
    }

    // A stale probe invalidates the installation we recorded before the reload.
    previous_injections.retain(|url| !install_targets.contains(&url.as_str()));

    // 4. 有新 target、目录变化或 renderer 状态丢失时尝试注入。
    // The renderer can reload without changing its target ID or websocket URL.
    // Expedite the heavier observer after reinjection so the fresh compatibility
    // layer is sampled immediately instead of waiting for the normal 9-second
    // native scan interval.
    {
        let mut guard = inner.lock().await;
        guard.native_usage_scan.expedite();
    }
    let gen = {
        let mut guard = inner.lock().await;
        guard.inject_generation += 1;
        guard.inject_generation
    };

    {
        let mut s = status.lock().await;
        s.codex_running = true;
        s.cdp_available = true;
        s.last_event = if catalog_changed {
            format!("检测到模型目录变化，发起注入 (gen {gen})")
        } else {
            format!("检测到 renderer 兼容层需要更新，发起注入 (gen {gen})")
        };
        s.message = if catalog_changed {
            "Provider 模型目录已更新，正在刷新现有 Codex Desktop renderer...".into()
        } else {
            format!(
                "正在更新 {} 个 CDP renderer target 的模型菜单兼容层...",
                install_targets.len()
            )
        };
    }

    let mut injection = None;
    for port in target_ports {
        if *picker_management.borrow() != management || *shutdown.borrow() {
            return GuardianCycleState::WatchingRenderer;
        }
        if let Some(result) = try_inject_on_guardian_targets(&catalog, port, &install_targets).await
        {
            if result.injected || injection.is_none() {
                injection = Some(result);
            }
        }
    }
    for (target, observation) in &mut probes {
        if install_targets.contains(target) {
            *observation = probe_renderer_target(target, &probe_script).await;
        }
    }
    let observations = summarize_renderer_probes(probes);
    let injected_target_count = observations.installed_target_urls.len();
    let injection_succeeded = injection.as_ref().is_some_and(|result| result.injected);
    {
        let mut guard = inner.lock().await;
        // Successful port-level installation cannot prove every selected
        // renderer is current. Preserve only prior evidence for unreadable
        // siblings, and retry the unconfirmed repairs on the next cycle.
        guard.injected_target_urls =
            retain_unverified_injections(&previous_injections, &observations);
        guard.injected_catalog_fingerprint = Some(catalog_fingerprint);
        record_picker_readiness_transition(&mut guard, &observations);
    }
    {
        let mut s = status.lock().await;
        s.codex_running = true;
        s.cdp_available = true;
        apply_renderer_observation(&mut s, &observations);
    }
    match injection {
        Some(result) if result.injected => {
            let mut s = status.lock().await;
            if injected_target_count == current_targets.len() {
                s.last_event = format!("兼容层安装已核验 (gen {gen})");
                s.message = renderer_observation_message(&observations);
            } else {
                s.last_event = format!("注入核验未完成 (gen {gen})");
                s.message = format!(
                    "已核验 {}/{} 个 renderer target；未核验的 target 将在下次守护检查时重试。",
                    injected_target_count,
                    current_targets.len()
                );
            }
            log::info!(
                "Codex 守护: 模型菜单已注入 target={:?}, models={}",
                result.target_id,
                result.model_count
            );
        }
        Some(result) => {
            let mut s = status.lock().await;
            s.codex_running = true;
            s.cdp_available = true;
            s.last_event = format!("注入未完成 (gen {gen})");
            s.message = format!("模型菜单注入尝试未完成: {}", result.message);
            log::warn!("Codex 守护: 注入未完成: {}", result.message);
        }
        None => {
            let mut s = status.lock().await;
            s.codex_running = true;
            s.cdp_available = true;
            s.last_event = format!("注入失败 (gen {gen})");
            s.message = "模型菜单注入失败：未找到可注入的 CDP target。".into();
            log::warn!("Codex 守护: 注入失败，未找到可注入的 target");
        }
    }
    if injection_succeeded && injected_target_count > 0 {
        // This rescan reuses the earlier inventory. A newer manual request
        // must wait for fresh source discovery.
        scan_native_usage_limit_sources(
            inner,
            shutdown,
            &current_targets,
            native_usage_enumeration_complete,
            desktop_connection_state,
            true,
            None,
        )
        .await;
    }
    GuardianCycleState::WatchingRenderer
}

async fn launch_desktop_for_picker_repair(
    picker_management: &watch::Sender<PickerManagement>,
    shutdown: &watch::Receiver<bool>,
) -> bool {
    let picker_management = picker_management.clone();
    let shutdown = shutdown.clone();
    match tauri::async_runtime::spawn_blocking(move || {
        if *picker_management.borrow() != PickerManagement::Manage || *shutdown.borrow() {
            return Ok(false);
        }
        load_cc_switch_model_catalog_projection_outcome()?;
        let executable = resolve_codex_executable()
            .ok_or_else(|| "Codex Desktop executable could not be located".to_string())?;
        if *picker_management.borrow() != PickerManagement::Manage || *shutdown.borrow() {
            return Ok(false);
        }
        launch_codex_with_debug_port(&executable, DEFAULT_CODEX_DEBUG_PORT)?;
        Ok::<bool, String>(true)
    })
    .await
    {
        Ok(Ok(launched)) => launched,
        Ok(Err(error)) => {
            log::warn!("[Codex] Desktop picker repair could not launch Codex: {error}");
            false
        }
        Err(error) => {
            log::warn!("[Codex] Desktop picker repair launch check did not complete: {error}");
            false
        }
    }
}

/// Update the live failure status every time, but log only a new failure.
fn report_catalog_load_failure(status: &mut CodexGuardianStatus, error: &str) -> bool {
    const EVENT: &str = "模型目录加载失败";
    let message = format!("无法加载 CCSM 模型目录: {error}");
    let changed = status.last_event != EVENT || status.message != message;
    status.codex_running = true;
    status.cdp_available = true;
    status.picker_ready_target_count = 0;
    status.picker_status = CodexModelPickerReadiness::Unverified;
    status.picker_diagnostics = None;
    status.composer_effort_options = None;
    status.picker_verification_issues.clear();
    status.last_event = EVENT.into();
    status.message = message;
    changed
}

async fn release_unmanaged_picker(
    targets: &[&str],
    model_provider: Option<&str>,
    status: &Arc<Mutex<CodexGuardianStatus>>,
    inner: &Arc<Mutex<GuardianInner>>,
) -> bool {
    let mut failed = 0;
    for websocket_url in targets {
        match deactivate_codex_model_picker(websocket_url, model_provider).await {
            Ok(true) => {}
            Ok(false) => failed += 1,
            Err(error) => {
                failed += 1;
                log::warn!("Codex guardian could not release managed model picker: {error}");
            }
        }
    }
    {
        let mut guard = inner.lock().await;
        guard.injected_target_urls.clear();
        guard.injected_catalog_fingerprint = None;
        guard.last_picker_readiness_signature = None;
    }
    let mut s = status.lock().await;
    s.codex_running = true;
    s.cdp_available = true;
    s.injected = false;
    s.injected_target_count = 0;
    s.picker_ready_target_count = 0;
    s.picker_diagnostics = None;
    s.composer_effort_options = None;
    s.picker_verification_issues.clear();
    s.picker_status = if failed == 0 {
        CodexModelPickerReadiness::NotRequired
    } else {
        CodexModelPickerReadiness::Unverified
    };
    if failed == 0 {
        s.last_event = "已退出模型菜单托管".into();
        s.message = "当前 Codex 配置不由 CCSM 托管，已释放模型菜单兼容层。".into();
    } else {
        s.last_event = "模型菜单托管释放未完成".into();
        s.message = format!(
            "当前 Codex 配置不由 CCSM 托管；{failed} 个 renderer 的模型菜单兼容层尚未释放，将在下次检查时重试。"
        );
    }
    failed == 0
}

/// Readiness is a projection of this cycle's live diagnostics, not another
/// persisted flag or a reason to reinstall an otherwise current runtime.
struct RendererTargetsObservation {
    installed_target_urls: Vec<String>,
    // Targets whose verification probe could not be read (CDP timeout, closed
    // socket, unreadable observation). Prior evidence for the same destination
    // and revision survives until a probe explicitly reports a stale renderer.
    unverified_target_urls: Vec<String>,
    picker_ready_target_count: usize,
    picker_status: CodexModelPickerReadiness,
    picker_diagnostics: Option<CodexModelPickerDiagnosticsCounts>,
    composer_effort_options: Option<CodexComposerEffortOptions>,
    picker_verification_issues: Vec<String>,
}

impl Default for RendererTargetsObservation {
    fn default() -> Self {
        Self {
            installed_target_urls: Vec::new(),
            unverified_target_urls: Vec::new(),
            picker_ready_target_count: 0,
            picker_status: CodexModelPickerReadiness::Unverified,
            picker_diagnostics: None,
            composer_effort_options: None,
            picker_verification_issues: Vec::new(),
        }
    }
}

/// Carry a still-unknown renderer's prior injection forward. Without this a
/// single failed probe would drop the target from the installed set and the
/// next cycle would mistake it for a new renderer, reinstalling the runtime
/// and tearing down a healthy in-renderer observer.
fn retain_unverified_injections(
    previous: &[String],
    observations: &RendererTargetsObservation,
) -> Vec<String> {
    let mut retained = observations.installed_target_urls.clone();
    for id in previous {
        if observations
            .unverified_target_urls
            .iter()
            .any(|unknown| unknown == id)
            && !retained.iter().any(|current| current == id)
        {
            retained.push(id.clone());
        }
    }
    retained
}

const PICKER_VERIFICATION_ISSUE_ORDER: [&str; 12] = [
    "runtime_not_current",
    "catalog_unavailable",
    "diagnostics_unavailable",
    "observer_not_found",
    "observer_pending",
    "observer_error",
    "observer_unsupported",
    "observer_unreadable",
    "native_visibility_unverified",
    "boolean_control_unverified",
    "effort_mismatch",
    "flag_mismatch",
];

fn push_picker_verification_issue(issues: &mut Vec<String>, issue: &str) {
    if PICKER_VERIFICATION_ISSUE_ORDER.contains(&issue) && !issues.iter().any(|item| item == issue)
    {
        issues.push(issue.to_string());
    }
}

fn add_picker_diagnostics(
    total: &mut CodexModelPickerDiagnosticsCounts,
    value: &CodexModelPickerDiagnosticsCounts,
) {
    total.picker_observer_count = total
        .picker_observer_count
        .saturating_add(value.picker_observer_count);
    total.success_observer_count = total
        .success_observer_count
        .saturating_add(value.success_observer_count);
    total.error_observer_count = total
        .error_observer_count
        .saturating_add(value.error_observer_count);
    total.pending_observer_count = total
        .pending_observer_count
        .saturating_add(value.pending_observer_count);
    total.unsupported_observer_count = total
        .unsupported_observer_count
        .saturating_add(value.unsupported_observer_count);
    total.unreadable_observer_count = total
        .unreadable_observer_count
        .saturating_add(value.unreadable_observer_count);
    total.native_visibility_unverified_observer_count = total
        .native_visibility_unverified_observer_count
        .saturating_add(value.native_visibility_unverified_observer_count);
    total.boolean_control_unverified_model_count = total
        .boolean_control_unverified_model_count
        .saturating_add(value.boolean_control_unverified_model_count);
    total.boolean_control_ready_model_count = total
        .boolean_control_ready_model_count
        .saturating_add(value.boolean_control_ready_model_count);
    total.boolean_control_not_observed_model_count = total
        .boolean_control_not_observed_model_count
        .saturating_add(value.boolean_control_not_observed_model_count);
    total.effort_mismatch_count = total
        .effort_mismatch_count
        .saturating_add(value.effort_mismatch_count);
    total.flag_mismatch_count = total
        .flag_mismatch_count
        .saturating_add(value.flag_mismatch_count);
    total.missing_max_model_count = total
        .missing_max_model_count
        .saturating_add(value.missing_max_model_count);
    total.missing_ultra_model_count = total
        .missing_ultra_model_count
        .saturating_add(value.missing_ultra_model_count);
    total.selected_max_model_count = total
        .selected_max_model_count
        .saturating_add(value.selected_max_model_count);
    total.selected_ultra_model_count = total
        .selected_ultra_model_count
        .saturating_add(value.selected_ultra_model_count);
}

fn summarize_renderer_observations(
    observations: Vec<(String, CodexRendererCompatibilityObservation)>,
) -> RendererTargetsObservation {
    let mut summary = RendererTargetsObservation::default();
    // The status presents one observation. Conflicting composer readings across
    // windows provide no basis for choosing which window the user is looking at.
    let current_target_count = observations
        .iter()
        .filter(|(_, observation)| observation.current)
        .count();
    let composer_options: Vec<_> = observations
        .iter()
        .filter(|(_, observation)| observation.current)
        .filter_map(|(_, observation)| observation.composer_effort_options.as_ref())
        .collect();
    // Composer evidence is renderer-local. Do not let one current renderer's
    // reading mask another current renderer that could not produce evidence.
    if composer_options.len() == current_target_count {
        if let Some(first) = composer_options.first() {
            if composer_options.iter().all(|options| *options == *first) {
                summary.composer_effort_options = Some((*first).clone());
            }
        }
    }
    let mut statuses = Vec::new();
    let mut aggregate_diagnostics = CodexModelPickerDiagnosticsCounts::default();
    let mut has_diagnostics = false;
    let mut verified_empty_targets = 0;
    for (id, observation) in observations {
        if observation.current {
            summary.installed_target_urls.push(id);
        } else {
            push_picker_verification_issue(
                &mut summary.picker_verification_issues,
                "runtime_not_current",
            );
        }
        let mut target_issues = Vec::new();
        for issue in &observation.picker_verification_issues {
            push_picker_verification_issue(&mut target_issues, issue);
        }
        if observation.current
            && observation.picker_diagnostics.is_none()
            && observation.picker_status != CodexModelPickerReadiness::NotRequired
            && !target_issues
                .iter()
                .any(|issue| issue == "catalog_unavailable")
        {
            push_picker_verification_issue(&mut target_issues, "diagnostics_unavailable");
        }
        if let Some(diagnostics) = observation
            .picker_diagnostics
            .as_ref()
            .filter(|_| observation.current)
        {
            has_diagnostics = true;
            add_picker_diagnostics(&mut aggregate_diagnostics, diagnostics);
            if diagnostics.picker_observer_count == 0
                && observation.picker_status != CodexModelPickerReadiness::NotRequired
            {
                push_picker_verification_issue(&mut target_issues, "observer_not_found");
            }
            for (count, issue) in [
                (diagnostics.pending_observer_count, "observer_pending"),
                (diagnostics.error_observer_count, "observer_error"),
                (
                    diagnostics.unsupported_observer_count,
                    "observer_unsupported",
                ),
                (diagnostics.unreadable_observer_count, "observer_unreadable"),
                (
                    diagnostics.native_visibility_unverified_observer_count,
                    "native_visibility_unverified",
                ),
                (
                    diagnostics.boolean_control_unverified_model_count,
                    "boolean_control_unverified",
                ),
                (diagnostics.effort_mismatch_count, "effort_mismatch"),
                (diagnostics.flag_mismatch_count, "flag_mismatch"),
            ] {
                if count > 0 {
                    push_picker_verification_issue(&mut target_issues, issue);
                }
            }
        }
        for issue in &target_issues {
            push_picker_verification_issue(&mut summary.picker_verification_issues, issue);
        }
        let picker_status = if !observation.current
            || (!target_issues.is_empty()
                && observation.picker_status == CodexModelPickerReadiness::Ready)
        {
            CodexModelPickerReadiness::Unverified
        } else {
            // Query-cache observer proof certifies only the model picker.
            // It neither requires nor grants request-client authorization.
            observation.picker_status
        };
        if picker_status == CodexModelPickerReadiness::Ready {
            summary.picker_ready_target_count += 1;
        }
        // The probe checks the same managed catalog on every target and only
        // emits NotRequired for an available catalog with no model names.
        if picker_status == CodexModelPickerReadiness::NotRequired
            && target_issues.is_empty()
            && observation
                .picker_diagnostics
                .as_ref()
                .is_some_and(|diagnostics| {
                    *diagnostics == CodexModelPickerDiagnosticsCounts::default()
                })
        {
            verified_empty_targets += 1;
        }
        statuses.push(picker_status);
    }
    if has_diagnostics {
        summary.picker_diagnostics = Some(aggregate_diagnostics);
    }
    summary.picker_verification_issues.sort_by_key(|issue| {
        PICKER_VERIFICATION_ISSUE_ORDER
            .iter()
            .position(|item| *item == issue)
            .unwrap_or(usize::MAX)
    });
    if !statuses.is_empty() {
        summary.picker_status = [
            CodexModelPickerReadiness::Error,
            CodexModelPickerReadiness::Mismatch,
            CodexModelPickerReadiness::Unverified,
            CodexModelPickerReadiness::Pending,
        ]
        .into_iter()
        .find(|status| statuses.contains(status))
        .unwrap_or_else(|| {
            if statuses
                .iter()
                .all(|status| *status == CodexModelPickerReadiness::Ready)
            {
                CodexModelPickerReadiness::Ready
            } else if statuses
                .iter()
                .all(|status| *status == CodexModelPickerReadiness::NotRequired)
                || summary.picker_ready_target_count + verified_empty_targets == statuses.len()
            {
                CodexModelPickerReadiness::NotRequired
            } else {
                // Mixed applicability is not proof that every picker is ready.
                CodexModelPickerReadiness::Unverified
            }
        });
    }
    summary
}

fn picker_readiness_signature(observations: &RendererTargetsObservation) -> String {
    format!(
        "{:?}|{:?}|{:?}",
        observations.picker_status,
        observations.picker_verification_issues,
        observations.picker_diagnostics
    )
}

fn record_picker_readiness_transition(
    inner: &mut GuardianInner,
    observations: &RendererTargetsObservation,
) -> bool {
    let signature = picker_readiness_signature(observations);
    if inner.last_picker_readiness_signature.as_deref() == Some(signature.as_str()) {
        return false;
    }
    // Counts and allowlisted issues only: no model names, URLs or provider data.
    log::info!(
        "Codex guardian picker readiness changed: status={:?}, issues={:?}, counts={:?}",
        observations.picker_status,
        observations.picker_verification_issues,
        observations.picker_diagnostics
    );
    inner.last_picker_readiness_signature = Some(signature);
    true
}

type RendererProbe<'a> = (&'a str, Option<CodexRendererCompatibilityObservation>);

async fn probe_renderer_targets<'a>(
    targets: &[&'a str],
    probe_script: &str,
) -> Vec<RendererProbe<'a>> {
    let mut probes = Vec::with_capacity(targets.len());
    for &url in targets {
        probes.push((url, probe_renderer_target(url, probe_script).await));
    }
    probes
}

async fn probe_renderer_target(
    url: &str,
    probe_script: &str,
) -> Option<CodexRendererCompatibilityObservation> {
    match inspect_codex_renderer_compatibility(url, probe_script).await {
        Ok(observation) => Some(observation),
        Err(error) => {
            log::debug!("Codex guardian renderer verification failed: {error}");
            None
        }
    }
}

fn renderer_install_targets<'a>(
    probes: &[RendererProbe<'a>],
    previously_installed: &[String],
) -> Vec<&'a str> {
    probes
        .iter()
        .filter(|(url, observation)| match observation {
            Some(observation) => !observation.current,
            // An unreadable probe preserves any evidence for this exact
            // destination and catalog revision.
            None => !previously_installed
                .iter()
                .any(|previous| previous.as_str() == *url),
        })
        .map(|(url, _)| *url)
        .collect()
}

fn summarize_renderer_probes(probes: Vec<RendererProbe<'_>>) -> RendererTargetsObservation {
    let mut observations = Vec::new();
    let mut unverified_target_urls = Vec::new();
    for (url, observation) in probes {
        match observation {
            Some(observation) => observations.push((url.to_string(), observation)),
            None => unverified_target_urls.push(url.to_string()),
        }
    }
    let mut summary = summarize_renderer_observations(observations);
    summary.unverified_target_urls = unverified_target_urls;
    if !summary.unverified_target_urls.is_empty()
        && matches!(
            summary.picker_status,
            CodexModelPickerReadiness::Ready | CodexModelPickerReadiness::NotRequired
        )
    {
        // An unreadable renderer cannot be hidden behind a ready peer, but it
        // also must not be reported as a stale runtime.
        summary.picker_status = CodexModelPickerReadiness::Unverified;
    }
    summary
}

fn apply_renderer_observation(
    status: &mut CodexGuardianStatus,
    observations: &RendererTargetsObservation,
) {
    status.injected_target_count = observations.installed_target_urls.len();
    status.injected = status.injected_target_count > 0;
    status.picker_ready_target_count = observations.picker_ready_target_count;
    status.picker_status = observations.picker_status;
    status.picker_diagnostics = observations.picker_diagnostics.clone();
    status.composer_effort_options = observations.composer_effort_options.clone();
    status.picker_verification_issues = observations.picker_verification_issues.clone();
}

fn renderer_observation_message(observations: &RendererTargetsObservation) -> String {
    if observations.installed_target_urls.is_empty() {
        return "CDP 可用但兼容层安装状态尚未核验（可能 target 启动中）".into();
    }
    let query_pending = observations
        .picker_verification_issues
        .iter()
        .any(|issue| issue == "observer_pending")
        || observations
            .picker_diagnostics
            .as_ref()
            .is_some_and(|diagnostics| diagnostics.pending_observer_count > 0);
    let native_visibility_pending = observations.picker_status
        == CodexModelPickerReadiness::Pending
        && !query_pending
        && observations
            .picker_diagnostics
            .as_ref()
            .is_some_and(|diagnostics| {
                diagnostics.success_observer_count > 0 && diagnostics.pending_observer_count == 0
            });
    let follow_up = if query_pending {
        "守护将继续检查查询状态。"
    } else if native_visibility_pending {
        "模型选择器查询已完成读取，守护将继续检查原生菜单可见性和所有权状态。"
    } else {
        "守护将继续检查验证状态。"
    };
    format!(
        "已安装 {} 个 renderer target 的兼容层；模型选择器查询已核验就绪 {} 个，状态 {:?}。{}",
        observations.installed_target_urls.len(),
        observations.picker_ready_target_count,
        observations.picker_status,
        follow_up,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    use crate::codex_desktop::{CodexModelCatalogProjection, NativeLoadableRecoveryTurn};
    use crate::proxy::codex_turn_recovery::{
        clear_native_usage_limit_candidates, codex_usage_limit_resume_count,
        replace_native_usage_limit_candidates, ObservedUsageLimitTurn,
    };

    #[test]
    fn native_usage_sources_keep_shared_target_ids_and_dedupe_websocket_aliases() {
        let first = "ws://127.0.0.1:9229/devtools/page/1";
        let second = "ws://127.0.0.1:9229/devtools/page/2";
        let third = "ws://127.0.0.1:9230/devtools/page/1";
        let page = |id: &str, websocket_url: &str| CdpTarget {
            id: id.to_string(),
            target_type: "page".to_string(),
            title: "Codex".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some(websocket_url.to_string()),
            source_endpoint: Some(std::net::Ipv4Addr::LOCALHOST.into()),
        };
        let verified_pages = [
            page("shared-id", first),
            page("first-alias", first),
            page("second-page", second),
            page("shared-id", third),
            page("shared-id", third),
        ];

        let destinations = collect_guardian_target_destinations(&verified_pages);
        assert_eq!(destinations.websocket_urls, [first, second, third]);
        assert!(destinations.native_usage_enumeration_complete);
    }

    #[test]
    fn native_usage_source_without_a_websocket_is_partial() {
        let verified_pages = [CdpTarget {
            id: "missing-websocket".into(),
            target_type: "page".into(),
            title: "Codex".into(),
            url: "app://-/index.html".into(),
            web_socket_debugger_url: None,
            source_endpoint: Some(std::net::Ipv4Addr::LOCALHOST.into()),
        }];

        let destinations = collect_guardian_target_destinations(&verified_pages);
        assert!(destinations.websocket_urls.is_empty());
        assert!(!destinations.native_usage_enumeration_complete);
    }

    #[test]
    #[serial_test::serial]
    fn native_usage_refresh_failure_reports_its_reason_until_the_next_verified_scan() {
        clear_native_usage_limit_candidates();
        let count = || {
            serde_json::to_value(codex_usage_limit_resume_count().expect("read recovery scan"))
                .expect("serialize recovery scan")
        };
        let (_shutdown, shutdown) = watch::channel(false);
        for error in [
            NativeUsageRefreshError::ObserverUnavailable,
            NativeUsageRefreshError::DesktopConnecting,
            NativeUsageRefreshError::DesktopNotRunning,
            NativeUsageRefreshError::DesktopNotLinked,
        ] {
            replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                complete: true,
                ..Default::default()
            }));
            let previous = count();
            assert_eq!(previous["scanState"], "complete");
            assert!(previous["scanVerifiedAtMs"].is_number());
            assert!(previous.get("scanError").is_none());

            let (refresh, result) = watch::channel(None);
            publish_native_usage_limit_candidates(&shutdown, Err(error), Some(&refresh));

            assert_eq!(*result.borrow(), Some(Err(error)));
            let current = count();
            assert_eq!(current["scanState"], "unverified");
            assert_eq!(current["complete"], false);
            assert_eq!(current["scanError"], serde_json::to_value(error).unwrap());
            assert!(current.get("scanVerifiedAtMs").is_none());
        }
        clear_native_usage_limit_candidates();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn background_native_usage_poll_reports_a_verified_absent_listener_on_first_discovery() {
        clear_native_usage_limit_candidates();
        let (_stop, shutdown) = watch::channel(false);
        let inner = Arc::new(Mutex::new(GuardianInner {
            injected_target_urls: Vec::new(),
            injected_catalog_fingerprint: None,
            inject_generation: 0,
            last_picker_readiness_signature: None,
            native_usage_scan: NativeUsageScanCadence::default(),
        }));

        scan_native_usage_limit_sources(
            &inner,
            &shutdown,
            &[],
            true,
            CodexDesktopConnectionState::NoListener,
            false,
            None,
        )
        .await;

        let count = serde_json::to_value(codex_usage_limit_resume_count().unwrap()).unwrap();
        assert_eq!(count["scanState"], "unverified");
        assert_eq!(count["scanError"], "desktopNotLinked");
        assert!(count.get("scanVerifiedAtMs").is_none());
        clear_native_usage_limit_candidates();
    }

    #[test]
    fn native_usage_scan_cadence_skips_unchanged_sources_until_due() {
        let start = Instant::now();
        let mut cadence = NativeUsageScanCadence::default();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];

        assert!(cadence.should_scan(&sources, start));
        assert!(!cadence.should_scan(
            &sources,
            start + NATIVE_USAGE_SCAN_INTERVAL - Duration::from_millis(1),
        ));
        assert!(cadence.should_scan(&sources, start + NATIVE_USAGE_SCAN_INTERVAL));
        // A renderer installation resets the cadence so the first current
        // runtime is sampled in the same guardian cycle.
        cadence.reset();
        assert!(cadence.should_scan(&sources, start + Duration::from_secs(1)));
        assert!(!cadence.should_scan(&sources, start + Duration::from_secs(2)));

        let changed = ["ws://127.0.0.1:9229/devtools/page/2"];
        assert!(cadence.should_scan(&changed, start + Duration::from_secs(10)));
        assert!(!cadence.should_scan(
            &changed,
            start + Duration::from_secs(10) + Duration::from_secs(1),
        ));

        assert!(cadence.should_scan(&[], start + Duration::from_secs(11)));
        assert!(!cadence.should_scan(&[], start + Duration::from_secs(12)));
        cadence.reset();
        assert!(cadence.should_scan(&[], start + Duration::from_secs(13)));
    }

    #[test]
    fn usage_limit_scan_clears_once_when_the_last_verified_source_disappears() {
        let now = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();
        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(false);
        cadence.expedite();
        assert_eq!(
            cadence.next_scan(&[], true, false, now),
            NativeUsageScan::Clear
        );
        assert_eq!(
            cadence.next_scan(&[], true, false, now),
            NativeUsageScan::Skip
        );
        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
    }

    #[test]
    fn incomplete_empty_native_inventory_rearms_same_source_rediscovery() {
        let now = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();

        // Nothing to invalidate before the first verified destination.
        assert_eq!(
            cadence.next_scan(&[], false, false, now),
            NativeUsageScan::Skip
        );
        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(true);
        let scan_id = cadence.shared_scan_id;

        let before_due = now + Duration::from_secs(1);
        assert_eq!(
            cadence.next_scan(&[], false, false, before_due),
            NativeUsageScan::Incomplete
        );
        assert_eq!(cadence.source_signature, vec![sources[0].to_string()]);
        assert_eq!(cadence.next_due_at, None);
        assert_eq!(cadence.shared_scan_id, scan_id);
        assert_eq!(
            cadence.next_scan(&sources, true, false, before_due),
            NativeUsageScan::Scan
        );
        assert_eq!(cadence.shared_scan_id, scan_id);

        assert_eq!(
            cadence.next_scan(&[], true, false, now + Duration::from_secs(1)),
            NativeUsageScan::Clear
        );
        assert!(cadence.source_signature.is_empty());
    }

    #[test]
    fn transient_process_query_failure_rearms_same_source_rediscovery() {
        let now = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();

        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(true);
        let scan_id = cadence.shared_scan_id;

        // A process-query error withdraws the receipt before discovery runs.
        cadence.rearm_after_transient_loss();
        assert_eq!(cadence.shared_scan_id, scan_id);
        assert_eq!(cadence.next_due_at, None);
        assert_eq!(
            cadence.next_scan(&sources, true, false, now + Duration::from_secs(1)),
            NativeUsageScan::Scan
        );
        assert_eq!(cadence.shared_scan_id, scan_id);

        // Persistent unconfirmed state with no prior source remains idle.
        let mut empty = NativeUsageScanCadence::default();
        empty.rearm_after_transient_loss();
        assert_eq!(
            empty.next_scan(&[], false, false, now),
            NativeUsageScan::Skip
        );
    }

    #[test]
    fn forced_native_usage_scan_resolves_empty_inventory() {
        let now = Instant::now();
        let mut cadence = NativeUsageScanCadence::default();
        assert_eq!(
            cadence.next_scan(&[], true, true, now),
            NativeUsageScan::Clear
        );

        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(true);

        assert_eq!(
            cadence.next_scan(&[], false, true, now + Duration::from_secs(1)),
            NativeUsageScan::Incomplete,
        );
        assert_eq!(cadence.source_signature, vec![sources[0].to_string()]);
        let returned_at = now + Duration::from_secs(2);
        assert_eq!(
            cadence.next_scan(&sources, true, false, returned_at),
            NativeUsageScan::Scan,
        );
        cadence.finish_scan(true);
        assert_eq!(
            cadence.next_scan(&sources, true, false, returned_at + GUARDIAN_CHECK_INTERVAL),
            NativeUsageScan::Skip,
        );
    }

    #[test]
    fn forced_native_usage_scan_bypasses_cadence_for_one_scan() {
        let now = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();
        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(false);
        assert_eq!(
            cadence.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(false);

        let before_due = now + GUARDIAN_CHECK_INTERVAL;
        assert_eq!(
            cadence.next_scan(&sources, true, false, before_due),
            NativeUsageScan::Skip
        );
        assert_eq!(
            cadence.next_scan(&sources, true, true, before_due),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(false);
        assert_eq!(
            cadence.next_scan(&sources, true, false, before_due),
            NativeUsageScan::Skip
        );
    }

    #[test]
    fn native_usage_source_set_shrink_marks_the_next_snapshot_partial() {
        let start = Instant::now();
        let first = "ws://127.0.0.1:9229/devtools/page/1";
        let second = "ws://127.0.0.1:9229/devtools/page/2";
        let mut cadence = NativeUsageScanCadence::default();

        assert_eq!(
            cadence.next_scan(&[first, second], true, false, start),
            NativeUsageScan::Scan
        );
        cadence.finish_scan(true);

        assert_eq!(
            cadence.next_scan(&[first], true, false, start + Duration::from_secs(1),),
            NativeUsageScan::Scan
        );
        assert!(cadence.source_set_shrank);
    }

    #[test]
    fn native_usage_scan_retains_shared_id_while_all_renderers_make_progress() {
        let start = Instant::now();
        let first = "ws://127.0.0.1:9229/devtools/page/1";
        let second = "ws://127.0.0.1:9229/devtools/page/2";
        let mut cadence = NativeUsageScanCadence::default();
        let complete = || {
            Some(NativeUsageLimitSnapshot {
                complete: true,
                ..Default::default()
            })
        };
        let progressing = || {
            Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            })
        };

        assert_eq!(
            cadence.next_scan(&[first, second], true, false, start),
            NativeUsageScan::Scan
        );
        let shared_id = cadence
            .shared_scan_id
            .expect("multiple renderers share a scan ID");
        let combined = cadence
            .finish_source_scan(vec![complete(), progressing()], true)
            .unwrap();
        assert!(!combined.complete);
        assert!(combined.scan_in_progress);
        assert_eq!(
            cadence.next_scan(
                &[second, first],
                true,
                false,
                start + GUARDIAN_CHECK_INTERVAL
            ),
            NativeUsageScan::Scan
        );
        assert_eq!(cadence.shared_scan_id, Some(shared_id));

        let combined = cadence
            .finish_source_scan(vec![complete(), complete()], true)
            .unwrap();
        assert!(combined.complete);
        assert!(!combined.scan_in_progress);
        assert_eq!(cadence.shared_scan_id, None);
        assert_eq!(
            cadence.next_scan(
                &[first, second],
                true,
                true,
                start + GUARDIAN_CHECK_INTERVAL
            ),
            NativeUsageScan::Scan
        );
        assert!(cadence.shared_scan_id.is_some());
        assert_ne!(cadence.shared_scan_id, Some(shared_id));
    }

    #[test]
    fn native_usage_scan_continues_single_renderer_progress_at_each_guardian_tick() {
        let start = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();
        assert_eq!(
            cadence.next_scan(&sources, true, false, start),
            NativeUsageScan::Scan
        );
        let scan_id = cadence.shared_scan_id.expect("one renderer gets a scan ID");
        for tick in 1..=3 {
            let progress = Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            });
            cadence.finish_source_scan(vec![progress], true);
            let next_tick = start + GUARDIAN_CHECK_INTERVAL * tick;
            assert_eq!(
                cadence.next_scan(&sources, true, false, next_tick),
                NativeUsageScan::Scan
            );
            assert_eq!(cadence.shared_scan_id, Some(scan_id));
        }

        let stalled = Some(NativeUsageLimitSnapshot::default());
        cadence.finish_source_scan(vec![stalled], true);
        assert_eq!(cadence.shared_scan_id, None);
        let retry = start + GUARDIAN_CHECK_INTERVAL * 4;
        assert_eq!(
            cadence.next_scan(&sources, true, false, retry),
            NativeUsageScan::Scan
        );
        assert!(cadence.shared_scan_id.is_some());
        assert_ne!(cadence.shared_scan_id, Some(scan_id));
        cadence.finish_source_scan(vec![None], true);

        assert_eq!(
            cadence.next_scan(&sources, true, false, retry + GUARDIAN_CHECK_INTERVAL),
            NativeUsageScan::Skip
        );
        assert_eq!(
            cadence.next_scan(&sources, true, false, retry + NATIVE_USAGE_SCAN_INTERVAL),
            NativeUsageScan::Scan
        );
    }

    #[test]
    fn native_usage_scan_retains_renderer_progress_across_peer_failures() {
        let start = Instant::now();
        let sources = [
            "ws://127.0.0.1:9229/devtools/page/1",
            "ws://127.0.0.1:9229/devtools/page/2",
        ];
        let mut cadence = NativeUsageScanCadence::default();
        let progressing = || {
            Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            })
        };
        let complete = || {
            Some(NativeUsageLimitSnapshot {
                complete: true,
                ..Default::default()
            })
        };

        assert_eq!(
            cadence.next_scan(&sources, true, false, start),
            NativeUsageScan::Scan
        );
        let scan_id = cadence.shared_scan_id.expect("renderers get a scan ID");
        let expedited_retry = start + GUARDIAN_CHECK_INTERVAL;
        let regular_retry = expedited_retry + NATIVE_USAGE_SCAN_INTERVAL;
        for (peer, retry_at) in [
            (None, expedited_retry),
            (Some(NativeUsageLimitSnapshot::default()), regular_retry),
        ] {
            let combined = cadence
                .finish_source_scan(vec![progressing(), peer], true)
                .expect("partial renderer result");
            assert!(!combined.complete);
            assert!(!combined.scan_in_progress);
            assert_eq!(cadence.shared_scan_id, Some(scan_id));
            if retry_at == regular_retry {
                assert_eq!(
                    cadence.next_scan(
                        &sources,
                        true,
                        false,
                        expedited_retry + GUARDIAN_CHECK_INTERVAL,
                    ),
                    NativeUsageScan::Skip
                );
            }
            assert_eq!(
                cadence.next_scan(&sources, true, false, retry_at),
                NativeUsageScan::Scan
            );
            assert_eq!(cadence.shared_scan_id, Some(scan_id));
        }

        assert!(
            cadence
                .finish_source_scan(vec![complete(), complete()], true)
                .expect("both renderers completed")
                .complete
        );
        assert_eq!(cadence.shared_scan_id, None);
    }

    #[test]
    fn native_usage_scan_retains_renderer_progress_across_incomplete_discovery() {
        let start = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();

        assert_eq!(
            cadence.next_scan(&sources, false, false, start),
            NativeUsageScan::Scan
        );
        let scan_id = cadence.shared_scan_id.expect("renderer gets a scan ID");
        let expedited_retry = start + GUARDIAN_CHECK_INTERVAL;
        let regular_retry = expedited_retry + NATIVE_USAGE_SCAN_INTERVAL;
        let final_retry = regular_retry + NATIVE_USAGE_SCAN_INTERVAL;
        for (discovery_complete, force, retry_at) in [
            (false, false, expedited_retry),
            (false, true, expedited_retry),
            (false, false, regular_retry),
            (true, false, final_retry),
        ] {
            let progress = Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            });
            let combined = cadence.finish_source_scan(vec![progress], false).unwrap();
            assert!(!combined.complete);
            assert!(!combined.scan_in_progress);
            assert_eq!(cadence.shared_scan_id, Some(scan_id));
            if force {
                assert_eq!(
                    cadence.next_scan(&sources, false, false, retry_at),
                    NativeUsageScan::Skip
                );
            }
            assert_eq!(
                cadence.next_scan(&sources, discovery_complete, force, retry_at),
                NativeUsageScan::Scan
            );
            assert_eq!(cadence.shared_scan_id, Some(scan_id));
        }

        let temporarily_missing_at = final_retry + GUARDIAN_CHECK_INTERVAL;
        assert_eq!(
            cadence.next_scan(&[], false, false, temporarily_missing_at),
            NativeUsageScan::Incomplete
        );
        assert_eq!(cadence.shared_scan_id, Some(scan_id));
        assert_eq!(
            cadence.next_scan(
                &sources,
                true,
                false,
                temporarily_missing_at + GUARDIAN_CHECK_INTERVAL
            ),
            NativeUsageScan::Scan
        );
        assert_eq!(cadence.shared_scan_id, Some(scan_id));

        let complete = Some(NativeUsageLimitSnapshot {
            complete: true,
            ..Default::default()
        });
        let combined = cadence.finish_source_scan(vec![complete], true).unwrap();
        assert!(combined.complete);
        assert_eq!(cadence.shared_scan_id, None);
    }

    #[test]
    fn native_usage_scan_resamples_when_same_target_loses_and_regains_coverage() {
        let start = Instant::now();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let mut cadence = NativeUsageScanCadence::default();
        let complete = || {
            vec![Some(NativeUsageLimitSnapshot {
                complete: true,
                ..Default::default()
            })]
        };
        let in_progress = || {
            vec![Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            })]
        };

        assert_eq!(
            cadence.next_scan(&sources, true, false, start),
            NativeUsageScan::Scan
        );
        assert!(
            cadence
                .finish_source_scan(complete(), true)
                .unwrap()
                .complete
        );

        let lost_at = start + GUARDIAN_CHECK_INTERVAL;
        assert_eq!(
            cadence.next_scan(&sources, false, false, lost_at),
            NativeUsageScan::Scan
        );
        let scan_id = cadence.shared_scan_id.expect("renderer gets a scan ID");
        assert!(
            !cadence
                .finish_source_scan(in_progress(), false)
                .unwrap()
                .complete
        );

        let retry_at = lost_at + GUARDIAN_CHECK_INTERVAL;
        assert_eq!(
            cadence.next_scan(&sources, false, false, retry_at),
            NativeUsageScan::Scan
        );
        assert!(
            !cadence
                .finish_source_scan(in_progress(), false)
                .unwrap()
                .complete
        );
        let restored_at = retry_at + GUARDIAN_CHECK_INTERVAL;
        assert_eq!(
            cadence.next_scan(&sources, false, false, restored_at),
            NativeUsageScan::Skip
        );
        assert_eq!(
            cadence.next_scan(&sources, true, false, restored_at),
            NativeUsageScan::Scan
        );
        assert_eq!(cadence.shared_scan_id, Some(scan_id));
        assert!(
            cadence
                .finish_source_scan(complete(), true)
                .unwrap()
                .complete
        );
        assert_eq!(
            cadence.next_scan(&sources, true, false, restored_at + GUARDIAN_CHECK_INTERVAL),
            NativeUsageScan::Skip
        );
    }

    #[test]
    fn native_usage_scan_discards_shared_id_when_known_sources_change() {
        let start = Instant::now();
        let first = "ws://127.0.0.1:9229/devtools/page/1";
        let second = "ws://127.0.0.1:9229/devtools/page/2";
        let replacement = "ws://127.0.0.1:9229/devtools/page/replacement";
        let mut cadence = NativeUsageScanCadence::default();
        let progressing = || {
            Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            })
        };

        assert_eq!(
            cadence.next_scan(&[first, second], true, false, start),
            NativeUsageScan::Scan
        );
        let shared_id = cadence.shared_scan_id.expect("renderers get a scan ID");
        cadence
            .finish_source_scan(vec![progressing(), progressing()], true)
            .unwrap();
        assert_eq!(
            cadence.next_scan(&[first, replacement], true, false, start),
            NativeUsageScan::Scan
        );
        let replacement_id = cadence.shared_scan_id.expect("new sources get a scan ID");
        assert_ne!(replacement_id, shared_id);
        assert_eq!(
            cadence.next_scan(&[first], true, false, start),
            NativeUsageScan::Scan
        );
        assert!(cadence.shared_scan_id.is_some());
        assert_ne!(cadence.shared_scan_id, Some(replacement_id));
    }

    #[test]
    fn incomplete_native_source_inventory_keeps_candidates_in_a_partial_snapshot() {
        let candidate: ObservedUsageLimitTurn = serde_json::from_value(json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "model": "gpt-test",
            "observedAtMs": 1,
        }))
        .expect("valid observed usage-limit turn fixture");
        let combined = combine_native_usage_limit_snapshots(
            vec![Some(NativeUsageLimitSnapshot {
                candidates: vec![candidate.clone()],
                complete: true,
                ..Default::default()
            })],
            false,
            true,
        )
        .unwrap();

        assert!(!combined.complete);
        assert_eq!(combined.candidates, vec![candidate]);
    }

    #[test]
    fn native_usage_scan_keeps_main_chat_proxy_confirmations_and_peer_conflicts() {
        let confirmation = |thread_id: &str, turn_id: &str, observed_at_ms: i64| {
            serde_json::from_value::<ObservedUsageLimitTurn>(json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "model": "gpt-test",
                "observedAtMs": observed_at_ms,
            }))
            .expect("valid proxy confirmation fixture")
        };
        let first = confirmation("thread-1", "turn-1", 1);
        let unready = UnreadyUsageLimitTurn {
            thread_id: "thread-2".into(),
            turn_id: "turn-2".into(),
            model: None,
            read_at_ms: 3,
        };
        let second = confirmation(&unready.thread_id, &unready.turn_id, 2);
        let interrupted = UnreadyUsageLimitTurn {
            thread_id: "interrupted-thread".into(),
            turn_id: "interrupted-turn".into(),
            model: None,
            read_at_ms: 4,
        };
        let unloaded_failure = UnreadyUsageLimitTurn {
            thread_id: "unloaded-thread".into(),
            turn_id: "unloaded-turn".into(),
            model: None,
            read_at_ms: 5,
        };
        let loadable_interrupted =
            NativeLoadableRecoveryTurn::from_turn_for_test(UnreadyUsageLimitTurn {
                thread_id: "loadable-interrupted-thread".into(),
                turn_id: "loadable-interrupted-turn".into(),
                model: None,
                read_at_ms: 6,
            });
        let loadable_usage_limit =
            NativeLoadableRecoveryTurn::from_turn_for_test(UnreadyUsageLimitTurn {
                thread_id: "loadable-usage-limit-thread".into(),
                turn_id: "loadable-usage-limit-turn".into(),
                model: None,
                read_at_ms: 7,
            });
        let combined = combine_native_usage_limit_snapshots(
            vec![
                Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![first.clone()],
                    complete: true,
                    ..Default::default()
                }),
                Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![second.clone()],
                    unready_turns: vec![unready.clone()],
                    interrupted_turns: vec![interrupted.clone()],
                    loadable_interrupted_turns: vec![loadable_interrupted.clone()],
                    loadable_usage_limit_turns: vec![loadable_usage_limit.clone()],
                    unloaded_failure_turns: vec![unloaded_failure.clone()],
                    conflicting_thread_ids: vec!["thread-1".into()],
                    scan_in_progress: true,
                    ..Default::default()
                }),
            ],
            true,
            true,
        )
        .unwrap();

        assert!(!combined.complete);
        assert!(combined.scan_in_progress);
        assert_eq!(combined.main_chat_proxy_turns, vec![first, second]);
        assert_eq!(combined.unready_turns, vec![unready]);
        assert_eq!(combined.interrupted_turns, vec![interrupted]);
        assert_eq!(
            combined.loadable_interrupted_turns,
            vec![loadable_interrupted]
        );
        assert_eq!(
            combined.loadable_usage_limit_turns,
            vec![loadable_usage_limit]
        );
        assert_eq!(combined.unloaded_failure_turns, vec![unloaded_failure]);
        assert_eq!(combined.conflicting_thread_ids, vec!["thread-1"]);
    }

    #[test]
    fn native_usage_scan_withholds_candidates_only_for_fresh_dissenting_peer_heads() {
        let candidate = |thread_id: &str, turn_id: &str, observed_at_ms: i64| {
            serde_json::from_value::<ObservedUsageLimitTurn>(json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "model": "gpt-test",
                "observedAtMs": observed_at_ms,
            }))
            .unwrap()
        };
        let receipt = |thread_id: &str, turn_id: &str, read_at_ms| UnreadyUsageLimitTurn {
            thread_id: thread_id.into(),
            turn_id: turn_id.into(),
            model: None,
            read_at_ms,
        };
        let head = |thread, turn, at, blocks_same_turn| NativeUsageLimitPeerHead {
            turn: receipt(thread, turn, at),
            blocks_same_turn,
        };
        let newer = candidate("newer", "replacement", 13);
        let older_peer = candidate("older-peer", "candidate", 10);
        let matching = candidate("matching", "candidate", 10);
        let unlisted = candidate("unlisted", "candidate", 10);
        let interrupted = receipt("interrupted", "candidate", 10);
        let loadable = NativeLoadableRecoveryTurn {
            turn: receipt("loadable", "candidate", 10),
            verified_at_ms: 11,
        };
        let reverified = NativeLoadableRecoveryTurn {
            turn: receipt("reverified", "candidate", 10),
            verified_at_ms: 12,
        };
        let still_interrupted = receipt("still-interrupted", "candidate", 10);
        let combined = combine_native_usage_limit_snapshots(
            vec![
                Some(NativeUsageLimitSnapshot {
                    candidates: vec![
                        candidate("active", "candidate", 10),
                        candidate("newer", "candidate", 10),
                        older_peer.clone(),
                        matching.clone(),
                        unlisted.clone(),
                    ],
                    main_chat_proxy_turns: vec![candidate("proxy", "candidate", 10)],
                    interrupted_turns: vec![interrupted.clone(), still_interrupted.clone()],
                    ready_interrupted_turns: vec![interrupted],
                    loadable_interrupted_turns: vec![reverified.clone()],
                    loadable_usage_limit_turns: vec![loadable],
                    current_thread_heads: vec![head("unlisted", "self-only", 11, true)],
                    complete: true,
                    ..Default::default()
                }),
                Some(NativeUsageLimitSnapshot {
                    candidates: vec![newer.clone()],
                    current_thread_heads: vec![
                        head("active", "candidate", 11, true),
                        head("newer", "replacement", 12, false),
                        head("older-peer", "different", 9, true),
                        head("matching", "candidate", 11, false),
                        head("proxy", "replacement", 11, false),
                        head("interrupted", "candidate", 11, true),
                        head("loadable", "replacement", 11, false),
                        head("reverified", "replacement", 11, false),
                        head("still-interrupted", "candidate", 11, false),
                        head("cached-only", "replacement", 11, false),
                    ],
                    scan_in_progress: true,
                    ..Default::default()
                }),
            ],
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            combined.candidates,
            vec![older_peer, matching, unlisted, newer]
        );
        assert!(combined.main_chat_proxy_turns.is_empty());
        assert_eq!(combined.interrupted_turns, vec![still_interrupted]);
        assert!(combined.ready_interrupted_turns.is_empty());
        assert_eq!(combined.loadable_interrupted_turns, vec![reverified]);
        assert!(combined.loadable_usage_limit_turns.is_empty());
        for thread in ["active", "proxy", "interrupted", "loadable"] {
            assert!(combined
                .unready_turns
                .contains(&receipt(thread, "candidate", 11)));
        }
        assert!(combined.current_thread_heads.contains(&head(
            "cached-only",
            "replacement",
            11,
            false
        )));
        assert!(combined.scan_in_progress);
    }

    fn proxy_completion_ticket() -> ProxyUsageLimitTurn {
        ProxyUsageLimitTurn {
            thread_id: "thread-1".into(),
            turn_id: "turn-1".into(),
            observed_at_ms: 1000,
        }
    }

    #[test]
    fn native_usage_scan_retires_exact_completed_ticket_with_fresh_peer_absence() {
        let ticket = proxy_completion_ticket();
        let completion = || NativeUsageLimitSnapshot {
            completed_proxy_turns: vec![ticket.clone(), ticket.clone()],
            complete: true,
            ..Default::default()
        };
        let absence = || NativeUsageLimitSnapshot {
            unlisted_proxy_turns: vec![ticket.clone()],
            complete: true,
            ..Default::default()
        };
        for (first, second) in [
            (completion(), absence()),
            (absence(), completion()),
            (completion(), completion()),
        ] {
            let combined =
                combine_native_usage_limit_snapshots(vec![Some(first), Some(second)], true, true)
                    .unwrap();
            assert!(combined.complete);
            assert_eq!(combined.stale_proxy_turns, vec![ticket.clone()]);
            assert_eq!(combined.blocked_proxy_turns, vec![ticket.clone()]);
        }

        let combined = combine_native_usage_limit_snapshots(
            vec![Some(absence()), Some(absence())],
            true,
            true,
        )
        .unwrap();
        assert!(combined.complete);
        assert!(combined.stale_proxy_turns.is_empty());
        assert!(combined.blocked_proxy_turns.is_empty());
    }

    #[test]
    fn native_usage_scan_withholds_completion_for_dissenting_windows_or_unverified_inventory() {
        let ticket = proxy_completion_ticket();
        let direct = ProxyUsageLimitTurn {
            thread_id: "directly-stale-thread".into(),
            ..ticket.clone()
        };
        let positive: ObservedUsageLimitTurn = serde_json::from_value(json!({
            "threadId": &ticket.thread_id,
            "turnId": &ticket.turn_id,
            "model": "gpt-test",
            "observedAtMs": ticket.observed_at_ms,
        }))
        .unwrap();
        let otherwise_absent = || NativeUsageLimitSnapshot {
            unlisted_proxy_turns: vec![ticket.clone()],
            complete: true,
            ..Default::default()
        };
        let loadable_head = || {
            NativeLoadableRecoveryTurn::from_turn_for_test(UnreadyUsageLimitTurn {
                thread_id: ticket.thread_id.clone(),
                turn_id: ticket.turn_id.clone(),
                model: None,
                read_at_ms: ticket.observed_at_ms + 1,
            })
        };
        let peers = [
            (
                "positive proxy confirmation",
                Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![positive.clone()],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "positive native candidate",
                Some(NativeUsageLimitSnapshot {
                    candidates: vec![positive],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "unready turn",
                Some(NativeUsageLimitSnapshot {
                    unready_turns: vec![UnreadyUsageLimitTurn {
                        thread_id: ticket.thread_id.clone(),
                        turn_id: ticket.turn_id.clone(),
                        model: None,
                        read_at_ms: ticket.observed_at_ms + 1,
                    }],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "interrupted turn",
                Some(NativeUsageLimitSnapshot {
                    interrupted_turns: vec![UnreadyUsageLimitTurn {
                        thread_id: ticket.thread_id.clone(),
                        turn_id: ticket.turn_id.clone(),
                        model: None,
                        read_at_ms: ticket.observed_at_ms + 1,
                    }],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "loadable interrupted turn",
                Some(NativeUsageLimitSnapshot {
                    loadable_interrupted_turns: vec![loadable_head()],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "loadable usage-limit turn",
                Some(NativeUsageLimitSnapshot {
                    loadable_usage_limit_turns: vec![loadable_head()],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "ambiguous thread",
                Some(NativeUsageLimitSnapshot {
                    conflicting_thread_ids: vec![ticket.thread_id.clone()],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "no evidence for the ticket",
                Some(NativeUsageLimitSnapshot {
                    complete: true,
                    ..Default::default()
                }),
                true,
                true,
            ),
            (
                "another turn ID",
                Some(NativeUsageLimitSnapshot {
                    unlisted_proxy_turns: vec![ProxyUsageLimitTurn {
                        turn_id: "another-turn".into(),
                        ..ticket.clone()
                    }],
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            (
                "another observation of the same turn",
                Some(NativeUsageLimitSnapshot {
                    completed_proxy_turns: vec![ProxyUsageLimitTurn {
                        observed_at_ms: ticket.observed_at_ms + 1,
                        ..ticket.clone()
                    }],
                    complete: true,
                    ..Default::default()
                }),
                true,
                true,
            ),
            (
                "incomplete window",
                Some(NativeUsageLimitSnapshot {
                    complete: false,
                    scan_in_progress: true,
                    ..otherwise_absent()
                }),
                true,
                true,
            ),
            ("missing window", None, true, true),
            (
                "incomplete inventory",
                Some(otherwise_absent()),
                false,
                true,
            ),
            ("changed inventory", Some(otherwise_absent()), true, false),
        ];
        for (scenario, peer, enumeration_complete, source_set_complete) in peers {
            let completion = Some(NativeUsageLimitSnapshot {
                completed_proxy_turns: vec![ticket.clone(), ticket.clone()],
                stale_proxy_turns: vec![direct.clone()],
                complete: true,
                ..Default::default()
            });
            let combined = combine_native_usage_limit_snapshots(
                vec![completion, peer],
                enumeration_complete,
                source_set_complete,
            )
            .unwrap();
            assert_eq!(
                combined.stale_proxy_turns,
                vec![direct.clone()],
                "{scenario}"
            );
            assert_eq!(
                combined
                    .blocked_proxy_turns
                    .iter()
                    .filter(|blocked| *blocked == &ticket)
                    .count(),
                1,
                "completion must still veto the exact ticket once: {scenario}"
            );
        }
    }

    #[test]
    fn native_usage_scan_preserves_exact_blockers_from_partial_renderers() {
        let ticket = proxy_completion_ticket();
        let newer_ticket = ProxyUsageLimitTurn {
            observed_at_ms: ticket.observed_at_ms + 1,
            ..ticket.clone()
        };
        let combined = combine_native_usage_limit_snapshots(
            vec![
                Some(NativeUsageLimitSnapshot {
                    blocked_proxy_turns: vec![ticket.clone(), ticket.clone()],
                    complete: false,
                    scan_in_progress: true,
                    ..Default::default()
                }),
                None,
                Some(NativeUsageLimitSnapshot {
                    blocked_proxy_turns: vec![ticket.clone(), newer_ticket.clone()],
                    complete: true,
                    ..Default::default()
                }),
            ],
            true,
            true,
        )
        .unwrap();
        assert!(!combined.complete);
        assert!(combined.stale_proxy_turns.is_empty());
        assert_eq!(combined.blocked_proxy_turns, vec![ticket, newer_ticket]);
    }

    #[test]
    fn native_usage_scan_exact_blocker_does_not_dispute_another_observation() {
        let ticket = proxy_completion_ticket();
        let newer_ticket = ProxyUsageLimitTurn {
            observed_at_ms: ticket.observed_at_ms + 1,
            ..ticket.clone()
        };
        let completion = || NativeUsageLimitSnapshot {
            completed_proxy_turns: vec![ticket.clone(), newer_ticket.clone()],
            complete: true,
            ..Default::default()
        };
        let dissent = || NativeUsageLimitSnapshot {
            blocked_proxy_turns: vec![ticket.clone()],
            unlisted_proxy_turns: vec![ticket.clone(), newer_ticket.clone()],
            complete: true,
            ..Default::default()
        };
        for (first, second) in [(completion(), dissent()), (dissent(), completion())] {
            let combined =
                combine_native_usage_limit_snapshots(vec![Some(first), Some(second)], true, true)
                    .unwrap();
            assert!(combined.complete);
            assert_eq!(combined.stale_proxy_turns, vec![newer_ticket.clone()]);
            assert_eq!(
                combined.blocked_proxy_turns,
                vec![ticket.clone(), newer_ticket.clone()]
            );
        }
    }

    #[test]
    fn native_usage_scan_missing_renderer_results_cannot_verify_a_zero_count() {
        assert_eq!(
            combine_native_usage_limit_snapshots(vec![None, None], true, true),
            None
        );
        assert_eq!(
            combine_native_usage_limit_snapshots(
                vec![
                    None,
                    Some(NativeUsageLimitSnapshot {
                        complete: true,
                        ..Default::default()
                    }),
                ],
                true,
                true,
            ),
            Some(NativeUsageLimitSnapshot::default())
        );
    }

    #[test]
    fn incomplete_native_usage_scan_is_due_again_immediately() {
        let start = Instant::now();
        let mut cadence = NativeUsageScanCadence::default();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];

        assert!(cadence.should_scan(&sources, start));
        assert!(!cadence.should_scan(&sources, start + Duration::from_secs(1)));

        cadence.finish_scan(false);

        assert!(cadence.should_scan(&sources, start + Duration::from_secs(1)));
    }

    #[test]
    fn repeated_incomplete_usage_scans_keep_the_normal_work_bound() {
        let mut cadence = NativeUsageScanCadence::default();
        let sources = ["ws://127.0.0.1:9229/devtools/page/1"];
        let start = Instant::now();
        let mut scans = 0;
        for cycle in 0..=12 {
            let now = start + GUARDIAN_CHECK_INTERVAL * cycle;
            if cadence.should_scan(&sources, now) {
                scans += 1;
                cadence.finish_scan(false);
            }
        }
        assert_eq!(scans, 5);

        let changed = ["ws://127.0.0.1:9229/devtools/page/2"];
        let now = start + GUARDIAN_CHECK_INTERVAL * 13;
        assert!(cadence.should_scan(&changed, now));
        cadence.finish_scan(false);
        assert!(cadence.should_scan(&changed, now + GUARDIAN_CHECK_INTERVAL));
    }

    #[test]
    fn guardian_backs_off_repeated_idle_native_probes_and_recovers_full_cadence() {
        use GuardianCycleState::*;

        let mut cadence = GuardianCadence::default();
        let now = Instant::now();
        let seconds = [
            DesktopMissing,
            DesktopMissing,
            DesktopMissing,
            DesktopMissing,
            VerifiedRendererUnavailable,
            VerifiedRendererUnavailable,
            VerifiedRendererUnavailable,
            VerifiedRendererUnavailable,
            WaitingForRenderer,
            WatchingRenderer,
            WatchingRenderer,
            WatchingRenderer,
            VerifiedRendererUnavailable,
            DesktopMissing,
        ]
        .map(|state| {
            cadence
                .after_cycle(state, PickerManagement::Manage, now)
                .as_secs()
        });

        // No unbounded idle wait or inherited delay after a state transition.
        assert_eq!(seconds, [3, 6, 12, 12, 3, 6, 12, 12, 3, 3, 3, 3, 3, 3]);
    }

    #[test]
    fn guardian_keeps_launch_checks_fast_until_renderer_or_deadline() {
        use GuardianCycleState::*;
        use PickerManagement::*;

        let now = Instant::now();
        let mut cadence = GuardianCadence::default();
        assert_eq!(
            cadence.after_cycle(DesktopLaunched, Manage, now),
            GUARDIAN_LAUNCH_CHECK_INTERVAL
        );
        assert_eq!(
            cadence.after_cycle(DesktopMissing, Manage, now + Duration::from_secs(1)),
            GUARDIAN_LAUNCH_CHECK_INTERVAL
        );
        assert_eq!(
            cadence.after_cycle(
                VerifiedRendererUnavailable,
                Manage,
                now + Duration::from_secs(5)
            ),
            GUARDIAN_LAUNCH_CHECK_INTERVAL
        );
        assert_eq!(
            cadence.after_cycle(
                VerifiedRendererUnavailable,
                Manage,
                now + GUARDIAN_LAUNCH_CHECK_WINDOW
            ),
            GUARDIAN_CHECK_INTERVAL
        );

        cadence.after_cycle(DesktopLaunched, Manage, now);
        assert_eq!(
            cadence.after_cycle(WatchingRenderer, Manage, now + Duration::from_secs(1)),
            GUARDIAN_CHECK_INTERVAL
        );
        assert_eq!(
            cadence.after_cycle(
                VerifiedRendererUnavailable,
                Manage,
                now + Duration::from_secs(2)
            ),
            GUARDIAN_CHECK_INTERVAL
        );

        cadence.after_cycle(DesktopLaunched, Manage, now);
        assert_eq!(
            cadence.after_cycle(
                DesktopMissing,
                ReleaseRestoredPicker,
                now + Duration::from_secs(1)
            ),
            GUARDIAN_CHECK_INTERVAL
        );
    }

    #[test]
    fn guardian_coalesces_takeover_repair_requests_and_cancels_them_when_disabled() {
        let handle = GuardianHandle::for_test(false);
        let mut wake = handle.picker_repair.subscribe();

        handle.request_model_picker_repair();
        assert!(!wake.has_changed().unwrap());
        handle.set_model_picker_management(true);
        assert!(!wake.has_changed().unwrap());

        handle.request_model_picker_repair();
        assert!(wake.has_changed().unwrap());
        assert!(*wake.borrow_and_update());
        handle.request_model_picker_repair();
        assert!(!wake.has_changed().unwrap());
        assert!(take_picker_repair_request(&handle.picker_repair));
        assert!(!take_picker_repair_request(&handle.picker_repair));

        handle.request_model_picker_repair();
        handle.set_model_picker_management(false);
        assert!(!take_picker_repair_request(&handle.picker_repair));
    }

    #[test]
    fn guardian_reports_new_catalog_failures_without_repeating_a_steady_warning() {
        let mut status = CodexGuardianStatus {
            active: true,
            codex_running: true,
            cdp_available: true,
            desktop_connection_state: CodexDesktopConnectionState::Connected,
            injected_target_count: 1,
            injected: true,
            picker_ready_target_count: 1,
            picker_status: CodexModelPickerReadiness::Ready,
            picker_diagnostics: Some(CodexModelPickerDiagnosticsCounts::default()),
            composer_effort_options: Some(observed_composer_options(&["high", "max"])),
            picker_verification_issues: vec!["stale".into()],
            last_event: "Verified".into(),
            message: "Picker is ready".into(),
        };

        assert!(report_catalog_load_failure(&mut status, "invalid JSON"));
        assert!(!report_catalog_load_failure(&mut status, "invalid JSON"));
        assert_eq!(status.picker_ready_target_count, 0);
        assert_eq!(status.picker_status, CodexModelPickerReadiness::Unverified);
        assert!(status.picker_diagnostics.is_none());
        assert!(status.composer_effort_options.is_none());
        assert!(status.picker_verification_issues.is_empty());
        assert!(status.message.contains("invalid JSON"));
        assert!(report_catalog_load_failure(&mut status, "catalog missing"));
        assert!(!report_catalog_load_failure(&mut status, "catalog missing"));

        status.last_event = "Verified".into();
        assert!(report_catalog_load_failure(&mut status, "catalog missing"));
    }

    #[tokio::test]
    async fn unmanaged_catalog_release_clears_previous_guardian_ownership() {
        let inner = Arc::new(Mutex::new(GuardianInner {
            injected_target_urls: vec!["previous-renderer".to_string()],
            injected_catalog_fingerprint: Some("previous-catalog".to_string()),
            inject_generation: 7,
            last_picker_readiness_signature: Some("previous-readiness".to_string()),
            native_usage_scan: NativeUsageScanCadence::default(),
        }));
        let status = Arc::new(Mutex::new(CodexGuardianStatus {
            active: true,
            codex_running: true,
            cdp_available: true,
            desktop_connection_state: CodexDesktopConnectionState::Connected,
            injected_target_count: 1,
            injected: true,
            picker_ready_target_count: 1,
            picker_status: CodexModelPickerReadiness::Ready,
            picker_diagnostics: Some(CodexModelPickerDiagnosticsCounts::default()),
            composer_effort_options: Some(observed_composer_options(&["high", "max"])),
            picker_verification_issues: vec!["native_visibility_unverified".to_string()],
            last_event: "previous injection".to_string(),
            message: "previous managed catalog".to_string(),
        }));

        release_unmanaged_picker(&[], Some("openai"), &status, &inner).await;

        let guard = inner.lock().await;
        assert!(guard.injected_target_urls.is_empty());
        assert!(guard.injected_catalog_fingerprint.is_none());
        assert_eq!(guard.inject_generation, 7);
        let current = status.lock().await;
        assert!(!current.injected);
        assert_eq!(current.injected_target_count, 0);
        assert_eq!(current.picker_ready_target_count, 0);
        assert_eq!(
            current.picker_status,
            CodexModelPickerReadiness::NotRequired
        );
        let serialized = serde_json::to_value(&*current).expect("serialize guardian status");
        assert_eq!(serialized["pickerReadyTargetCount"], 0);
        assert_eq!(serialized["pickerStatus"], "not_required");
        assert_eq!(serialized["pickerDiagnostics"], serde_json::Value::Null);
        assert_eq!(serialized["composerEffortOptions"], serde_json::Value::Null);
        assert_eq!(serialized["pickerVerificationIssues"], json!([]));
        assert!(guard.last_picker_readiness_signature.is_none());
        assert!(current.active);
        assert!(current.codex_running);
        assert!(current.cdp_available);
    }

    #[tokio::test]
    async fn native_usage_refresh_batches_requests_before_discovery() {
        let (handle, _shutdown) = GuardianHandle::new(false);
        let pending = &handle.native_usage_refresh;
        let first = handle.request_native_usage_scan();
        let second = handle.request_native_usage_scan();
        let scanning = take_native_usage_refresh(pending).unwrap();
        assert!(pending.borrow().is_none());

        let later = handle.request_native_usage_scan();
        tokio::pin!(later);
        scanning.send_replace(Some(Ok(())));
        assert_eq!(first.await, Ok(()));
        assert_eq!(second.await, Ok(()));
        assert!(futures::poll!(later.as_mut()).is_pending());

        let next = take_native_usage_refresh(pending).unwrap();
        next.send_replace(Some(Ok(())));
        assert_eq!(later.await, Ok(()));
        assert!(pending.borrow().is_none());
    }

    #[tokio::test]
    async fn native_usage_refresh_preserves_the_result_of_each_scan_for_delayed_waiters() {
        let (handle, _shutdown) = GuardianHandle::new(false);
        let pending = &handle.native_usage_refresh;
        let first = handle.request_native_usage_scan();
        let scanning = take_native_usage_refresh(pending).unwrap();
        let later = handle.request_native_usage_scan();
        scanning.send_replace(Some(Err(NativeUsageRefreshError::DesktopNotLinked)));
        drop(scanning);
        let next = take_native_usage_refresh(pending).unwrap();
        next.send_replace(Some(Ok(())));
        drop(next);

        assert_eq!(first.await, Err(NativeUsageRefreshError::DesktopNotLinked));
        assert_eq!(later.await, Ok(()));
    }

    #[tokio::test]
    async fn native_usage_refresh_reports_unavailable_when_no_renderer_was_verified() {
        let (handle, _shutdown) = GuardianHandle::new(false);
        let request = handle.request_native_usage_scan();
        let pending = &handle.native_usage_refresh;
        let failed = take_native_usage_refresh(pending).unwrap();
        failed.send_replace(Some(Err(NativeUsageRefreshError::ObserverUnavailable)));
        assert_eq!(
            request.await,
            Err(NativeUsageRefreshError::ObserverUnavailable)
        );

        let retry = handle.request_native_usage_scan();
        let next = take_native_usage_refresh(pending).unwrap();
        next.send_replace(Some(Ok(())));
        assert_eq!(retry.await, Ok(()));
    }

    #[tokio::test]
    async fn native_usage_refresh_reports_connecting_and_retains_the_last_verified_sources() {
        let now = Instant::now();
        let sources = ["ws://127.0.0.1:15731/devtools/page/1"];
        let mut native_usage_scan = NativeUsageScanCadence::default();
        assert_eq!(
            native_usage_scan.next_scan(&sources, true, false, now),
            NativeUsageScan::Scan
        );
        native_usage_scan.finish_scan(true);
        let inner = Arc::new(Mutex::new(GuardianInner {
            injected_target_urls: Vec::new(),
            injected_catalog_fingerprint: None,
            inject_generation: 0,
            last_picker_readiness_signature: None,
            native_usage_scan,
        }));
        let (_stop, shutdown) = watch::channel(false);
        let (refresh, result) = watch::channel(None);
        let state = CodexDesktopConnectionState::from_discovery(false, Some(15731), false);

        scan_native_usage_limit_sources(
            &inner,
            &shutdown,
            &[],
            false,
            state,
            false,
            Some(&refresh),
        )
        .await;

        assert_eq!(
            *result.borrow(),
            Some(Err(NativeUsageRefreshError::DesktopConnecting))
        );
        assert_eq!(
            inner.lock().await.native_usage_scan.source_signature,
            vec![sources[0].to_string()]
        );
    }

    #[test]
    fn desktop_connection_requires_complete_discovery_before_reporting_no_listener() {
        use CodexDesktopConnectionState::*;

        for (has_renderer, pending_port, complete, expected, serialized) in [
            (false, None, false, Unconfirmed, "unconfirmed"),
            (false, None, true, NoListener, "noListener"),
            (false, Some(15731), false, Connecting, "connecting"),
            (true, Some(15731), false, Connected, "connected"),
        ] {
            let state =
                CodexDesktopConnectionState::from_discovery(has_renderer, pending_port, complete);
            assert_eq!(state, expected);
            assert_eq!(serde_json::to_value(state).unwrap(), json!(serialized));
        }
        assert_eq!(serde_json::to_value(Closed).unwrap(), json!("closed"));
    }

    #[tokio::test]
    async fn guardian_reuses_verified_cdp_discovery_without_a_separate_process_query() {
        use CodexDesktopConnectionState::*;

        for (has_renderer, pending_port, expected) in [
            (true, None, Connected),
            (true, Some(9230), Connected),
            (false, Some(9229), Connecting),
        ] {
            let mut discovery = CodexCdpDiscovery::default();
            discovery.pending_port = pending_port;
            if has_renderer {
                discovery.pages_by_port.push((
                    9229,
                    vec![CdpTarget {
                        id: "verified-page".into(),
                        target_type: "page".into(),
                        title: "Codex".into(),
                        url: "app://-/index.html".into(),
                        web_socket_debugger_url: Some(
                            "ws://127.0.0.1:9229/devtools/page/verified-page".into(),
                        ),
                        source_endpoint: Some(std::net::Ipv4Addr::LOCALHOST.into()),
                    }],
                ));
            }
            let process_queries = std::cell::Cell::new(0);
            let (connection, discovery) = discover_guardian_desktop(
                true,
                || std::future::ready(discovery),
                || {
                    process_queries.set(process_queries.get() + 1);
                    std::future::ready(Err(()))
                },
            )
            .await
            .expect("verified listener ownership is enough");

            assert_eq!(connection, expected);
            assert_eq!(discovery.pages_by_port.len(), usize::from(has_renderer));
            assert_eq!(discovery.pending_port, pending_port);
            assert_eq!(process_queries.get(), 0);
        }
    }

    #[tokio::test]
    async fn guardian_checks_process_state_when_no_cdp_listener_was_verified() {
        use CodexDesktopConnectionState::*;

        for (complete, discovered_state) in [(true, NoListener), (false, Unconfirmed)] {
            for (process, expected) in [
                (
                    Ok(Some(std::path::PathBuf::from("Codex.exe"))),
                    Ok(discovered_state),
                ),
                (Ok(None), Ok(Closed)),
                (Err(()), Err(())),
            ] {
                let mut discovery = CodexCdpDiscovery::default();
                discovery.complete = complete;
                let process_queries = std::cell::Cell::new(0);
                let connection = discover_guardian_desktop(
                    true,
                    || std::future::ready(discovery),
                    || {
                        process_queries.set(process_queries.get() + 1);
                        std::future::ready(process.clone())
                    },
                )
                .await
                .map(|(state, _)| state);

                assert_eq!(connection, expected);
                assert_eq!(process_queries.get(), 1);
            }
        }
    }

    #[tokio::test]
    async fn guardian_skips_unix_listener_probes_when_desktop_is_closed_or_unconfirmed() {
        use CodexDesktopConnectionState::Closed;

        for (process, expected) in [(Ok(None), Ok(Closed)), (Err(()), Err(()))] {
            let listener_probes = std::cell::Cell::new(0);
            let connection = discover_guardian_desktop(
                false,
                || {
                    listener_probes.set(listener_probes.get() + 1);
                    std::future::ready(CodexCdpDiscovery::default())
                },
                || std::future::ready(process.clone()),
            )
            .await;
            assert_eq!(connection.map(|(state, _)| state), expected);
            assert_eq!(listener_probes.get(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_usage_refresh_reports_a_distinct_timeout() {
        let (handle, _shutdown) = GuardianHandle::new(false);

        assert_eq!(
            handle.request_native_usage_scan().await,
            Err(NativeUsageRefreshError::ScanTimedOut)
        );
        assert!(handle.native_usage_refresh.borrow().is_some());
    }

    #[test]
    fn native_usage_refresh_errors_use_stable_ipc_codes() {
        for (error, code) in [
            (NativeUsageRefreshError::ScanTimedOut, "scanTimedOut"),
            (NativeUsageRefreshError::ObserverStopped, "observerStopped"),
            (
                NativeUsageRefreshError::ObserverUnavailable,
                "observerUnavailable",
            ),
            (
                NativeUsageRefreshError::DesktopNotRunning,
                "desktopNotRunning",
            ),
            (
                NativeUsageRefreshError::DesktopNotLinked,
                "desktopNotLinked",
            ),
            (
                NativeUsageRefreshError::DesktopConnecting,
                "desktopConnecting",
            ),
        ] {
            assert_eq!(serde_json::to_value(error).unwrap(), json!(code));
        }
    }

    #[tokio::test]
    async fn native_usage_refresh_stops_waiting_on_guardian_shutdown() {
        let (handle, shutdown) = GuardianHandle::new(false);
        let waiter = handle.request_native_usage_scan();
        tokio::pin!(waiter);
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        let refresh = take_native_usage_refresh(&handle.native_usage_refresh).unwrap();

        handle.shutdown_tx.send(true).expect("signal shutdown");
        publish_native_usage_limit_candidates(
            &shutdown,
            Ok(NativeUsageLimitSnapshot::default()),
            Some(&refresh),
        );

        assert_eq!(waiter.await, Err(NativeUsageRefreshError::ObserverStopped));
        assert!(refresh.borrow().is_none());
    }

    fn observed_target(
        id: &str,
        current: bool,
        picker_status: CodexModelPickerReadiness,
        app_server_ready: bool,
    ) -> (String, CodexRendererCompatibilityObservation) {
        (
            id.to_string(),
            CodexRendererCompatibilityObservation {
                current,
                picker_status,
                app_server_ready,
                picker_diagnostics: Some(CodexModelPickerDiagnosticsCounts {
                    picker_observer_count: 1,
                    success_observer_count: 1,
                    ..Default::default()
                }),
                composer_effort_options: None,
                picker_verification_issues: Vec::new(),
            },
        )
    }

    fn observed_composer_options(efforts: &[&str]) -> CodexComposerEffortOptions {
        CodexComposerEffortOptions {
            model: "relay".into(),
            efforts: efforts.iter().map(|effort| (*effort).into()).collect(),
            catalog_declares_max: true,
        }
    }

    #[tokio::test]
    async fn guardian_reports_fresh_composer_options_and_clears_them_when_they_disappear() {
        let (handle, _shutdown) = GuardianHandle::new(true);
        let mut first = observed_target("first", true, CodexModelPickerReadiness::Ready, false);
        let mut stale = observed_target("stale", false, CodexModelPickerReadiness::Ready, false);
        first.1.composer_effort_options = Some(observed_composer_options(&["low", "high"]));
        stale.1.composer_effort_options = Some(observed_composer_options(&["low", "high", "max"]));

        let mut status = handle.status.lock().await;
        let observed = summarize_renderer_observations(vec![first.clone(), stale.clone()]);
        apply_renderer_observation(&mut status, &observed);
        let wire_status = serde_json::to_value(&*status).expect("serialize current status");
        assert_eq!(
            wire_status["composerEffortOptions"],
            json!({"model": "relay", "efforts": ["low", "high"], "catalogDeclaresMax": true})
        );

        first.1.composer_effort_options = None;
        let unobserved = summarize_renderer_observations(vec![first, stale]);
        apply_renderer_observation(&mut status, &unobserved);
        assert!(status.injected);
        assert!(status.composer_effort_options.is_none());
    }

    #[test]
    fn guardian_withholds_conflicting_fresh_composer_options() {
        let mut first = observed_target("first", true, CodexModelPickerReadiness::Ready, false);
        let mut second = observed_target("second", true, CodexModelPickerReadiness::Ready, false);
        first.1.composer_effort_options = Some(observed_composer_options(&["high", "max"]));
        second.1.composer_effort_options = first.1.composer_effort_options.clone();
        let agreed = summarize_renderer_observations(vec![first.clone(), second.clone()]);
        assert_eq!(
            agreed.composer_effort_options,
            first.1.composer_effort_options
        );

        second.1.composer_effort_options = Some(observed_composer_options(&["high"]));
        let conflict = summarize_renderer_observations(vec![first, second]);
        assert_eq!(conflict.picker_status, CodexModelPickerReadiness::Ready);
        assert!(conflict.composer_effort_options.is_none());
    }

    #[test]
    fn guardian_withholds_composer_options_when_a_current_target_is_unobserved() {
        let mut observed =
            observed_target("observed", true, CodexModelPickerReadiness::Ready, false);
        let unobserved =
            observed_target("unobserved", true, CodexModelPickerReadiness::Ready, false);
        observed.1.composer_effort_options = Some(observed_composer_options(&["high", "max"]));

        let summary = summarize_renderer_observations(vec![observed, unobserved]);
        assert!(summary.composer_effort_options.is_none());
    }

    #[test]
    fn guardian_does_not_reinject_current_runtime_while_picker_discovery_is_pending() {
        let pending = observed_target("pending", true, CodexModelPickerReadiness::Pending, false);
        let ready = observed_target("ready", true, CodexModelPickerReadiness::Ready, true);
        let probes = vec![("pending", Some(pending.1)), ("ready", Some(ready.1))];
        assert!(renderer_install_targets(&probes, &[]).is_empty());
        let observations = summarize_renderer_probes(probes);
        assert_eq!(observations.installed_target_urls, vec!["pending", "ready"]);
        assert_eq!(observations.picker_ready_target_count, 1);
        assert_eq!(
            observations.picker_status,
            CodexModelPickerReadiness::Pending
        );
    }

    #[test]
    fn guardian_aggregate_never_hides_failed_or_stale_targets_behind_a_ready_target() {
        for (current, picker_status, expected) in [
            (
                true,
                CodexModelPickerReadiness::Error,
                CodexModelPickerReadiness::Error,
            ),
            (
                true,
                CodexModelPickerReadiness::Mismatch,
                CodexModelPickerReadiness::Mismatch,
            ),
            (
                false,
                CodexModelPickerReadiness::Ready,
                CodexModelPickerReadiness::Unverified,
            ),
        ] {
            let observations = summarize_renderer_observations(vec![
                observed_target("ready", true, CodexModelPickerReadiness::Ready, true),
                observed_target("other", current, picker_status, true),
            ]);
            assert_eq!(observations.picker_ready_target_count, 1);
            assert_eq!(observations.picker_status, expected);
        }
    }

    #[test]
    fn guardian_accepts_current_cache_only_picker_proof() {
        let observations = summarize_renderer_observations(vec![observed_target(
            "cache-only",
            true,
            CodexModelPickerReadiness::Ready,
            false,
        )]);
        assert_eq!(observations.installed_target_urls, vec!["cache-only"]);
        assert_eq!(observations.picker_status, CodexModelPickerReadiness::Ready);
        assert_eq!(observations.picker_ready_target_count, 1);
    }

    #[test]
    fn guardian_never_invents_ready_from_pending_or_zero_targets() {
        let observations = summarize_renderer_observations(vec![observed_target(
            "pending-cache-discovery",
            true,
            CodexModelPickerReadiness::Pending,
            false,
        )]);
        assert_eq!(
            observations.picker_status,
            CodexModelPickerReadiness::Pending
        );
        assert_eq!(observations.picker_ready_target_count, 0);
        let no_targets = summarize_renderer_observations(Vec::new());
        assert_eq!(
            no_targets.picker_status,
            CodexModelPickerReadiness::Unverified
        );
        assert_eq!(no_targets.picker_ready_target_count, 0);
        let mixed = summarize_renderer_observations(vec![
            observed_target("ready", true, CodexModelPickerReadiness::Ready, true),
            observed_target("empty", true, CodexModelPickerReadiness::NotRequired, false),
        ]);
        assert_eq!(mixed.picker_status, CodexModelPickerReadiness::Unverified);
        assert_eq!(mixed.picker_ready_target_count, 1);
        let empty = summarize_renderer_observations(vec![observed_target(
            "empty",
            true,
            CodexModelPickerReadiness::NotRequired,
            false,
        )]);
        assert_eq!(empty.picker_status, CodexModelPickerReadiness::NotRequired);
        assert_eq!(empty.picker_ready_target_count, 0);
    }

    #[test]
    fn guardian_aggregate_accepts_authoritative_empty_catalog() {
        let mut without_observer =
            observed_target("empty", true, CodexModelPickerReadiness::NotRequired, false);
        without_observer.1.picker_diagnostics = Some(CodexModelPickerDiagnosticsCounts::default());
        let ready = observed_target("ready", true, CodexModelPickerReadiness::Ready, true);
        let summarize = |other| summarize_renderer_observations(vec![ready.clone(), other]);
        let summary = summarize(without_observer.clone());

        assert_eq!(
            summary.picker_status,
            CodexModelPickerReadiness::NotRequired
        );
        assert_eq!(summary.installed_target_urls, ["ready", "empty"]);
        assert_eq!(summary.picker_ready_target_count, 1);
        assert!(summary.picker_verification_issues.is_empty());
        assert_eq!(
            summary.picker_diagnostics.unwrap().success_observer_count,
            1
        );

        let mut pending_observer = without_observer.clone();
        pending_observer.1.picker_diagnostics = Some(CodexModelPickerDiagnosticsCounts {
            picker_observer_count: 1,
            pending_observer_count: 1,
            ..Default::default()
        });
        let pending = summarize(pending_observer);
        assert_eq!(pending.picker_status, CodexModelPickerReadiness::Unverified);
        assert_eq!(pending.picker_verification_issues, ["observer_pending"]);

        let mut unavailable = without_observer.clone();
        unavailable.1.picker_diagnostics = None;
        assert_eq!(
            summarize(unavailable).picker_status,
            CodexModelPickerReadiness::Unverified
        );

        let mismatched = summarize_renderer_observations(vec![
            ready,
            without_observer,
            observed_target("mismatch", true, CodexModelPickerReadiness::Mismatch, true),
        ]);
        assert_eq!(
            mismatched.picker_status,
            CodexModelPickerReadiness::Mismatch
        );
    }

    #[test]
    fn guardian_exposes_native_visibility_uncertainty_without_reinstalling() {
        let (id, mut observation) =
            observed_target("current", true, CodexModelPickerReadiness::Unverified, true);
        observation.picker_diagnostics = Some(CodexModelPickerDiagnosticsCounts {
            picker_observer_count: 3,
            success_observer_count: 3,
            native_visibility_unverified_observer_count: 3,
            selected_max_model_count: 13,
            selected_ultra_model_count: 13,
            ..Default::default()
        });
        observation.picker_verification_issues = vec!["native_visibility_unverified".to_string()];
        let summary = summarize_renderer_observations(vec![(id, observation)]);
        assert_eq!(summary.installed_target_urls.len(), 1);
        assert_eq!(summary.picker_ready_target_count, 0);
        assert_eq!(summary.picker_status, CodexModelPickerReadiness::Unverified);
        assert_eq!(
            summary.picker_verification_issues,
            vec!["native_visibility_unverified"]
        );
        let counts = summary.picker_diagnostics.as_ref().expect("fresh counts");
        assert_eq!(counts.picker_observer_count, 3);
        assert_eq!(counts.success_observer_count, 3);
        assert_eq!(counts.native_visibility_unverified_observer_count, 3);
        assert_eq!(counts.selected_max_model_count, 13);
    }

    #[test]
    fn guardian_preserves_boolean_control_evidence_from_only_current_targets() {
        let (first_id, mut first) =
            observed_target("first", true, CodexModelPickerReadiness::Unverified, true);
        first.picker_diagnostics = Some(CodexModelPickerDiagnosticsCounts {
            picker_observer_count: 3,
            success_observer_count: 3,
            boolean_control_unverified_model_count: 2,
            boolean_control_ready_model_count: 1,
            ..Default::default()
        });
        let (second_id, mut second) =
            observed_target("second", true, CodexModelPickerReadiness::Ready, false);
        second.picker_diagnostics = Some(CodexModelPickerDiagnosticsCounts {
            picker_observer_count: 1,
            success_observer_count: 1,
            boolean_control_ready_model_count: 4,
            ..Default::default()
        });
        let (stale_id, mut stale) =
            observed_target("stale", false, CodexModelPickerReadiness::Ready, true);
        stale.picker_diagnostics = Some(CodexModelPickerDiagnosticsCounts {
            boolean_control_unverified_model_count: 100,
            boolean_control_ready_model_count: 100,
            ..Default::default()
        });
        let summary = summarize_renderer_observations(vec![
            (first_id, first),
            (second_id, second),
            (stale_id, stale),
        ]);
        let counts = summary.picker_diagnostics.as_ref().expect("current counts");
        assert_eq!(counts.picker_observer_count, 4);
        assert_eq!(counts.boolean_control_unverified_model_count, 2);
        assert_eq!(counts.boolean_control_ready_model_count, 5);
        assert_eq!(summary.picker_status, CodexModelPickerReadiness::Unverified);
        assert_eq!(summary.picker_ready_target_count, 1);
        assert_eq!(
            summary.picker_verification_issues,
            vec!["runtime_not_current", "boolean_control_unverified"]
        );

        let (id, mut inconsistent_ready) =
            observed_target("inconsistent", true, CodexModelPickerReadiness::Ready, true);
        inconsistent_ready
            .picker_diagnostics
            .as_mut()
            .unwrap()
            .boolean_control_unverified_model_count = 1;
        let summary = summarize_renderer_observations(vec![(id, inconsistent_ready)]);
        assert_eq!(summary.picker_status, CodexModelPickerReadiness::Unverified);
        assert_eq!(summary.picker_ready_target_count, 0);
        assert_eq!(
            summary.picker_verification_issues,
            vec!["boolean_control_unverified"]
        );
    }

    #[test]
    fn guardian_old_native_without_diagnostics_cannot_claim_ready() {
        let (id, mut observation) =
            observed_target("legacy", true, CodexModelPickerReadiness::Ready, true);
        observation.picker_diagnostics = None;
        let summary = summarize_renderer_observations(vec![(id, observation)]);
        assert_eq!(summary.picker_status, CodexModelPickerReadiness::Unverified);
        assert_eq!(summary.picker_ready_target_count, 0);
        assert!(summary.picker_diagnostics.is_none());
        assert_eq!(
            summary.picker_verification_issues,
            vec!["diagnostics_unavailable"]
        );
    }

    #[test]
    fn guardian_issues_are_allowlisted_deduplicated_and_order_independent() {
        let (id_a, mut a) = observed_target("a", true, CodexModelPickerReadiness::Unverified, true);
        a.picker_verification_issues = vec![
            "native_visibility_unverified".to_string(),
            "observer_pending".to_string(),
            "unrecognized_detail".to_string(),
        ];
        let (id_b, mut b) = observed_target("b", true, CodexModelPickerReadiness::Mismatch, false);
        b.picker_verification_issues = vec![
            "effort_mismatch".to_string(),
            "observer_pending".to_string(),
        ];
        let first = summarize_renderer_observations(vec![
            (id_a.clone(), a.clone()),
            (id_b.clone(), b.clone()),
        ]);
        let reversed = summarize_renderer_observations(vec![(id_b, b), (id_a, a)]);
        assert_eq!(
            first.picker_verification_issues,
            vec![
                "observer_pending",
                "native_visibility_unverified",
                "effort_mismatch"
            ]
        );
        assert_eq!(
            first.picker_verification_issues,
            reversed.picker_verification_issues
        );
        assert_eq!(
            first
                .picker_diagnostics
                .as_ref()
                .expect("counts")
                .picker_observer_count,
            2
        );
        assert_eq!(first.picker_ready_target_count, 0);
        assert_eq!(first.picker_status, CodexModelPickerReadiness::Mismatch);
        assert_eq!(
            picker_readiness_signature(&first),
            picker_readiness_signature(&reversed)
        );
    }

    #[test]
    fn guardian_readiness_logging_is_transition_only_and_ignores_target_identity() {
        let mut inner = GuardianInner {
            injected_target_urls: Vec::new(),
            injected_catalog_fingerprint: None,
            inject_generation: 0,
            last_picker_readiness_signature: None,
            native_usage_scan: NativeUsageScanCadence::default(),
        };
        let mut observation = summarize_renderer_observations(vec![observed_target(
            "a",
            true,
            CodexModelPickerReadiness::Ready,
            false,
        )]);
        assert!(record_picker_readiness_transition(&mut inner, &observation));
        assert!(!record_picker_readiness_transition(
            &mut inner,
            &observation
        ));
        observation.installed_target_urls = vec!["different-target".to_string()];
        assert!(!record_picker_readiness_transition(
            &mut inner,
            &observation
        ));
        observation.picker_status = CodexModelPickerReadiness::Pending;
        assert!(record_picker_readiness_transition(&mut inner, &observation));
        observation.picker_verification_issues = vec!["observer_pending".to_string()];
        assert!(record_picker_readiness_transition(&mut inner, &observation));
        observation
            .picker_diagnostics
            .as_mut()
            .expect("counts")
            .pending_observer_count = 1;
        assert!(record_picker_readiness_transition(&mut inner, &observation));
        assert!(!record_picker_readiness_transition(
            &mut inner,
            &observation
        ));
    }

    #[test]
    fn renderer_observation_message_names_native_pending_work_separately() {
        let mut observation = RendererTargetsObservation {
            installed_target_urls: vec!["renderer".into()],
            picker_ready_target_count: 0,
            picker_status: CodexModelPickerReadiness::Pending,
            picker_diagnostics: Some(CodexModelPickerDiagnosticsCounts {
                picker_observer_count: 1,
                success_observer_count: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        let message = renderer_observation_message(&observation);
        assert!(message.contains("查询已完成读取"));
        assert!(message.contains("原生菜单可见性和所有权状态"));
        assert!(!message.contains("继续检查查询状态"));

        observation.picker_verification_issues = vec!["observer_pending".into()];
        let message = renderer_observation_message(&observation);
        assert!(message.contains("继续检查查询状态"));
    }

    #[test]
    fn guardian_selects_new_and_stale_renderers_but_preserves_current_renderers() {
        let stale = observed_target("stale", false, CodexModelPickerReadiness::Unverified, false);
        let current = observed_target("current", true, CodexModelPickerReadiness::Ready, true);
        let probes = vec![
            ("stale", Some(stale.1)),
            ("current", Some(current.1)),
            ("unreadable", None),
            ("new", None),
        ];
        let previous = ["stale".to_string(), "unreadable".to_string()];
        assert_eq!(
            renderer_install_targets(&probes, &previous),
            ["stale", "new"]
        );
        // Evidence for an older catalog cannot justify skipping an unreadable destination.
        assert_eq!(
            renderer_install_targets(&probes, &[]),
            ["stale", "unreadable", "new"]
        );
    }

    /// One CDP websocket connection per probe. Each entry supplies the raw
    /// Runtime.evaluate result envelope, or `None` for a protocol error.
    async fn spawn_renderer_probe_server(
        probes: Vec<Option<serde_json::Value>>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake CDP listener");
        let address = listener.local_addr().expect("fake CDP address");
        let server = tokio::spawn(async move {
            for probe in probes {
                let (stream, _) = listener.accept().await.expect("accept CDP connection");
                let mut socket = accept_async(stream).await.expect("accept CDP websocket");
                while let Some(message) = socket.next().await {
                    let message = message.expect("read CDP request");
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: serde_json::Value =
                        serde_json::from_str(text.as_str()).expect("parse CDP request");
                    let evaluating = request["method"] == "Runtime.evaluate";
                    let response = if evaluating {
                        // Borrow: the same probe serves the preceding
                        // Runtime.enable round trip without being consumed.
                        match &probe {
                            Some(result) => json!({
                                "id": request["id"],
                                "result": result
                            }),
                            None => json!({
                                "id": request["id"],
                                "error": {"code": -32000, "message": "renderer unavailable"}
                            }),
                        }
                    } else {
                        json!({"id": request["id"], "result": {}})
                    };
                    socket
                        .send(Message::Text(response.to_string().into()))
                        .await
                        .expect("send CDP response");
                    if evaluating {
                        break;
                    }
                }
            }
        });
        (address, server)
    }

    fn probe_result(value: serde_json::Value) -> serde_json::Value {
        json!({"result": {"type": "object", "value": value}})
    }

    fn pending_probe() -> serde_json::Value {
        probe_result(json!({
            "current": true,
            "pickerStatus": "pending",
            "appServerReady": false
        }))
    }

    fn stale_probe() -> serde_json::Value {
        probe_result(json!({
            "current": false,
            "pickerStatus": "unverified",
            "appServerReady": false,
            "pickerVerificationIssues": ["runtime_not_current"]
        }))
    }

    fn ready_probe() -> serde_json::Value {
        probe_result(json!({
            "current": true,
            "pickerStatus": "ready",
            "appServerReady": true,
            "pickerDiagnostics": {
                "pickerObserverCount": 1,
                "successObserverCount": 1,
                "errorObserverCount": 0,
                "pendingObserverCount": 0,
                "unsupportedObserverCount": 0,
                "unreadableObserverCount": 0,
                "nativeVisibilityUnverifiedObserverCount": 0,
                "effortMismatchCount": 0,
                "flagMismatchCount": 0,
                "missingMaxModelCount": 0,
                "missingUltraModelCount": 0,
                "selectedMaxModelCount": 0,
                "selectedUltraModelCount": 0
            }
        }))
    }

    fn renderer_targets(address: std::net::SocketAddr, ids: &[&str]) -> Vec<String> {
        ids.iter()
            .map(|id| format!("ws://{address}/devtools/page/{id}"))
            .collect()
    }

    #[tokio::test]
    async fn guardian_selects_only_the_stale_renderer_on_a_shared_port() {
        let (address, server) =
            spawn_renderer_probe_server(vec![Some(pending_probe()), Some(stale_probe()), None])
                .await;
        let targets = renderer_targets(address, &["current", "reloaded", "unreachable"]);
        let catalog = CodexModelCatalogProjection::empty();

        let urls: Vec<_> = targets.iter().map(String::as_str).collect();
        let probe_script = codex_renderer_compatibility_probe_script(&catalog);
        let probes = probe_renderer_targets(&urls, &probe_script).await;
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("all renderer probes must finish")
            .expect("complete fake CDP server");

        assert_eq!(renderer_install_targets(&probes, &targets), [urls[1]]);
        let observations = summarize_renderer_probes(probes);
        assert_eq!(observations.installed_target_urls, [urls[0]]);
        assert_eq!(observations.unverified_target_urls, [urls[2]]);
        assert_eq!(observations.picker_ready_target_count, 0);
        assert_eq!(
            observations.picker_status,
            CodexModelPickerReadiness::Unverified
        );
    }

    #[tokio::test]
    async fn guardian_does_not_reinstall_the_runtime_when_only_a_probe_failed() {
        let (address, server) = spawn_renderer_probe_server(vec![
            Some(pending_probe()),
            None,
            Some(json!({
                "result": {"type": "object", "subtype": "error"},
                "exceptionDetails": {"text": "redacted fixture exception"}
            })),
            Some(json!({"result": {"type": "undefined"}})),
            Some(probe_result(json!({"current": true}))),
        ])
        .await;
        let targets = renderer_targets(
            address,
            &[
                "current",
                "unreachable",
                "exception",
                "no-value",
                "malformed",
            ],
        );
        let catalog = CodexModelCatalogProjection::empty();

        let urls: Vec<_> = targets.iter().map(String::as_str).collect();
        let probe_script = codex_renderer_compatibility_probe_script(&catalog);
        let probes = probe_renderer_targets(&urls, &probe_script).await;
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("all renderer probes must finish")
            .expect("complete fake CDP server");

        assert!(renderer_install_targets(&probes, &targets).is_empty());
        // The caller supplies no previous installations after a revision
        // change; unreadable probes cannot confirm that revision is installed.
        assert_eq!(renderer_install_targets(&probes, &[]), urls[1..]);
        let observations = summarize_renderer_probes(probes);
        assert_eq!(observations.installed_target_urls, [urls[0]]);
        assert_eq!(observations.unverified_target_urls, urls[1..]);
        assert!(
            !observations
                .picker_verification_issues
                .iter()
                .any(|issue| issue == "runtime_not_current"),
            "an unreadable probe must not be reported as a stale runtime"
        );
        // Its prior injection record survives so the next cycle does not
        // mistake the same renderer for a new target.
        assert_eq!(
            retain_unverified_injections(&targets, &observations),
            targets
        );
    }

    #[tokio::test]
    async fn guardian_keeps_an_unreadable_renderer_from_claiming_ready_status() {
        let (address, server) = spawn_renderer_probe_server(vec![Some(ready_probe()), None]).await;
        let targets = renderer_targets(address, &["ready", "unreachable"]);
        let catalog = CodexModelCatalogProjection::empty();

        let urls: Vec<_> = targets.iter().map(String::as_str).collect();
        let probe_script = codex_renderer_compatibility_probe_script(&catalog);
        let observations =
            summarize_renderer_probes(probe_renderer_targets(&urls, &probe_script).await);
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("all renderer probes must finish")
            .expect("complete fake CDP server");

        assert_eq!(observations.installed_target_urls, [urls[0]]);
        assert_eq!(observations.picker_ready_target_count, 1);
        assert_eq!(
            observations.picker_status,
            CodexModelPickerReadiness::Unverified
        );
    }

    #[test]
    fn guardian_retains_only_unreadable_renderers_from_the_previous_injection() {
        let mut observations = RendererTargetsObservation::default();
        observations.installed_target_urls = vec!["current".into()];
        observations.unverified_target_urls = vec!["unknown".into()];
        let previous = vec![
            "current".to_string(),
            "unknown".to_string(),
            "reloaded".to_string(),
        ];
        let mut retained = retain_unverified_injections(&previous, &observations);
        retained.sort();
        // "reloaded" is absent from both lists: it answered "not current" and
        // must be re-injected, so it is not carried forward.
        assert_eq!(retained, vec!["current", "unknown"]);
        assert_eq!(
            retain_unverified_injections(&[], &observations),
            vec!["current"]
        );
        // Retention is idempotent across repeated failed probes.
        assert_eq!(
            retain_unverified_injections(&retained, &observations),
            vec!["current", "unknown"]
        );
    }
}
