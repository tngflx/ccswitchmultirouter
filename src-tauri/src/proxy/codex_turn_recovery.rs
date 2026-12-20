//! Session-scoped Codex Desktop turn recovery.
//!
//! This is deliberately separate from proxy stream reconnection. The proxy may
//! replay a request only before semantic output. Aggressive recovery instead
//! asks Codex Desktop to start a new turn containing the literal `continue`.

use std::collections::{hash_map::Entry, BTreeMap, HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::codex_desktop::{
    CodexContinuationDispatch, CodexContinuationStage, CodexRibbonEvidence,
    NativeUsageLimitSnapshot,
};
use crate::codex_guardian::NativeUsageRefreshError;
use crate::codex_state_db::SavedThreadHead;
use crate::database::{Database, ProviderRevision};

use super::providers::codex_terminal::{
    classify_native_responses_terminal, deferred_usage_limit_period, terminal_error_code,
    terminal_excludes_manual_continuation, usage_limit_facts, NativeResponsesEvidence,
    NativeResponsesTerminalDisposition,
};
use super::sse::{strip_sse_field, BoundedSseFrames, SseFrame};

pub(super) const MAX_RECOVERY_BODY_BYTES: usize = 64 * 1024;
const RECOVERY_STATE_TTL: Duration = Duration::from_secs(15 * 60);
// Keep the crash snapshot inside the restore TTL for long-running work. All
// active turns share this checkpoint and durable transitions reset the clock.
const RECOVERY_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10 * 60);
// Permit a short gap between native snapshots without presenting an old
// confirmation indefinitely if the renderer stops answering.
const NATIVE_USAGE_LIMIT_CONFIRMATION_TTL: Duration = Duration::from_secs(30);
const DESKTOP_READY_TIMEOUT: Duration = Duration::from_secs(60);
const DESKTOP_READY_DELAY: Duration = Duration::from_millis(500);
const DESKTOP_LATE_IDLE_DELAY: Duration = Duration::from_secs(10);
const DESKTOP_LATE_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const DESKTOP_EXACT_TURN_ACTIVE: &str = "The exact interrupted Codex turn is still active";
const DESKTOP_HEAD_CHANGED: &str = "The latest Codex turn does not match the recovery candidate";
#[cfg(not(test))]
const RECOVERY_FILE: &str = "codex-turn-recovery.json";
const RECOVERY_LEDGER_VERSION: u32 = 2;
const MAX_OWNER_OPERATIONS_PER_THREAD: usize = 256;
const MAX_IDLE_OWNER_EPOCHS: usize = 128;
const IDLE_OWNER_EPOCH_TTL: Duration = Duration::from_secs(60);
const MAX_RECOVERY_LEDGER_BYTES: usize = 16 * 1024 * 1024;
const MAX_RECOVERY_SSE_FRAME_BYTES: usize = 1024 * 1024;

/// Intent is recorded by the native transaction, never inferred from a proxy
/// prompt/header. Literal `continue` can only retain a restrictive old budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ContinuationIntent {
    AutoRecovery,
    OwnerContinue,
}

/// An opaque, process-local observation of the canonical per-thread action
/// epoch. It is not serializable and is not remote authorization.
#[derive(Clone, Debug)]
pub(crate) struct OwnerContinuationEpoch {
    thread_id: String,
    process_epoch: String,
    action_epoch: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OwnerContinuationStatus {
    Reserved,
    Committing,
    Submitted,
    Uncertain,
    Refused,
}

#[derive(Clone, Debug)]
pub(crate) struct OwnerContinuationOperation {
    epoch: OwnerContinuationEpoch,
    operation_id: String,
    base_turn_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnerContinuationReceipt {
    pub(crate) operation_id: String,
    pub(crate) status: OwnerContinuationStatus,
    pub(crate) submitted: bool,
    pub(crate) mutation_attempted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) acknowledged_turn_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum OwnerContinuationReservation {
    Reserved(OwnerContinuationOperation),
    AttachOnly(OwnerContinuationReceipt),
}

#[derive(Clone, Debug)]
pub(crate) enum OwnerContinuationOutcome {
    Submitted {
        turn_id: String,
    },
    Uncertain,
    /// Only a positive renderer no-mutation result can select Refused.
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerContinuationError {
    InvalidBinding,
    StaleEpoch,
    Busy,
    OperationConflict,
    JournalFull,
    StorageUnavailable,
}

impl std::fmt::Display for OwnerContinuationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidBinding => "Owner continuation binding is invalid",
            Self::StaleEpoch => "Owner continuation view is stale",
            Self::Busy => "The Codex thread is not available for owner continuation",
            Self::OperationConflict => "Owner operation id belongs to another view",
            Self::JournalFull => "Owner continuation journal requires reconciliation",
            Self::StorageUnavailable => "Owner continuation evidence storage is unavailable",
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContinuationTransaction {
    intent: ContinuationIntent,
    operation_id: String,
    action_epoch: String,
    base_turn_id: String,
    status: OwnerContinuationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_turn_id: Option<String>,
    #[serde(default)]
    budget_reconciled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_auto_recovery_id: Option<String>,
}

impl ContinuationTransaction {
    fn receipt(&self) -> OwnerContinuationReceipt {
        OwnerContinuationReceipt {
            operation_id: self.operation_id.clone(),
            status: self.status,
            submitted: self.status == OwnerContinuationStatus::Submitted,
            acknowledged_turn_id: (self.status == OwnerContinuationStatus::Submitted)
                .then(|| self.accepted_turn_id.clone())
                .flatten(),
            mutation_attempted: matches!(
                self.status,
                OwnerContinuationStatus::Committing
                    | OwnerContinuationStatus::Submitted
                    | OwnerContinuationStatus::Uncertain
            ),
        }
    }

    fn blocks_same_epoch(&self, action_epoch: &str) -> bool {
        self.action_epoch == action_epoch
            && matches!(
                self.status,
                OwnerContinuationStatus::Reserved
                    | OwnerContinuationStatus::Committing
                    | OwnerContinuationStatus::Submitted
                    | OwnerContinuationStatus::Uncertain
            )
    }

    fn blocks_new_continuation_at(
        &self,
        action_epoch: &str,
        usage_limit: Option<&UsageLimitCandidate>,
        now: Instant,
    ) -> bool {
        if self.status == OwnerContinuationStatus::Committing {
            return true;
        }
        if usage_limit.is_some_and(|candidate| candidate.turn.turn_id == self.base_turn_id) {
            return self.status != OwnerContinuationStatus::Refused;
        }
        // A distinct native turn can fail before proxy tracking advances the
        // epoch (e.g. an exact request admission rejection). Require current
        // Desktop proof and keep prior same-turn receipts and reservations.
        self.blocks_same_epoch(action_epoch)
            && (self.status == OwnerContinuationStatus::Reserved
                || usage_limit.is_none_or(|candidate| !candidate.has_current_evidence(now)))
    }
}

static NATIVE_CONTINUATION_PROCESS_EPOCH: OnceLock<String> = OnceLock::new();
// A malformed/unreadable ledger or a failed write must not be overwritten by
// automatic bookkeeping and must never authorize a mutation.
static RECOVERY_STORAGE_HEALTHY: AtomicBool = AtomicBool::new(true);
static OWNER_LEDGER_LOADED: OnceLock<()> = OnceLock::new();

fn native_continuation_process_epoch() -> &'static str {
    NATIVE_CONTINUATION_PROCESS_EPOCH.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub(crate) fn valid_continuation_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn exact_recovery_model(value: &str) -> Option<&str> {
    (valid_continuation_identifier(value) && !value.eq_ignore_ascii_case("unknown"))
        .then_some(value)
}

/// Only bounded model identifiers may cross to the renderer as request proof.
/// Keep the accepted shape in sync with `codexContinuationProxyRequestModel`.
pub(crate) fn proxy_recovery_request_model(value: &str) -> Option<&str> {
    let value = exact_recovery_model(value)?;
    let id = value.strip_prefix('~').unwrap_or(value);
    let mut bytes = id.bytes();
    (bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"._/:@+-".contains(&b))
        && !value.contains("://")
        && !id.as_bytes().get(..3).is_some_and(|prefix| {
            [b"sk-", b"sk_", b"rk-", b"rk_", b"pk-", b"pk_"]
                .iter()
                .any(|marker| prefix.eq_ignore_ascii_case(*marker))
        }))
    .then_some(value)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TurnRecoveryContext {
    pub(crate) session_id: String,
    pub(crate) desktop_thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) desktop_turn_id: Option<String>,
    pub(crate) recovery_id: String,
    pub(crate) observed_at_ms: i64,
    pub(crate) model: String,
    pub(crate) desktop_model: String,
    pub(crate) provider_id: String,
    pub(crate) durable_provider_id: String,
    pub(crate) provider_fingerprint: String,
    pub(crate) desktop_eligible: bool,
    pub(crate) max_recoveries: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ObservedUsageLimitTurn {
    thread_id: String,
    turn_id: String,
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_provider: Option<String>,
    observed_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProxyUsageLimitTurn {
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
    pub(crate) observed_at_ms: i64,
}

impl ProxyUsageLimitTurn {
    fn matches_observation(&self, turn: &ObservedUsageLimitTurn) -> bool {
        self.thread_id == turn.thread_id
            && self.turn_id == turn.turn_id
            && self.observed_at_ms == turn.observed_at_ms
    }

    pub(crate) fn is_valid(&self) -> bool {
        valid_continuation_identifier(&self.thread_id)
            && valid_continuation_identifier(&self.turn_id)
            && self.observed_at_ms > 0
    }
}

/// Outbound scan input only. Renderer receipts use `ProxyUsageLimitTurn`
/// and cannot grant trust in a request model or change the canonical ticket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProxyRecoveryScanTurn {
    #[serde(flatten)]
    turn: ProxyUsageLimitTurn,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnreadyUsageLimitTurn {
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
    #[serde(default, skip_serializing)]
    pub(crate) model: Option<String>,
    pub(crate) read_at_ms: i64,
}

impl UnreadyUsageLimitTurn {
    pub(crate) fn is_valid(&self) -> bool {
        valid_continuation_identifier(&self.thread_id)
            && valid_continuation_identifier(&self.turn_id)
            && self
                .model
                .as_deref()
                .is_none_or(|model| exact_recovery_model(model).is_some())
            && self.read_at_ms > 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NativeUsageLimitEvidence {
    Absent,
    Confirmed {
        observed_at_ms: i64,
        confirmed_at: Instant,
    },
    ConfirmedProxyMainChat {
        confirmed_at: Instant,
        model: String,
    },
    Conflicting,
    Displaced,
}

impl NativeUsageLimitEvidence {
    fn confirmed_at_ms(&self, now: Instant) -> Option<i64> {
        match self {
            Self::Confirmed {
                observed_at_ms,
                confirmed_at,
            } if now.saturating_duration_since(*confirmed_at)
                <= NATIVE_USAGE_LIMIT_CONFIRMATION_TTL =>
            {
                Some(*observed_at_ms)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UsageLimitCandidate {
    turn: ObservedUsageLimitTurn,
    proxy_observed_at: Option<Instant>,
    native_evidence: NativeUsageLimitEvidence,
}

impl UsageLimitCandidate {
    fn from_active_proxy_turn(
        state: &RecoveryState,
        context: &TurnRecoveryContext,
        now: Instant,
    ) -> Option<Self> {
        if !owns_observed_turn(state, context) {
            return None;
        }
        let turn = ObservedUsageLimitTurn {
            thread_id: context.desktop_thread_id.clone(),
            turn_id: context.desktop_turn_id.clone()?,
            // A rejected request may never identify a model. Keep passive exact
            // evidence, but require Desktop to bind its current native model.
            model: exact_recovery_model(&context.desktop_model).map(str::to_owned),
            model_provider: None,
            observed_at_ms: context.observed_at_ms,
        };
        turn.is_valid().then_some(Self {
            turn,
            proxy_observed_at: Some(now),
            native_evidence: NativeUsageLimitEvidence::Absent,
        })
    }

    fn has_current_proxy_observation(&self, now: Instant) -> bool {
        self.proxy_observed_at
            .is_some_and(|observed| now.saturating_duration_since(observed) <= RECOVERY_STATE_TTL)
    }

    fn has_current_observation(&self, now: Instant) -> bool {
        self.native_evidence.confirmed_at_ms(now).is_some()
            || self.has_current_proxy_observation(now)
    }

    fn has_current_evidence(&self, now: Instant) -> bool {
        if let NativeUsageLimitEvidence::ConfirmedProxyMainChat { confirmed_at, .. } =
            &self.native_evidence
        {
            return now.saturating_duration_since(*confirmed_at)
                <= NATIVE_USAGE_LIMIT_CONFIRMATION_TTL
                && self.has_current_proxy_observation(now);
        }
        self.native_evidence.confirmed_at_ms(now).is_some()
    }

    fn request_model_for_scan(&self) -> Option<&str> {
        self.turn
            .model
            .as_deref()
            .and_then(proxy_recovery_request_model)
    }

    fn continuation_observation(&self) -> (i64, CodexRibbonEvidence) {
        let observed = self.turn.observed_at_ms;
        match &self.native_evidence {
            NativeUsageLimitEvidence::Confirmed { observed_at_ms, .. } => {
                (*observed_at_ms, CodexRibbonEvidence::NativeUsageLimit)
            }
            NativeUsageLimitEvidence::ConfirmedProxyMainChat { model, .. }
                if self.proxy_observed_at.is_some()
                    && self.request_model_for_scan() == Some(model.as_str()) =>
            {
                (observed, CodexRibbonEvidence::ProxyWithRequestModel)
            }
            _ => (observed, CodexRibbonEvidence::ProxyWithNativeModel),
        }
    }

    fn expected_model(&self) -> Option<&str> {
        match &self.native_evidence {
            NativeUsageLimitEvidence::ConfirmedProxyMainChat { model, .. } => Some(model),
            _ => self.turn.model.as_deref(),
        }
    }

    fn operation_id(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(self.turn.thread_id.as_bytes());
        digest.update([0]);
        digest.update(self.turn.turn_id.as_bytes());
        format!("usage-limit-{}", hex::encode(digest.finalize()))
    }
}

fn owns_active_proxy_turn(state: &RecoveryState, context: &TurnRecoveryContext) -> bool {
    context.desktop_eligible
        && state.phase == RecoveryPhase::ActiveRequest
        && state.tracked_epoch.as_deref() == Some(state.action_epoch.as_str())
        && state.tracked.as_ref().is_some_and(|tracked| {
            tracked.recovery_id == context.recovery_id
                && tracked.desktop_turn_id == context.desktop_turn_id
        })
}

fn owns_observed_turn(state: &RecoveryState, context: &TurnRecoveryContext) -> bool {
    context.desktop_eligible
        && matches!(
            state.phase,
            RecoveryPhase::ActiveRequest
                | RecoveryPhase::ToolStepComplete
                | RecoveryPhase::ReservedRecovery
                | RecoveryPhase::CommittingRecovery
        )
        && state.tracked_epoch.as_deref() == Some(state.action_epoch.as_str())
        && state.tracked.as_ref().is_some_and(|tracked| {
            tracked.recovery_id == context.recovery_id
                && tracked.desktop_turn_id == context.desktop_turn_id
        })
}

fn usage_limit_candidate_is_current(
    state: &RecoveryState,
    candidate: &UsageLimitCandidate,
) -> bool {
    usage_limit_candidate_is_current_at(state, candidate, Instant::now())
}

fn usage_limit_candidate_is_current_at(
    state: &RecoveryState,
    candidate: &UsageLimitCandidate,
    now: Instant,
) -> bool {
    let Some(RibbonRecoverySource::UsageLimit(current)) = RibbonRecoverySource::current(state, now)
    else {
        return false;
    };
    !ribbon_continuation_is_blocked(state.phase)
        && current.turn == candidate.turn
        && current.proxy_observed_at == candidate.proxy_observed_at
        && current.continuation_observation() == candidate.continuation_observation()
        && current.expected_model() == candidate.expected_model()
}

#[derive(Debug)]
struct RecoveryState {
    submitted: u32,
    phase: RecoveryPhase,
    updated_at: Instant,
    tracked: Option<TurnRecoveryContext>,
    action_epoch: String,
    tracked_epoch: Option<String>,
    tool_step_completed_at_ms: Option<i64>,
    reservation_epoch: Option<String>,
    reservation_intent: Option<ContinuationIntent>,
    commit_charged: bool,
    shutdown_evidence: TurnShutdownEvidence,
    // Only passive terminal proxy evidence is restored across a restart.
    // Eligibility still requires live native confirmation in this process.
    usage_limit: Option<UsageLimitCandidate>,
    manual_recovery: Option<ManualRecoveryObservation>,
    last_action_at_ms: i64,
    // Retained native mutation evidence lives in this same canonical ledger;
    // it has no independent sender, retry loop, or timeout retirement.
    continuations: HashMap<String, ContinuationTransaction>,
}

#[derive(Debug, Default)]
struct TurnShutdownEvidence {
    automatic_attempts: Vec<(String, AutomaticAttemptOutcome)>,
    budget_stop: Option<u32>,
    uninspectable: bool,
}

impl TurnShutdownEvidence {
    fn reset_budget(&mut self) {
        // A new request can reset its budget while a prior CDP commit still
        // awaits an outcome. Retain that unresolved dispatch across the reset.
        self.automatic_attempts
            .retain(|(_, outcome)| matches!(outcome, AutomaticAttemptOutcome::Committing));
        self.budget_stop = None;
        self.uninspectable = false;
    }
}

#[derive(Debug)]
enum AutomaticAttemptOutcome {
    Committing,
    Acknowledged { turn_id: String, observed: bool },
    Uncertain,
}

#[derive(Debug, Default)]
pub(crate) struct ShutdownRecoveryEvidence {
    pub(crate) pending: bool,
    pub(crate) uncertain: bool,
    pub(crate) not_exhausted: bool,
    pub(crate) exhausted_turns: Vec<(String, String, u32)>,
}

#[derive(Clone, Debug)]
struct ManualRecoveryObservation {
    turn: UnreadyUsageLimitTurn,
    verified_at_ms: i64,
    expires_at: Instant,
    kind: ManualRecoveryKind,
    readiness: ManualRecoveryReadiness,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualRecoveryKind {
    Interrupted,
    UsageLimit,
    UnloadedFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ManualRecoveryReadiness {
    Conflicting,
    Detected,
    Loadable,
    Ready,
}

impl ManualRecoveryObservation {
    fn from_receipt(
        turn: UnreadyUsageLimitTurn,
        verified_at_ms: i64,
        kind: ManualRecoveryKind,
        readiness: ManualRecoveryReadiness,
        now: Instant,
        now_ms: i64,
    ) -> Option<Self> {
        if !turn.is_valid() || verified_at_ms < turn.read_at_ms {
            return None;
        }
        Some(Self {
            turn,
            verified_at_ms,
            expires_at: native_recovery_expiry(now, now_ms, verified_at_ms)?,
            kind,
            readiness,
        })
    }

    fn is_current(&self, now: Instant) -> bool {
        now <= self.expires_at
    }
}

fn native_recovery_expiry(now: Instant, now_ms: i64, read_at_ms: i64) -> Option<Instant> {
    let age_ms = u64::try_from(now_ms.checked_sub(read_at_ms)?).ok()?;
    let remaining =
        NATIVE_USAGE_LIMIT_CONFIRMATION_TTL.checked_sub(Duration::from_millis(age_ms))?;
    Some(now + remaining)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum RecoveryPhase {
    #[default]
    Idle,
    ActiveRequest,
    ToolStepComplete,
    ReservedRecovery,
    CommittingRecovery,
    // The local request is settled or a continuation might have been sent.
    // Keep its exact binding and any spent budget, but never replay it after
    // restart. An exact failure can still have a verified ribbon candidate.
    AwaitingContinuation,
    // A definitive terminal failure was observed for this exact Desktop turn.
    // It is dormant across restart: native confirmation may expose a manual
    // ribbon candidate, but it must never schedule an automatic replay.
    TerminalFailure,
}

impl RecoveryState {
    fn can_observe_manual_recovery(&self, turn: &UnreadyUsageLimitTurn) -> bool {
        self.manual_head_matches_current_action(turn)
            && !has_owner_transaction_for_current_epoch(self)
    }

    fn manual_head_matches_current_action(&self, turn: &UnreadyUsageLimitTurn) -> bool {
        !ribbon_continuation_is_blocked(self.phase)
            && turn.read_at_ms > self.last_action_at_ms
            && self
                .tracked
                .as_ref()
                .is_none_or(|tracked| turn.read_at_ms > tracked.observed_at_ms)
    }

    fn has_other_recovery_evidence(&self) -> bool {
        self.phase != RecoveryPhase::Idle
            || self.tracked.is_some()
            || self.usage_limit.is_some()
            || !self.continuations.is_empty()
            || self.last_action_at_ms > 0
    }

    fn automatic_reservation(&self) -> Option<&TurnRecoveryContext> {
        if !matches!(
            self.phase,
            RecoveryPhase::ReservedRecovery | RecoveryPhase::CommittingRecovery
        ) || self.reservation_epoch.as_deref() != Some(self.action_epoch.as_str())
            || self.reservation_intent != Some(ContinuationIntent::AutoRecovery)
        {
            return None;
        }
        self.tracked.as_ref()
    }

    fn owns_automatic_reservation(&self, context: &TurnRecoveryContext) -> bool {
        self.automatic_reservation()
            .is_some_and(|tracked| tracked.recovery_id == context.recovery_id)
    }

    fn owns_reserved_proxy_candidate(&self, candidate: &UsageLimitCandidate) -> bool {
        candidate.proxy_observed_at.is_some()
            && self.tracked_epoch.as_deref() == Some(self.action_epoch.as_str())
            && self.automatic_reservation().is_some_and(|tracked| {
                tracked.desktop_eligible
                    && tracked.desktop_thread_id == candidate.turn.thread_id
                    && tracked.desktop_turn_id.as_deref() == Some(candidate.turn.turn_id.as_str())
                    && tracked.observed_at_ms == candidate.turn.observed_at_ms
            })
    }

    fn proxy_candidate_for_native_scan(&self, now: Instant) -> Option<&UsageLimitCandidate> {
        self.usage_limit.as_ref().filter(|candidate| {
            candidate.has_current_proxy_observation(now)
                || self.owns_reserved_proxy_candidate(candidate)
        })
    }

    fn manual_proxy_failure_at(&self, now: Instant) -> Option<&UsageLimitCandidate> {
        if self.phase != RecoveryPhase::TerminalFailure {
            return None;
        }
        let candidate = self.proxy_candidate_for_native_scan(now)?;
        let turn = &candidate.turn;
        let tracked_is_current_failure = self.tracked_epoch.as_deref()
            == Some(self.action_epoch.as_str())
            && self.tracked.as_ref().is_some_and(|tracked| {
                tracked.desktop_thread_id == turn.thread_id
                    && tracked.desktop_turn_id.as_deref() == Some(turn.turn_id.as_str())
                    && tracked.observed_at_ms == turn.observed_at_ms
            });
        // The proxy records action time after constructing the tracked request.
        // An exact binding in this epoch takes precedence over that timestamp.
        let conflicting_action = !tracked_is_current_failure
            && (self.last_action_at_ms > turn.observed_at_ms
                || self
                    .tracked
                    .as_ref()
                    .is_some_and(|tracked| tracked.observed_at_ms >= turn.observed_at_ms));
        if conflicting_action
            || matches!(
                candidate.native_evidence,
                NativeUsageLimitEvidence::Conflicting | NativeUsageLimitEvidence::Displaced
            )
            || candidate.has_current_evidence(now)
            || self.continuations.values().any(|operation| {
                operation.blocks_new_continuation_at(&self.action_epoch, Some(candidate), now)
            })
        {
            return None;
        }
        Some(candidate)
    }

    fn terminal_proxy_candidate(&self, now: Instant) -> Option<&UsageLimitCandidate> {
        self.usage_limit.as_ref().filter(|candidate| {
            candidate.has_current_proxy_observation(now)
                && candidate.native_evidence != NativeUsageLimitEvidence::Displaced
        })
    }

    fn has_terminal_proxy_evidence(&self, now: Instant) -> bool {
        self.terminal_proxy_candidate(now).is_some()
    }
}

impl Default for RecoveryState {
    fn default() -> Self {
        Self {
            submitted: 0,
            phase: RecoveryPhase::Idle,
            updated_at: Instant::now(),
            tracked: None,
            action_epoch: uuid::Uuid::new_v4().to_string(),
            tracked_epoch: None,
            tool_step_completed_at_ms: None,
            reservation_epoch: None,
            reservation_intent: None,
            commit_charged: false,
            shutdown_evidence: TurnShutdownEvidence::default(),
            usage_limit: None,
            manual_recovery: None,
            last_action_at_ms: 0,
            continuations: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct RecoveryStates {
    threads: HashMap<String, RecoveryState>,
    native_usage_limit_scan: Option<NativeUsageLimitScanReceipt>,
    displaced_saved_interruptions: HashMap<SavedThreadHead, SavedInterruptionDisplacement>,
    last_logged_usage_limit_count: Option<RibbonInventorySummary>,
    last_persisted_at: Option<Instant>,
}

struct SavedInterruptionDisplacement {
    read_at_ms: i64,
    expires_at: Instant,
}

struct NativeUsageLimitScanReceipt {
    observed_at: Instant,
    outcome: Result<VerifiedNativeUsageLimitScan, NativeUsageRefreshError>,
}

struct VerifiedNativeUsageLimitScan {
    verified_at_ms: i64,
    complete: bool,
    scan_in_progress: bool,
    tool_exclusions: ToolStepExclusions,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ToolStepExclusions {
    passive: usize,
    stale: usize,
    binding: usize,
    owner_busy: usize,
}

impl Deref for RecoveryStates {
    type Target = HashMap<String, RecoveryState>;

    fn deref(&self) -> &Self::Target {
        &self.threads
    }
}

impl DerefMut for RecoveryStates {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.threads
    }
}

static RECOVERY_STATES: OnceLock<Mutex<RecoveryStates>> = OnceLock::new();
#[cfg(test)]
thread_local! {
    static RECOVERY_PERSIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn recovery_states() -> &'static Mutex<RecoveryStates> {
    RECOVERY_STATES.get_or_init(|| Mutex::new(RecoveryStates::default()))
}

pub(crate) fn shutdown_recovery_evidence() -> ShutdownRecoveryEvidence {
    ensure_owner_ledger_loaded();
    let Ok(states) = recovery_states().lock() else {
        return ShutdownRecoveryEvidence {
            uncertain: true,
            ..Default::default()
        };
    };
    let evidence = shutdown_recovery_evidence_at(
        states.iter(),
        Instant::now(),
        RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst),
    );
    evidence
}

fn shutdown_recovery_evidence_at<'a>(
    states: impl IntoIterator<Item = (&'a String, &'a RecoveryState)>,
    now: Instant,
    storage_healthy: bool,
) -> ShutdownRecoveryEvidence {
    let mut evidence = ShutdownRecoveryEvidence {
        uncertain: !storage_healthy,
        ..Default::default()
    };
    for (thread_id, state) in states {
        evidence.pending |= matches!(
            state.phase,
            RecoveryPhase::ActiveRequest
                | RecoveryPhase::ToolStepComplete
                | RecoveryPhase::ReservedRecovery
                | RecoveryPhase::CommittingRecovery
        ) || state.continuations.values().any(|operation| {
            operation.status == OwnerContinuationStatus::Committing
                || (operation.action_epoch == state.action_epoch
                    && matches!(
                        operation.status,
                        OwnerContinuationStatus::Reserved | OwnerContinuationStatus::Submitted
                    ))
        });
        evidence.uncertain |= state.shutdown_evidence.uninspectable
            || state
                .continuations
                .values()
                .any(|operation| operation.status == OwnerContinuationStatus::Uncertain)
            || state.submitted as usize > state.shutdown_evidence.automatic_attempts.len();
        for (_, outcome) in &state.shutdown_evidence.automatic_attempts {
            match outcome {
                AutomaticAttemptOutcome::Committing => {
                    evidence.pending = true;
                    evidence.uncertain = true;
                }
                AutomaticAttemptOutcome::Acknowledged {
                    observed: false, ..
                } => evidence.pending = true,
                AutomaticAttemptOutcome::Uncertain => evidence.uncertain = true,
                AutomaticAttemptOutcome::Acknowledged { observed: true, .. } => {}
            }
        }
        let failure = state.usage_limit.as_ref().filter(|candidate| {
            candidate.has_current_observation(now)
                && candidate.native_evidence != NativeUsageLimitEvidence::Displaced
        });
        if let Some(candidate) = failure.filter(|candidate| {
            state.phase == RecoveryPhase::TerminalFailure
                && candidate.native_evidence != NativeUsageLimitEvidence::Conflicting
                && state.shutdown_evidence.budget_stop == Some(state.submitted)
                && state.submitted > 0
                && state.shutdown_evidence.automatic_attempts.len() == state.submitted as usize
                && state.tracked_epoch.as_deref() == Some(state.action_epoch.as_str())
                && state.tracked.as_ref().is_some_and(|tracked| {
                    tracked.desktop_turn_id.as_deref() == Some(candidate.turn.turn_id.as_str())
                        && tracked.observed_at_ms == candidate.turn.observed_at_ms
                })
                && state
                    .shutdown_evidence
                    .automatic_attempts
                    .iter()
                    .all(|(_, outcome)| {
                        matches!(
                            outcome,
                            AutomaticAttemptOutcome::Acknowledged { observed: true, .. }
                        )
                    })
                && state
                    .shutdown_evidence
                    .automatic_attempts
                    .last()
                    .is_some_and(|(_, outcome)| {
                        matches!(
                            outcome,
                            AutomaticAttemptOutcome::Acknowledged { turn_id, .. }
                                if turn_id == &candidate.turn.turn_id
                        )
                    })
        }) {
            evidence.exhausted_turns.push((
                thread_id.clone(),
                candidate.turn.turn_id.clone(),
                state.submitted,
            ));
        } else {
            evidence.not_exhausted |= failure.is_some()
                || state
                    .manual_recovery
                    .as_ref()
                    .is_some_and(|candidate| candidate.is_current(now));
        }
    }
    evidence
}

fn prune_stale_recovery_states(states: &mut HashMap<String, RecoveryState>, now: Instant) {
    states.retain(|_, state| {
        !state.continuations.is_empty()
            || matches!(
                state.phase,
                RecoveryPhase::ActiveRequest
                    | RecoveryPhase::ToolStepComplete
                    | RecoveryPhase::ReservedRecovery
                    | RecoveryPhase::CommittingRecovery
            )
            || state
                .usage_limit
                .as_ref()
                .is_some_and(|candidate| candidate.has_current_evidence(now))
            || state
                .manual_recovery
                .as_ref()
                .is_some_and(|interrupted| interrupted.is_current(now))
            || ((state.manual_recovery.is_none() || state.has_other_recovery_evidence())
                && now.saturating_duration_since(state.updated_at) <= RECOVERY_STATE_TTL)
    });
}

fn reset_automatic_state(state: &mut RecoveryState, reset_budget: bool) {
    if reset_budget {
        state.submitted = 0;
        state.shutdown_evidence.reset_budget();
    }
    state.phase = RecoveryPhase::Idle;
    state.tracked = None;
    state.tracked_epoch = None;
    state.reservation_epoch = None;
    state.reservation_intent = None;
    state.commit_charged = false;
    state.updated_at = Instant::now();
}

fn make_automatic_budget_dormant(state: &mut RecoveryState) {
    state.phase = RecoveryPhase::AwaitingContinuation;
    state.reservation_epoch = None;
    state.reservation_intent = None;
    state.commit_charged = false;
    state.updated_at = Instant::now();
}

fn mark_terminal_failure(state: &mut RecoveryState, now: Instant) {
    make_automatic_budget_dormant(state);
    state.phase = RecoveryPhase::TerminalFailure;
    state.updated_at = now;
}

fn has_owner_transaction_for_current_epoch(state: &RecoveryState) -> bool {
    state
        .continuations
        .values()
        .any(|operation| operation.blocks_same_epoch(&state.action_epoch))
}

fn advance_action_epoch(state: &mut RecoveryState) {
    state.action_epoch = uuid::Uuid::new_v4().to_string();
    state.usage_limit = None;
    state.manual_recovery = None;
    state.shutdown_evidence.budget_stop = None;
    state.last_action_at_ms = chrono::Utc::now().timestamp_millis();
    // A later user action invalidates uncommitted owner preparation. A commit
    // intent/outcome is retained; observing input does not establish provenance.
    for operation in state.continuations.values_mut() {
        if operation.status == OwnerContinuationStatus::Reserved {
            operation.status = OwnerContinuationStatus::Refused;
        }
    }
}

fn owner_epoch_capacity_allows(
    states: &mut HashMap<String, RecoveryState>,
    thread_id: &str,
    now: Instant,
) -> bool {
    let is_empty = |state: &RecoveryState| {
        state.phase == RecoveryPhase::Idle
            && state.tracked.is_none()
            && state.usage_limit.is_none()
            && state.manual_recovery.is_none()
            && state.continuations.is_empty()
    };
    // Failed arbitrary thread reads must not accumulate epoch-only entries.
    // Never prune a transaction, active request, or unresolved mutation receipt.
    states.retain(|_, state| {
        !is_empty(state) || now.saturating_duration_since(state.updated_at) <= IDLE_OWNER_EPOCH_TTL
    });
    states.contains_key(thread_id)
        || states.values().filter(|state| is_empty(state)).count() < MAX_IDLE_OWNER_EPOCHS
}

pub(crate) fn owner_continuation_mutation_storage_available() -> bool {
    ensure_owner_ledger_loaded();
    RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst)
}

pub(crate) fn capture_owner_continuation_epoch(
    thread_id: &str,
) -> Result<OwnerContinuationEpoch, OwnerContinuationError> {
    ensure_owner_ledger_loaded();
    if !valid_continuation_identifier(thread_id) {
        return Err(OwnerContinuationError::InvalidBinding);
    }
    let mut states = recovery_states()
        .lock()
        .map_err(|_| OwnerContinuationError::StorageUnavailable)?;
    let now = Instant::now();
    if !owner_epoch_capacity_allows(&mut states, thread_id, now) {
        return Err(OwnerContinuationError::Busy);
    }
    let state = states.entry(thread_id.to_owned()).or_default();
    if state.tracked.is_none() && state.continuations.is_empty() {
        state.updated_at = now;
    }
    Ok(OwnerContinuationEpoch {
        thread_id: thread_id.to_owned(),
        process_epoch: native_continuation_process_epoch().to_owned(),
        action_epoch: state.action_epoch.clone(),
    })
}

pub(crate) fn owner_continuation_epoch_is_current(epoch: &OwnerContinuationEpoch) -> bool {
    epoch.process_epoch == native_continuation_process_epoch()
        && recovery_states().lock().ok().is_some_and(|states| {
            states
                .get(&epoch.thread_id)
                .is_some_and(|state| state.action_epoch == epoch.action_epoch)
        })
}

pub(crate) fn reserve_owner_continuation(
    epoch: &OwnerContinuationEpoch,
    base_turn_id: &str,
    operation_id: &str,
) -> Result<OwnerContinuationReservation, OwnerContinuationError> {
    reserve_continuation(epoch, base_turn_id, operation_id, None)
}

// A previously accepted or uncertain send for this exact base is sticky even
// across epochs. Use the same decision for display and the locked reservation.
fn continuation_availability<'a>(
    state: &'a RecoveryState,
    base_turn_id: &str,
    usage_limit: Option<&UsageLimitCandidate>,
    now: Instant,
) -> Result<Option<&'a ContinuationTransaction>, OwnerContinuationError> {
    if let Some(existing) = state.continuations.values().find(|operation| {
        operation.base_turn_id == base_turn_id
            && operation.status != OwnerContinuationStatus::Refused
    }) {
        return Ok(Some(existing));
    }
    if matches!(
        state.phase,
        RecoveryPhase::ActiveRequest
            | RecoveryPhase::ToolStepComplete
            | RecoveryPhase::CommittingRecovery
    ) || state.continuations.values().any(|operation| {
        operation.blocks_new_continuation_at(&state.action_epoch, usage_limit, now)
    }) {
        return Err(OwnerContinuationError::Busy);
    }
    if state.continuations.len() >= MAX_OWNER_OPERATIONS_PER_THREAD {
        return Err(OwnerContinuationError::JournalFull);
    }
    Ok(None)
}

fn reserve_continuation(
    epoch: &OwnerContinuationEpoch,
    base_turn_id: &str,
    operation_id: &str,
    usage_limit: Option<&UsageLimitCandidate>,
) -> Result<OwnerContinuationReservation, OwnerContinuationError> {
    ensure_owner_ledger_loaded();
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return Err(OwnerContinuationError::StorageUnavailable);
    }
    if epoch.process_epoch != native_continuation_process_epoch()
        || !valid_continuation_identifier(base_turn_id)
        || !valid_continuation_identifier(operation_id)
    {
        return Err(OwnerContinuationError::InvalidBinding);
    }
    let mut states = recovery_states()
        .lock()
        .map_err(|_| OwnerContinuationError::StorageUnavailable)?;
    if states.iter().any(|(thread_id, state)| {
        thread_id != &epoch.thread_id && state.continuations.contains_key(operation_id)
    }) {
        return Err(OwnerContinuationError::OperationConflict);
    }
    let Some(state) = states.get_mut(&epoch.thread_id) else {
        return Err(OwnerContinuationError::StaleEpoch);
    };
    if let Some(existing) = state.continuations.get(operation_id) {
        if existing.action_epoch != epoch.action_epoch || existing.base_turn_id != base_turn_id {
            return Err(OwnerContinuationError::OperationConflict);
        }
        return Ok(OwnerContinuationReservation::AttachOnly(existing.receipt()));
    }
    if state.action_epoch != epoch.action_epoch {
        return Err(OwnerContinuationError::StaleEpoch);
    }
    if usage_limit.is_some_and(|candidate| !usage_limit_candidate_is_current(state, candidate)) {
        return Err(OwnerContinuationError::StaleEpoch);
    }
    let now = Instant::now();
    if let Some(existing) = continuation_availability(state, base_turn_id, usage_limit, now)? {
        return Ok(OwnerContinuationReservation::AttachOnly(existing.receipt()));
    }
    // The owner may replace only a queued, uncommitted automatic reservation.
    // Its old task fails the epoch/CAS checks at every later await/authorize.
    let superseded_auto_recovery_id = (state.phase == RecoveryPhase::ReservedRecovery)
        .then(|| {
            state
                .tracked
                .as_ref()
                .map(|context| context.recovery_id.clone())
        })
        .flatten();
    if state.phase == RecoveryPhase::ReservedRecovery {
        if state.submitted > 0 && state.tracked.is_some() {
            // Superseding a queued attempt is not an accepted new user turn.
            // Keep the old chain's spent cap durable until positive acceptance
            // or another real user turn; only its retry eligibility is retired.
            make_automatic_budget_dormant(state);
        } else {
            reset_automatic_state(state, false);
        }
    }
    let transaction = ContinuationTransaction {
        intent: ContinuationIntent::OwnerContinue,
        operation_id: operation_id.to_owned(),
        action_epoch: epoch.action_epoch.clone(),
        base_turn_id: base_turn_id.to_owned(),
        status: OwnerContinuationStatus::Reserved,
        accepted_turn_id: None,
        budget_reconciled: false,
        superseded_auto_recovery_id,
    };
    state
        .continuations
        .insert(operation_id.to_owned(), transaction);
    state.updated_at = Instant::now();
    if !persist_states(&mut states) {
        return Err(OwnerContinuationError::StorageUnavailable);
    }
    Ok(OwnerContinuationReservation::Reserved(
        OwnerContinuationOperation {
            epoch: epoch.clone(),
            operation_id: operation_id.to_owned(),
            base_turn_id: base_turn_id.to_owned(),
        },
    ))
}

fn owner_operation_matches(state: &RecoveryState, operation: &OwnerContinuationOperation) -> bool {
    operation.epoch.process_epoch == native_continuation_process_epoch()
        && state
            .continuations
            .get(&operation.operation_id)
            .is_some_and(|record| {
                record.intent == ContinuationIntent::OwnerContinue
                    && record.action_epoch == operation.epoch.action_epoch
                    && record.base_turn_id == operation.base_turn_id
            })
}

pub(crate) fn read_owner_continuation_receipt(
    operation_id: &str,
) -> Option<OwnerContinuationReceipt> {
    ensure_owner_ledger_loaded();
    if !valid_continuation_identifier(operation_id) {
        return None;
    }
    recovery_states().lock().ok()?.values().find_map(|state| {
        state
            .continuations
            .get(operation_id)
            .map(ContinuationTransaction::receipt)
    })
}

pub(crate) fn owner_continuation_is_reserved(operation: &OwnerContinuationOperation) -> bool {
    RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst)
        && recovery_states().lock().ok().is_some_and(|states| {
            states.get(&operation.epoch.thread_id).is_some_and(|state| {
                owner_operation_matches(state, operation)
                    && state.action_epoch == operation.epoch.action_epoch
                    && state.continuations[&operation.operation_id].status
                        == OwnerContinuationStatus::Reserved
            })
        })
}

pub(crate) fn authorize_owner_continuation_commit(operation: &OwnerContinuationOperation) -> bool {
    authorize_owner_continuation_commit_with(operation, persist_states)
}

fn authorize_owner_continuation_commit_with(
    operation: &OwnerContinuationOperation,
    persist: impl FnOnce(&mut RecoveryStates) -> bool,
) -> bool {
    authorize_continuation_commit(operation, None, persist)
}

fn authorize_continuation_commit(
    operation: &OwnerContinuationOperation,
    usage_limit: Option<&UsageLimitCandidate>,
    persist: impl FnOnce(&mut RecoveryStates) -> bool,
) -> bool {
    authorize_continuation_commit_if(
        operation,
        |state| {
            usage_limit.is_none_or(|candidate| usage_limit_candidate_is_current(state, candidate))
        },
        persist,
    )
}

fn authorize_continuation_commit_if(
    operation: &OwnerContinuationOperation,
    observation_is_current: impl FnOnce(&RecoveryState) -> bool,
    persist: impl FnOnce(&mut RecoveryStates) -> bool,
) -> bool {
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return false;
    }
    let Ok(mut states) = recovery_states().lock() else {
        return false;
    };
    let Some(state) = states.get_mut(&operation.epoch.thread_id) else {
        return false;
    };
    if !owner_operation_matches(state, operation)
        || state.action_epoch != operation.epoch.action_epoch
        || state.continuations[&operation.operation_id].status != OwnerContinuationStatus::Reserved
        || !observation_is_current(state)
        || matches!(
            state.phase,
            RecoveryPhase::ActiveRequest | RecoveryPhase::CommittingRecovery
        )
    {
        return false;
    }
    state
        .continuations
        .get_mut(&operation.operation_id)
        .unwrap()
        .status = OwnerContinuationStatus::Committing;
    state.updated_at = Instant::now();
    // Do not roll back an uncertain durable-write failure to a replayable
    // reservation. A failed write positively prevents this caller from sending.
    persist(&mut states)
}

pub(crate) fn finish_owner_continuation(
    operation: &OwnerContinuationOperation,
    outcome: OwnerContinuationOutcome,
) -> OwnerContinuationReceipt {
    let fallback = OwnerContinuationReceipt {
        operation_id: operation.operation_id.clone(),
        status: OwnerContinuationStatus::Uncertain,
        submitted: false,
        mutation_attempted: true,
        acknowledged_turn_id: None,
    };
    let Ok(mut states) = recovery_states().lock() else {
        return fallback;
    };
    let Some(state) = states.get_mut(&operation.epoch.thread_id) else {
        return fallback;
    };
    if !owner_operation_matches(state, operation) {
        return fallback;
    }
    let record = state
        .continuations
        .get_mut(&operation.operation_id)
        .unwrap();
    if !matches!(
        record.status,
        OwnerContinuationStatus::Reserved | OwnerContinuationStatus::Committing
    ) {
        return record.receipt();
    }
    match outcome {
        OwnerContinuationOutcome::Submitted { turn_id }
            if record.status == OwnerContinuationStatus::Committing
                && valid_continuation_identifier(&turn_id)
                && turn_id != record.base_turn_id =>
        {
            record.status = OwnerContinuationStatus::Submitted;
            record.accepted_turn_id = Some(turn_id);
            // If input arrived during commit, no proxy body can prove whose
            // input it was. A later exact acknowledged-turn read reconciles it.
            if state.action_epoch == operation.epoch.action_epoch {
                state.submitted = 0;
                state.shutdown_evidence.reset_budget();
                record.budget_reconciled = true;
            }
        }
        OwnerContinuationOutcome::Refused => record.status = OwnerContinuationStatus::Refused,
        _ if record.status == OwnerContinuationStatus::Committing => {
            record.status = OwnerContinuationStatus::Uncertain;
        }
        _ => record.status = OwnerContinuationStatus::Refused,
    }
    state.updated_at = Instant::now();
    let receipt = record.receipt();
    if !persist_states(&mut states) && receipt.mutation_attempted {
        return fallback;
    }
    receipt
}

/// Only the exact owned native view adapter may supply this post-read proof.
/// It must capture/recheck epoch around a read proving the current turn equals
/// the validated acknowledgement, not infer it from a proxy `continue` body.
pub(crate) fn reconcile_owner_accepted_turn(
    epoch: &OwnerContinuationEpoch,
    current_turn_id: &str,
) -> bool {
    if epoch.process_epoch != native_continuation_process_epoch()
        || !valid_continuation_identifier(current_turn_id)
        || !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst)
    {
        return false;
    }
    let Ok(mut states) = recovery_states().lock() else {
        return false;
    };
    let Some(state) = states.get_mut(&epoch.thread_id) else {
        return false;
    };
    if state.action_epoch != epoch.action_epoch
        || state.commit_charged
        || matches!(
            state.phase,
            RecoveryPhase::ReservedRecovery | RecoveryPhase::CommittingRecovery
        )
    {
        return false;
    }
    let Some(record) = state.continuations.values_mut().find(|record| {
        record.status == OwnerContinuationStatus::Submitted
            && !record.budget_reconciled
            && record.accepted_turn_id.as_deref() == Some(current_turn_id)
    }) else {
        return false;
    };
    record.budget_reconciled = true;
    state.submitted = 0;
    state.shutdown_evidence.reset_budget();
    state.updated_at = Instant::now();
    persist_states(&mut states)
}

fn reserve_recovery(context: &TurnRecoveryContext) -> Option<u32> {
    ensure_owner_ledger_loaded();
    if !context.desktop_eligible
        || context.max_recoveries == 0
        || context.desktop_thread_id.is_empty()
    {
        return None;
    }

    let now = Instant::now();
    let mut states = recovery_states().lock().ok()?;
    prune_stale_recovery_states(&mut states, now);
    let state = states.entry(context.desktop_thread_id.clone()).or_default();
    let attempt = reserve_recovery_state(state, context, now)?;
    persist_states(&mut states).then_some(attempt)
}

fn reserve_recovery_state(
    state: &mut RecoveryState,
    context: &TurnRecoveryContext,
    now: Instant,
) -> Option<u32> {
    if exact_recovery_model(&context.desktop_model).is_none()
        || has_owner_transaction_for_current_epoch(state)
        || state.continuations.values().any(|operation| {
            operation.status == OwnerContinuationStatus::Committing
                || operation.superseded_auto_recovery_id.as_deref()
                    == Some(context.recovery_id.as_str())
        })
        || (state
            .tracked
            .as_ref()
            .is_some_and(|tracked| tracked.recovery_id == context.recovery_id)
            && state.tracked_epoch.as_deref() != Some(state.action_epoch.as_str()))
    {
        return None;
    }
    if matches!(
        state.phase,
        RecoveryPhase::AwaitingContinuation | RecoveryPhase::TerminalFailure
    ) && state
        .tracked
        .as_ref()
        .is_some_and(|tracked| tracked.recovery_id == context.recovery_id)
    {
        return None;
    }
    if state.tracked.as_ref().is_some_and(|tracked| {
        tracked.recovery_id != context.recovery_id
            && (state.phase == RecoveryPhase::ActiveRequest
                || tracked.observed_at_ms >= context.observed_at_ms)
    }) {
        return None;
    }
    if matches!(
        state.phase,
        RecoveryPhase::ReservedRecovery | RecoveryPhase::CommittingRecovery
    ) {
        return None;
    }
    if state.submitted >= context.max_recoveries {
        if context.max_recoveries > 0 && owns_active_proxy_turn(state, context) {
            state.shutdown_evidence.budget_stop = Some(context.max_recoveries);
        }
        return None;
    }
    // Once a later automatic chain reserves, a delayed owner-acceptance read
    // must never refund that chain's reserved/precharged/uncertain attempts.
    // Settle the old owner budget conservatively without granting a reset.
    for operation in state.continuations.values_mut() {
        if operation.status == OwnerContinuationStatus::Submitted {
            operation.budget_reconciled = true;
        }
    }
    state.phase = RecoveryPhase::ReservedRecovery;
    state.tracked = Some(context.clone());
    state.tracked_epoch = Some(state.action_epoch.clone());
    state.reservation_epoch = Some(state.action_epoch.clone());
    state.reservation_intent = Some(ContinuationIntent::AutoRecovery);
    state.commit_charged = false;
    state.updated_at = now;
    Some(state.submitted.saturating_add(1))
}

// Test-only simulation/cleanup. Runtime completions must carry their observed context.
#[cfg(test)]
pub(crate) fn mark_turn_completed(session_id: &str) {
    ensure_owner_ledger_loaded();
    if let Ok(mut states) = recovery_states().lock() {
        if let Some(state) = states.get_mut(session_id) {
            advance_action_epoch(state);
            reset_automatic_state(state, true);
            if state.continuations.is_empty() {
                states.remove(session_id);
            }
        }
        persist_states(&mut states);
    }
}

pub(crate) fn mark_observed_turn_completed(context: &TurnRecoveryContext) {
    settle_observed_turn(context, true, false);
}

fn settle_observed_turn(context: &TurnRecoveryContext, reset_budget: bool, uninspectable: bool) {
    let Ok(mut states) = recovery_states().lock() else {
        return;
    };
    let Some(state) = states.get_mut(&context.desktop_thread_id) else {
        return;
    };
    if !owns_observed_turn(state, context) {
        return;
    }
    state.usage_limit = None;
    if reset_budget {
        state.submitted = 0;
        state.shutdown_evidence.reset_budget();
    }
    state.shutdown_evidence.uninspectable |= uninspectable;
    if context.desktop_turn_id.is_some() || state.submitted > 0 {
        // Do not let an old native failed snapshot override a known success,
        // cancellation, or unknown result for this very turn.
        make_automatic_budget_dormant(state);
    } else {
        reset_automatic_state(state, false);
        if state.continuations.is_empty()
            && state.shutdown_evidence.automatic_attempts.is_empty()
            && !state.shutdown_evidence.uninspectable
        {
            states.remove(&context.desktop_thread_id);
        }
    }
    persist_states(&mut states);
}

fn mark_observed_tool_step_completed(context: &TurnRecoveryContext) {
    if let Ok(mut states) = recovery_states().lock() {
        if let Some(state) = states.get_mut(&context.desktop_thread_id) {
            if owns_active_proxy_turn(state, context) {
                state.phase = RecoveryPhase::ToolStepComplete;
                state.tool_step_completed_at_ms = Some(chrono::Utc::now().timestamp_millis());
                state.updated_at = Instant::now();
                persist_states(&mut states);
            }
        }
    }
}

pub(super) fn retire_uninspectable_response(context: &TurnRecoveryContext) {
    // Unreadable bytes might contain a success, a cancellation, or a pending
    // result. Retire replay eligibility without refunding automatic attempts.
    settle_observed_turn(context, false, true);
}

/// Every unproven user input is a new native action epoch. A literal continue
/// only retains a conservative already-spent automatic cap; it does not prove
/// that this module (or the owner) submitted that input and never charges it.
/// Tool-only/unknown requests do not call this function and retain their chain.
pub(crate) fn begin_turn(session_id: &str, preserve_spent_budget: bool) {
    ensure_owner_ledger_loaded();
    if let Ok(mut states) = recovery_states().lock() {
        let state = states.entry(session_id.to_owned()).or_default();
        advance_action_epoch(state);
        if preserve_spent_budget && state.submitted > 0 && state.tracked.is_some() {
            // Retain spent-cap crash evidence across the gap before this new
            // request is tracked. This is not proof that its input came from
            // our sender; the old epoch can never authorize another mutation.
            state.phase = RecoveryPhase::AwaitingContinuation;
            state.reservation_epoch = None;
            state.reservation_intent = None;
            state.updated_at = Instant::now();
        } else {
            reset_automatic_state(state, !preserve_spent_budget);
        }
        persist_states(&mut states);
    }
}

fn recovery_is_active(context: &TurnRecoveryContext) -> bool {
    recovery_is_active_in(recovery_states(), context)
}

fn recovery_is_active_in(
    state_lock: &Mutex<RecoveryStates>,
    context: &TurnRecoveryContext,
) -> bool {
    state_lock
        .lock()
        .ok()
        .and_then(|states| {
            states.get(&context.desktop_thread_id).map(|state| {
                state.owns_automatic_reservation(context)
                    && !has_owner_transaction_for_current_epoch(state)
            })
        })
        .unwrap_or(false)
}

fn authorize_reserved_recovery(context: &TurnRecoveryContext) -> bool {
    authorize_reserved_recovery_with(context, persist_states)
}

fn authorize_reserved_recovery_with(
    context: &TurnRecoveryContext,
    persist: impl FnOnce(&mut RecoveryStates) -> bool,
) -> bool {
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return false;
    }
    let Ok(mut states) = recovery_states().lock() else {
        return false;
    };
    let Some(state) = states.get_mut(&context.desktop_thread_id) else {
        return false;
    };
    if state.phase != RecoveryPhase::ReservedRecovery
        || !state.owns_automatic_reservation(context)
        || has_owner_transaction_for_current_epoch(state)
    {
        return false;
    }
    state.phase = RecoveryPhase::CommittingRecovery;
    // Charge the exact native transaction at durable precommit. An arriving
    // proxy body is never treated as proof of origin/acceptance.
    state.submitted = state.submitted.saturating_add(1);
    state.commit_charged = true;
    state.shutdown_evidence.automatic_attempts.push((
        context.recovery_id.clone(),
        AutomaticAttemptOutcome::Committing,
    ));
    state.updated_at = Instant::now();
    persist(&mut states)
}

#[cfg(test)]
pub(crate) fn authorize_recovery_commit_for_test(context: &TurnRecoveryContext) -> bool {
    authorize_reserved_recovery(context)
}

fn recovery_commit_started(context: &TurnRecoveryContext) -> bool {
    recovery_states().lock().ok().is_some_and(|states| {
        states.get(&context.desktop_thread_id).is_some_and(|state| {
            state
                .shutdown_evidence
                .automatic_attempts
                .iter()
                .any(|(id, outcome)| {
                    id == &context.recovery_id
                        && matches!(outcome, AutomaticAttemptOutcome::Committing)
                })
        })
    })
}

fn release_refused_recovery_commit(context: &TurnRecoveryContext) {
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return;
    }
    let Ok(mut states) = recovery_states().lock() else {
        return;
    };
    let Some(state) = states.get_mut(&context.desktop_thread_id) else {
        return;
    };
    record_automatic_dispatch_outcome(state, context, false, None);
    if state.phase == RecoveryPhase::CommittingRecovery && state.owns_automatic_reservation(context)
    {
        state.phase = RecoveryPhase::ReservedRecovery;
        if state.commit_charged {
            state.submitted = state.submitted.saturating_sub(1);
            state.commit_charged = false;
        }
        state.updated_at = Instant::now();
        persist_states(&mut states);
    }
}

#[cfg(test)]
fn finish_reserved_recovery(context: &TurnRecoveryContext, submitted: bool) -> u32 {
    finish_automatic_dispatch(context, submitted, None)
}

fn finish_automatic_dispatch(
    context: &TurnRecoveryContext,
    submitted: bool,
    acknowledged_turn_id: Option<&str>,
) -> u32 {
    let Ok(mut states) = recovery_states().lock() else {
        return 0;
    };
    let Some(state) = states.get_mut(&context.desktop_thread_id) else {
        return 0;
    };
    record_automatic_dispatch_outcome(state, context, submitted, acknowledged_turn_id);
    if !state.owns_automatic_reservation(context) {
        return state.submitted;
    }
    let submitted = finish_owned_automatic_reservation(state, submitted, Instant::now());
    persist_states(&mut states);
    submitted
}

fn record_automatic_dispatch_outcome(
    state: &mut RecoveryState,
    context: &TurnRecoveryContext,
    submitted: bool,
    acknowledged_turn_id: Option<&str>,
) {
    // The continuation's proxy request may take ownership before CDP returns
    // its receipt. Match the original precommit generation across that gap.
    let attempts = &mut state.shutdown_evidence.automatic_attempts;
    let Some(index) = attempts.iter().position(|(id, outcome)| {
        id == &context.recovery_id && matches!(outcome, AutomaticAttemptOutcome::Committing)
    }) else {
        if submitted && state.owns_automatic_reservation(context) {
            state.shutdown_evidence.uninspectable = true;
        }
        return;
    };
    if !submitted {
        attempts.remove(index);
        return;
    }
    attempts[index].1 = acknowledged_turn_id
        .filter(|turn_id| {
            valid_continuation_identifier(turn_id)
                && context.desktop_turn_id.as_deref() != Some(*turn_id)
        })
        .map_or(AutomaticAttemptOutcome::Uncertain, |turn_id| {
            AutomaticAttemptOutcome::Acknowledged {
                turn_id: turn_id.to_owned(),
                observed: state
                    .tracked
                    .as_ref()
                    .is_some_and(|tracked| tracked.desktop_turn_id.as_deref() == Some(turn_id)),
            }
        });
}

fn finish_owned_automatic_reservation(
    state: &mut RecoveryState,
    submitted: bool,
    now: Instant,
) -> u32 {
    let committed_submission = submitted && state.phase == RecoveryPhase::CommittingRecovery;
    if committed_submission {
        state.usage_limit = None;
    }
    // A positive no-mutation finish can retire its precommit charge. Ambiguous
    // results use submitted=true and must retain it.
    if !submitted && state.commit_charged {
        state.submitted = state.submitted.saturating_sub(1);
    }
    if !submitted && settle_unmutated_proxy_failure(state, now) {
        return state.submitted;
    }
    if committed_submission {
        make_automatic_budget_dormant(state);
    } else {
        state.phase = RecoveryPhase::Idle;
        state.commit_charged = false;
        state.reservation_epoch = None;
        state.reservation_intent = None;
        state.updated_at = now;
    }
    state.submitted
}

fn settle_unmutated_proxy_failure(state: &mut RecoveryState, now: Instant) -> bool {
    if !state.usage_limit.as_ref().is_some_and(|candidate| {
        state.owns_reserved_proxy_candidate(candidate)
            && candidate.native_evidence != NativeUsageLimitEvidence::Displaced
    }) {
        return false;
    }
    // The passive lifetime starts when automatic recovery ends without a
    // mutation. Keep the original request binding and native receipt age.
    if let Some(candidate) = state.usage_limit.as_mut() {
        candidate.proxy_observed_at = Some(now);
    }
    mark_terminal_failure(state, now);
    true
}

fn cancel_reserved_recovery(context: &TurnRecoveryContext) {
    cancel_reserved_recovery_with_clock(recovery_states(), context, Instant::now);
}

fn cancel_reserved_recovery_with_clock(
    state_lock: &Mutex<RecoveryStates>,
    context: &TurnRecoveryContext,
    now: impl Fn() -> Instant,
) {
    let Ok(mut states) = state_lock.lock() else {
        return;
    };
    let Some(state) = states.get_mut(&context.desktop_thread_id) else {
        return;
    };
    // Policy or lease cancellation is not proof of a no-mutation outcome
    // once the renderer was authorized to commit.
    if state.phase != RecoveryPhase::ReservedRecovery
        || state.commit_charged
        || !state.owns_automatic_reservation(context)
    {
        return;
    }
    if RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst)
        && settle_unmutated_proxy_failure(state, now())
    {
        persist_states(&mut states);
        return;
    }
    if state.submitted > 0 {
        state.phase = RecoveryPhase::AwaitingContinuation;
        state.reservation_epoch = None;
        state.reservation_intent = None;
        state.commit_charged = false;
        state.updated_at = now();
    } else {
        reset_automatic_state(state, false);
        if state.continuations.is_empty() && state.usage_limit.is_none() {
            states.remove(&context.desktop_thread_id);
        }
    }
    persist_states(&mut states);
}

#[cfg(test)]
pub(crate) fn recovery_reserved_for_test(thread_id: &str) -> bool {
    recovery_states()
        .lock()
        .ok()
        .and_then(|states| {
            states.get(thread_id).map(|state| {
                matches!(
                    state.phase,
                    RecoveryPhase::ReservedRecovery | RecoveryPhase::CommittingRecovery
                )
            })
        })
        .unwrap_or(false)
}

/// Drop removes a cancelled request from the crash ledger. A killed process
/// cannot run Drop, so only genuinely interrupted active requests survive.
pub(crate) struct TrackedTurn {
    context: TurnRecoveryContext,
    armed: bool,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl TrackedTurn {
    pub(crate) fn hand_off_to_stream(mut self) {
        self.armed = false;
    }
}

impl Drop for TrackedTurn {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        if !self.armed {
            return;
        }
        if let Ok(mut states) = recovery_states().lock() {
            let owned_active = states
                .get(&self.context.desktop_thread_id)
                .is_some_and(|state| {
                    state.phase == RecoveryPhase::ActiveRequest
                        && state
                            .tracked
                            .as_ref()
                            .is_some_and(|tracked| tracked.recovery_id == self.context.recovery_id)
                });
            if owned_active {
                let state = states.get_mut(&self.context.desktop_thread_id).unwrap();
                reset_automatic_state(state, true);
                if state.continuations.is_empty()
                    && state.shutdown_evidence.automatic_attempts.is_empty()
                {
                    states.remove(&self.context.desktop_thread_id);
                }
                persist_states(&mut states);
            }
        }
    }
}

pub(crate) fn track_turn(context: &TurnRecoveryContext) -> TrackedTurn {
    ensure_owner_ledger_loaded();
    let armed = context.desktop_eligible && !context.desktop_thread_id.is_empty();
    let mut owns_state = false;
    if armed {
        if let Ok(mut states) = recovery_states().lock() {
            let state = states.entry(context.desktop_thread_id.clone()).or_default();
            let can_claim = state.tracked.as_ref().is_none_or(|tracked| {
                if tracked.recovery_id == context.recovery_id {
                    // A live request can transfer its observer to the final
                    // response body. A settled or reserved one cannot reopen.
                    owns_active_proxy_turn(state, context)
                } else {
                    (state.phase == RecoveryPhase::AwaitingContinuation
                        && state.tracked_epoch.as_deref() != Some(state.action_epoch.as_str()))
                        || context.observed_at_ms > tracked.observed_at_ms
                }
            });
            if can_claim {
                // A tool-only followup is not a new user action, but its exact
                // request still invalidates an idle owner view.
                advance_action_epoch(state);
                for (_, outcome) in &mut state.shutdown_evidence.automatic_attempts {
                    if let AutomaticAttemptOutcome::Acknowledged { turn_id, observed } = outcome {
                        *observed |= context.desktop_turn_id.as_deref() == Some(turn_id.as_str());
                    }
                }
                state.tracked = Some(context.clone());
                state.tracked_epoch = Some(state.action_epoch.clone());
                state.reservation_epoch = None;
                state.reservation_intent = None;
                state.commit_charged = false;
                state.phase = RecoveryPhase::ActiveRequest;
                state.updated_at = Instant::now();
                persist_states(&mut states);
                owns_state = true;
            }
        }
    }
    let heartbeat_context = context.clone();
    let heartbeat = owns_state
        .then(|| tokio::runtime::Handle::try_current().ok())
        .flatten()
        .map(|runtime| {
            runtime.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let Ok(mut states) = recovery_states().lock() else {
                        return;
                    };
                    if !refresh_recovery_lease(
                        &mut states,
                        &heartbeat_context,
                        RecoveryPhase::ActiveRequest,
                        Instant::now(),
                    ) {
                        return;
                    }
                }
            })
        });
    TrackedTurn {
        context: context.clone(),
        armed: owns_state,
        heartbeat,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoveryLedger {
    #[serde(default = "legacy_recovery_ledger_version")]
    version: u32,
    #[serde(alias = "config_scope")]
    config_scope: String,
    #[serde(alias = "saved_at")]
    saved_at: i64,
    turns: Vec<PersistedTurn>,
    #[serde(default)]
    continuations: Vec<PersistedContinuation>,
}

fn legacy_recovery_ledger_version() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedContinuation {
    thread_id: String,
    transaction: ContinuationTransaction,
}

static STARTUP_LEDGER: OnceLock<Mutex<Option<RecoveryLedger>>> = OnceLock::new();

fn validate_ledger(ledger: &RecoveryLedger, config_scope: &str) -> bool {
    matches!(ledger.version, 1 | RECOVERY_LEDGER_VERSION)
        && (ledger.version == RECOVERY_LEDGER_VERSION || ledger.continuations.is_empty())
        && ledger.config_scope == config_scope
        && {
            let mut thread_ids = std::collections::HashSet::new();
            ledger.turns.iter().all(|turn| {
                turn.thread_id().is_some_and(|id| thread_ids.insert(id)) && turn.is_valid()
            })
        }
        && ledger.continuations.iter().all(|entry| {
            valid_continuation_identifier(&entry.thread_id)
                && entry.transaction.intent == ContinuationIntent::OwnerContinue
                && valid_continuation_identifier(&entry.transaction.operation_id)
                && valid_continuation_identifier(&entry.transaction.action_epoch)
                && valid_continuation_identifier(&entry.transaction.base_turn_id)
                && entry
                    .transaction
                    .superseded_auto_recovery_id
                    .as_deref()
                    .is_none_or(valid_continuation_identifier)
                && match entry.transaction.status {
                    OwnerContinuationStatus::Submitted => entry
                        .transaction
                        .accepted_turn_id
                        .as_deref()
                        .is_some_and(|turn_id| {
                            valid_continuation_identifier(turn_id)
                                && turn_id != entry.transaction.base_turn_id
                        }),
                    _ => {
                        entry.transaction.accepted_turn_id.is_none()
                            && !entry.transaction.budget_reconciled
                    }
                }
        })
        && {
            let mut identities = std::collections::HashSet::new();
            ledger
                .continuations
                .iter()
                .all(|entry| identities.insert(&entry.transaction.operation_id))
        }
}

fn import_startup_recovery_evidence(ledger: &RecoveryLedger) {
    if let Ok(mut states) = recovery_states().lock() {
        for entry in &ledger.continuations {
            if entry.transaction.status == OwnerContinuationStatus::Reserved {
                // A reservation has no mutation evidence. It belongs to the
                // previous process epoch and must not block a fresh native
                // observation of the same deterministic thread/turn operation.
                continue;
            }
            let state = states.entry(entry.thread_id.clone()).or_default();
            let mut transaction = entry.transaction.clone();
            transaction.status = match transaction.status {
                OwnerContinuationStatus::Committing => OwnerContinuationStatus::Uncertain,
                other => other,
            };
            state
                .continuations
                .entry(transaction.operation_id.clone())
                .or_insert(transaction);
        }
        let now = Instant::now();
        let wall_now_ms = chrono::Utc::now().timestamp_millis();
        let current_checkpoint =
            ledger_is_current(ledger, &ledger.config_scope, wall_now_ms / 1000);
        for turn in &ledger.turns {
            if import_terminal_failure(&mut states, turn, now, wall_now_ms) {
                continue;
            }
            let Some(context) = turn.context.as_ref() else {
                continue;
            };
            let possibly_submitted = current_checkpoint
                && matches!(
                    turn.phase,
                    RecoveryPhase::AwaitingContinuation | RecoveryPhase::CommittingRecovery
                )
                && (turn.submitted > 0 || turn.phase == RecoveryPhase::CommittingRecovery);
            if possibly_submitted {
                states.entry(context.desktop_thread_id.clone()).or_default();
            }
            let Some(state) = states.get_mut(&context.desktop_thread_id) else {
                continue;
            };
            if (!possibly_submitted && (turn.submitted == 0 || state.continuations.is_empty()))
                || state.tracked.is_some()
            {
                continue;
            }
            state.submitted = turn.submitted.saturating_add(u32::from(
                turn.phase == RecoveryPhase::CommittingRecovery && !turn.commit_charged,
            ));
            state.tracked = Some(context.clone());
            state.tracked_epoch = Some(state.action_epoch.clone());
            make_automatic_budget_dormant(state);
        }
    } else {
        RECOVERY_STORAGE_HEALTHY.store(false, Ordering::SeqCst);
    }
}

fn ensure_owner_ledger_loaded() {
    OWNER_LEDGER_LOADED.get_or_init(|| {
        // Fixtures must never read or mutate a running user's recovery ledger.
        #[cfg(not(test))]
        {
            let loaded = match std::fs::read(recovery_path()) {
                Ok(bytes) => serde_json::from_slice::<RecoveryLedger>(&bytes)
                    .ok()
                    .filter(|ledger| validate_ledger(ledger, &crate::process_identity::config_scope_fingerprint()))
                    .map(Some)
                    .ok_or(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err(()),
            };
            match loaded {
                Ok(ledger) => {
                    if let Some(ledger) = &ledger {
                        import_startup_recovery_evidence(ledger);
                    }
                    let _ = STARTUP_LEDGER.set(Mutex::new(ledger));
                }
                Err(()) => {
                    RECOVERY_STORAGE_HEALTHY.store(false, Ordering::SeqCst);
                    log::warn!("[Codex/Recovery] recovery evidence is unreadable; continuation mutation is disabled");
                    let _ = STARTUP_LEDGER.set(Mutex::new(None));
                }
            }
        }
    });
}

/// Load durable transaction tombstones regardless of exit classification/TTL.
/// Only automatic interrupted-request scheduling is limited to crash recovery.
pub(crate) fn capture_startup_recovery(
    classification: crate::app_exit_monitor::PreviousRunClassification,
) {
    ensure_owner_ledger_loaded();
    if !classification.allows_proxy_startup() {
        return;
    }
    if !classification.allows_crash_recovery() {
        if let Some(ledger) = STARTUP_LEDGER.get() {
            if let Ok(mut ledger) = ledger.lock() {
                *ledger = None;
            }
        }
        clear_persisted_recovery();
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedTurn {
    // Admission failures can have an exact header binding without a parsed
    // request, selected provider or replay context. Never invent those fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<TurnRecoveryContext>,
    submitted: u32,
    #[serde(default)]
    phase: RecoveryPhase,
    // Version-1 committing records charged on acknowledgement; version 2
    // charges before send so restore must never add the same charge twice.
    #[serde(default)]
    commit_charged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_failure: Option<PersistedTerminalFailure>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedTerminalFailure {
    turn: ObservedUsageLimitTurn,
    failed_at_ms: i64,
}

impl PersistedTurn {
    fn thread_id(&self) -> Option<&str> {
        self.context
            .as_ref()
            .map(|context| context.desktop_thread_id.as_str())
            .or_else(|| {
                self.terminal_failure
                    .as_ref()
                    .map(|failure| failure.turn.thread_id())
            })
    }

    fn is_valid(&self) -> bool {
        match self.terminal_failure.as_ref() {
            Some(failure) => {
                self.phase == RecoveryPhase::TerminalFailure
                    && !self.commit_charged
                    && failure.turn.is_valid()
                    && failure.failed_at_ms >= failure.turn.observed_at_ms
                    && match self.context.as_ref() {
                        Some(context) => {
                            context.desktop_thread_id == failure.turn.thread_id
                                && failure.turn.model.as_deref().is_none_or(|model| {
                                    context.desktop_eligible
                                        && context.desktop_turn_id.as_deref()
                                            == Some(failure.turn.turn_id.as_str())
                                        && context.observed_at_ms == failure.turn.observed_at_ms
                                        && context.desktop_model == model
                                })
                        }
                        None => self.submitted == 0 && failure.turn.model.is_none(),
                    }
            }
            None => self.context.is_some(),
        }
    }
}

fn import_terminal_failure(
    states: &mut HashMap<String, RecoveryState>,
    turn: &PersistedTurn,
    now: Instant,
    wall_now_ms: i64,
) -> bool {
    let Some(failure) = turn.terminal_failure.as_ref().filter(|_| turn.is_valid()) else {
        return false;
    };
    let Ok(age_ms) = u64::try_from(wall_now_ms.saturating_sub(failure.failed_at_ms)) else {
        return false;
    };
    let age = Duration::from_millis(age_ms);
    let Some(proxy_observed_at) = now.checked_sub(age).filter(|_| age <= RECOVERY_STATE_TTL) else {
        return false;
    };
    let state = states.entry(failure.turn.thread_id.clone()).or_default();
    if state.phase != RecoveryPhase::Idle || state.tracked.is_some() || state.usage_limit.is_some()
    {
        return false;
    }
    state.tracked.clone_from(&turn.context);
    state.tracked_epoch = state.tracked.as_ref().map(|_| state.action_epoch.clone());
    state.submitted = turn.submitted;
    state.usage_limit = Some(UsageLimitCandidate {
        turn: failure.turn.clone(),
        proxy_observed_at: Some(proxy_observed_at),
        native_evidence: NativeUsageLimitEvidence::Absent,
    });
    mark_terminal_failure(state, now);
    true
}

fn ledger_from_states(states: &HashMap<String, RecoveryState>) -> RecoveryLedger {
    ledger_from_states_at(
        states,
        Instant::now(),
        chrono::Utc::now().timestamp_millis(),
    )
}

fn ledger_from_states_at(
    states: &HashMap<String, RecoveryState>,
    now: Instant,
    wall_now_ms: i64,
) -> RecoveryLedger {
    RecoveryLedger {
        version: RECOVERY_LEDGER_VERSION,
        config_scope: crate::process_identity::config_scope_fingerprint(),
        saved_at: wall_now_ms / 1000,
        turns: states
            .values()
            .filter_map(|state| {
                let terminal_failure = (state.phase == RecoveryPhase::TerminalFailure)
                    .then(|| state.terminal_proxy_candidate(now))
                    .flatten()
                    .and_then(|candidate| {
                        let failed_at_ms = wall_now_ms.saturating_sub(
                            now.saturating_duration_since(candidate.proxy_observed_at?)
                                .as_millis() as i64,
                        );
                        (failed_at_ms >= candidate.turn.observed_at_ms).then(|| {
                            PersistedTerminalFailure {
                                turn: candidate.turn.clone(),
                                failed_at_ms,
                            }
                        })
                    });
                // A pending or uncertain mutation never becomes a terminal ticket.
                if terminal_failure.is_none()
                    && (state.tracked.is_none()
                        || (now.saturating_duration_since(state.updated_at) > RECOVERY_STATE_TTL
                            && (state.submitted == 0 || state.continuations.is_empty())))
                {
                    return None;
                }
                Some(PersistedTurn {
                    context: state.tracked.clone(),
                    submitted: state.submitted,
                    phase: if state.phase == RecoveryPhase::Idle && state.usage_limit.is_some() {
                        RecoveryPhase::AwaitingContinuation
                    } else {
                        state.phase
                    },
                    commit_charged: state.commit_charged,
                    terminal_failure,
                })
            })
            .collect(),
        // No wall-clock TTL retires attempted/uncertain owner evidence.
        continuations: states
            .iter()
            .flat_map(|(thread_id, state)| {
                state
                    .continuations
                    .values()
                    .map(|transaction| PersistedContinuation {
                        thread_id: thread_id.clone(),
                        transaction: transaction.clone(),
                    })
            })
            .collect(),
    }
}

#[cfg(not(test))]
fn recovery_path() -> std::path::PathBuf {
    crate::config::get_app_config_dir()
        .join("logs")
        .join(RECOVERY_FILE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryPersistenceError {
    TooLarge,
    Serialization,
    AtomicWrite,
    FileSync,
    #[cfg(unix)]
    DirectorySync,
}

fn synchronize_recovery_ledger(path: &std::path::Path) -> Result<(), RecoveryPersistenceError> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|_| RecoveryPersistenceError::FileSync)?;
    #[cfg(unix)]
    std::fs::File::open(
        path.parent()
            .ok_or(RecoveryPersistenceError::DirectorySync)?,
    )
    .and_then(|directory| directory.sync_all())
    .map_err(|_| RecoveryPersistenceError::DirectorySync)?;
    Ok(())
}

fn persist_ledger_to_path(
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<(), RecoveryPersistenceError> {
    persist_ledger_to_path_with_sync(path, bytes, synchronize_recovery_ledger)
}

fn persist_ledger_to_path_with_sync(
    path: &std::path::Path,
    bytes: &[u8],
    synchronize: impl FnOnce(&std::path::Path) -> Result<(), RecoveryPersistenceError>,
) -> Result<(), RecoveryPersistenceError> {
    if bytes.len() > MAX_RECOVERY_LEDGER_BYTES {
        return Err(RecoveryPersistenceError::TooLarge);
    }
    crate::config::atomic_write_private(path, bytes)
        .map_err(|_| RecoveryPersistenceError::AtomicWrite)?;
    // atomic_write flushes buffers but does not fsync. Authorize only after
    // the evidence reaches this durable-write boundary. Any error propagates.
    synchronize(path)
}

fn persist_states_to_path(
    states: &HashMap<String, RecoveryState>,
    path: &std::path::Path,
) -> Result<(), RecoveryPersistenceError> {
    let bytes = serde_json::to_vec(&ledger_from_states(states))
        .map_err(|_| RecoveryPersistenceError::Serialization)?;
    persist_ledger_to_path(path, &bytes)
}

fn persist_states(states: &mut RecoveryStates) -> bool {
    persist_states_at(states, Instant::now())
}

fn persist_states_at(states: &mut RecoveryStates, now: Instant) -> bool {
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return false;
    }
    #[cfg(test)]
    RECOVERY_PERSIST_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
    #[cfg(not(test))]
    if persist_states_to_path(states, &recovery_path()).is_err() {
        RECOVERY_STORAGE_HEALTHY.store(false, Ordering::SeqCst);
        log::warn!(
            "[Codex/Recovery] failed to persist continuation evidence; mutation is disabled"
        );
        return false;
    }
    states.last_persisted_at = Some(now);
    true
}

fn refresh_recovery_lease(
    states: &mut RecoveryStates,
    context: &TurnRecoveryContext,
    phase: RecoveryPhase,
    now: Instant,
) -> bool {
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return false;
    }
    let Some(state) = states.get_mut(&context.desktop_thread_id) else {
        return false;
    };
    if state.phase != phase
        || state
            .tracked
            .as_ref()
            .is_none_or(|tracked| tracked.recovery_id != context.recovery_id)
    {
        return false;
    }
    state.updated_at = now;
    // Callers hold the recovery lock, so simultaneous heartbeats share the
    // snapshot and its timestamp with both automatic and owner transitions.
    if states.last_persisted_at.is_none_or(|previous| {
        now.saturating_duration_since(previous) >= RECOVERY_CHECKPOINT_INTERVAL
    }) {
        return persist_states_at(states, now);
    }
    true
}

fn retire_automatic_scheduling_for_exit(state: &mut RecoveryState) -> bool {
    let now = Instant::now();
    let keep_terminal =
        state.phase == RecoveryPhase::TerminalFailure && state.has_terminal_proxy_evidence(now);
    let terminal = keep_terminal.then(|| state.usage_limit.take()).flatten();
    let keep_budget = state.submitted > 0
        && state.tracked.is_some()
        && (!state.continuations.is_empty()
            || (now.saturating_duration_since(state.updated_at) <= RECOVERY_STATE_TTL
                && matches!(
                    state.phase,
                    RecoveryPhase::CommittingRecovery | RecoveryPhase::AwaitingContinuation
                )));
    if keep_terminal {
        mark_terminal_failure(state, now);
    } else if keep_budget {
        make_automatic_budget_dormant(state);
    } else {
        reset_automatic_state(state, true);
    }
    advance_action_epoch(state);
    if let Some(mut terminal) = terminal {
        terminal.native_evidence = NativeUsageLimitEvidence::Absent;
        state.usage_limit = Some(terminal);
    }
    keep_terminal || keep_budget || !state.continuations.is_empty()
}

/// An explicit exit retires automatic crash scheduling, not exact passive
/// failures or durable owner mutation evidence. Preserve malformed documents.
pub(crate) fn clear_persisted_recovery() {
    ensure_owner_ledger_loaded();
    if let Ok(mut states) = recovery_states().lock() {
        states.retain(|_, state| retire_automatic_scheduling_for_exit(state));
        persist_states(&mut states);
    }
}

fn ledger_is_current(ledger: &RecoveryLedger, config_scope: &str, now: i64) -> bool {
    ledger.config_scope == config_scope
        && ledger.saved_at <= now
        && now.saturating_sub(ledger.saved_at) <= RECOVERY_STATE_TTL.as_secs() as i64
}

fn should_skip_reserved_only_turn(
    turn: &PersistedTurn,
    continuations: &[PersistedContinuation],
) -> bool {
    if turn.submitted != 0
        || !matches!(
            turn.phase,
            RecoveryPhase::AwaitingContinuation | RecoveryPhase::TerminalFailure
        )
        || turn.commit_charged
    {
        return false;
    }
    let Some(context) = &turn.context else {
        return false;
    };
    let Some(desktop_turn_id) = context.desktop_turn_id.as_deref() else {
        return false;
    };
    let same_thread = continuations
        .iter()
        .filter(|entry| entry.thread_id == context.desktop_thread_id);
    let mut found_owner_evidence = false;
    for entry in same_thread {
        if entry.transaction.status != OwnerContinuationStatus::Reserved {
            return false;
        }
        if entry.transaction.base_turn_id == desktop_turn_id {
            found_owner_evidence = true;
        }
    }
    found_owner_evidence
}

/// Called only after proxy takeover restoration. Recovery is production-safe:
/// it reconnects an exact Desktop thread, never starts development commands.
pub(crate) fn restore_after_startup(
    classification: crate::app_exit_monitor::PreviousRunClassification,
    db: &crate::database::Database,
) {
    let budget = crate::settings::get_settings().stream_recovery_budget();
    if !classification.allows_crash_recovery() {
        return;
    }
    let ledger = STARTUP_LEDGER
        .get()
        .and_then(|captured| captured.lock().ok().and_then(|mut ledger| ledger.take()));
    restore_ledger(ledger, budget, db);
}

fn restore_ledger(ledger: Option<RecoveryLedger>, budget: u32, db: &crate::database::Database) {
    let Some(ledger) = ledger.filter(|ledger| {
        ledger_is_current(
            ledger,
            &crate::process_identity::config_scope_fingerprint(),
            chrono::Utc::now().timestamp(),
        )
    }) else {
        return;
    };
    let continuations = &ledger.continuations;
    for turn in ledger.turns {
        if should_skip_reserved_only_turn(&turn, continuations) {
            // A previous process may have checkpointed an unsubmitted
            // usage-limit turn alongside an owner reservation. The
            // reservation has no mutation evidence and was discarded during
            // import, so restoring this turn would veto a fresh native
            // observation of the same thread and turn.
            continue;
        }
        let Some(mut context) = turn.context else {
            continue;
        };
        let submitted = turn.submitted.saturating_add(u32::from(
            turn.phase == RecoveryPhase::CommittingRecovery && !turn.commit_charged,
        ));
        if budget > 0 {
            context.max_recoveries = context.max_recoveries.min(budget);
        }
        let dormant = matches!(
            turn.phase,
            RecoveryPhase::AwaitingContinuation
                | RecoveryPhase::TerminalFailure
                | RecoveryPhase::CommittingRecovery
        ) || (submitted > 0 && (budget == 0 || submitted >= context.max_recoveries));
        let provider_matches = db
            .get_provider_by_id(&context.durable_provider_id, "codex")
            .ok()
            .flatten()
            .is_some_and(|provider| durable_provider_matches(&context, &provider));
        if context.desktop_thread_id.is_empty()
            || (!dormant && (budget == 0 || submitted >= context.max_recoveries))
            || !provider_matches
        {
            continue;
        }
        if let Ok(mut states) = recovery_states().lock() {
            let state = states.entry(context.desktop_thread_id.clone()).or_default();
            // Strict startup import may already retain a dormant spent cap
            // alongside owner evidence. It is not a newly observed request;
            // only this exact saved generation may resume normal automatic
            // crash policy. A live newer request still wins unconditionally.
            let imported_same_generation_budget = !state.continuations.is_empty()
                && state.phase == RecoveryPhase::AwaitingContinuation
                && state.submitted == submitted
                && state
                    .tracked
                    .as_ref()
                    .is_some_and(|tracked| tracked.recovery_id == context.recovery_id);
            if (state.tracked.is_some() && !imported_same_generation_budget)
                || has_owner_transaction_for_current_epoch(state)
            {
                continue;
            }
            state.submitted = submitted;
            state.phase = if turn.phase == RecoveryPhase::TerminalFailure {
                RecoveryPhase::TerminalFailure
            } else if dormant {
                RecoveryPhase::AwaitingContinuation
            } else {
                RecoveryPhase::Idle
            };
            state.tracked = dormant.then(|| context.clone());
            state.tracked_epoch = dormant.then(|| state.action_epoch.clone());
        }
        if dormant {
            continue;
        }
        schedule_turn_recovery(context, "app_crash_interrupted_turn");
    }
}

pub(crate) fn provider_fingerprint(provider: &crate::provider::Provider) -> String {
    use sha2::{Digest, Sha256};
    #[cfg(test)]
    PROVIDER_FINGERPRINT_CALLS.with(|calls| calls.set(calls.get() + 1));
    let serialized = serde_json::to_vec(&provider.settings_config).unwrap_or_default();
    hex::encode(Sha256::digest(serialized))
}

fn durable_provider_matches(
    context: &TurnRecoveryContext,
    provider: &crate::provider::Provider,
) -> bool {
    provider.id == context.durable_provider_id
        && provider_fingerprint(provider) == context.provider_fingerprint
}

#[cfg(test)]
thread_local! {
    static PROVIDER_FINGERPRINT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RECOVERY_PROVIDER_ROW_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(not(test))]
static RECOVERY_DATABASE: OnceLock<Weak<Database>> = OnceLock::new();

#[cfg(not(test))]
pub(crate) fn register_database(db: &Arc<Database>) {
    let _ = RECOVERY_DATABASE.set(Arc::downgrade(db));
}

// One binding per reservation, shared between the scheduler and authorization.
struct RecoveryProviderBinding {
    db: Weak<Database>,
    cached_match: Mutex<Option<(ProviderRevision, bool)>>,
}

impl RecoveryProviderBinding {
    fn new(db: Weak<Database>) -> Self {
        Self {
            db,
            cached_match: Mutex::new(None),
        }
    }

    fn is_current(
        &self,
        context: &TurnRecoveryContext,
        next_attempt: u32,
        current_budget: Option<u32>,
    ) -> bool {
        current_budget.is_some_and(|budget| {
            recovery_policy_allows_attempt(context, next_attempt, budget)
                && self.provider_matches(context) == Some(true)
        })
    }

    fn provider_matches(&self, context: &TurnRecoveryContext) -> Option<bool> {
        let db = self.db.upgrade()?;
        let mut cached = self.cached_match.lock().ok()?;
        let revision = db.provider_revision().ok()?;
        if let Some((_, matches)) = cached.filter(|(previous, _)| *previous == revision) {
            return Some(matches);
        }

        #[cfg(test)]
        RECOVERY_PROVIDER_ROW_LOOKUPS.with(|calls| calls.set(calls.get() + 1));
        let matches = db
            .get_provider_by_id(&context.durable_provider_id, "codex")
            .ok()?
            .is_some_and(|provider| durable_provider_matches(context, &provider));
        // SQLite may have changed between the revision sample and row read.
        if db.provider_revision().ok()? != revision {
            return None;
        }
        *cached = Some((revision, matches));
        Some(matches)
    }
}

#[cfg(not(test))]
fn recovery_binding_is_current(
    binding: &RecoveryProviderBinding,
    context: &TurnRecoveryContext,
    next_attempt: u32,
) -> bool {
    binding.is_current(
        context,
        next_attempt,
        crate::settings::codex_recovery_budget_for_provider(&context.durable_provider_id),
    )
}

fn recovery_policy_allows_attempt(
    context: &TurnRecoveryContext,
    next_attempt: u32,
    current_budget: u32,
) -> bool {
    next_attempt > 0 && next_attempt <= context.max_recoveries && next_attempt <= current_budget
}

// Automatic continuation has a narrower policy than a deliberate ribbon action.
// In particular, an upstream operation whose result is unknown must not start
// another turn by either path.
fn forward_recovery_decision(
    error: &super::error::ProxyError,
    reason: &'static str,
) -> RecoveryDecision {
    use super::error::ProxyError;
    match error {
        ProxyError::ForwardFailed(_)
        | ProxyError::Timeout(_)
        | ProxyError::StreamIdleTimeout(_)
        | ProxyError::AllProvidersCircuitOpen
        | ProxyError::NoAvailableProvider
        | ProxyError::MaxRetriesExceeded
        | ProxyError::ProviderUnhealthy(_) => RecoveryDecision::Recover(reason),
        ProxyError::UpstreamError {
            status,
            body: Some(body),
        } => final_http_recovery_decision(*status, body.as_bytes(), false, true, reason),
        // The forwarder represents an inspected, empty body as Some("").
        // None means the error entity was not readable; it may hide a veto.
        ProxyError::UpstreamError { body: None, .. } => RecoveryDecision::Ignore,
        ProxyError::AdmissionQueueTimeout { .. }
        | ProxyError::NoProvidersConfigured
        | ProxyError::DatabaseError(_)
        | ProxyError::ConfigError(_)
        | ProxyError::TransformError(_)
        | ProxyError::InvalidRequest(_)
        | ProxyError::AuthError(_)
        | ProxyError::RequestHealthBlocked(_)
        | ProxyError::Internal(_)
        | ProxyError::ResponseBodyTooLarge(_) => RecoveryDecision::Manual,
        ProxyError::ResponsePending(_)
        | ProxyError::AlreadyRunning
        | ProxyError::NotRunning
        | ProxyError::ShutdownInProgress
        | ProxyError::BindFailed(_)
        | ProxyError::StopTimeout
        | ProxyError::StopFailed(_) => RecoveryDecision::Ignore,
    }
}

fn recovery_http_status_is_terminal(status: u16) -> bool {
    (400..600).contains(&status) && status != http::StatusCode::FAILED_DEPENDENCY.as_u16()
}

#[cfg(test)]
thread_local! {
    static FINAL_HTTP_JSON_PARSE_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
pub(super) fn take_final_http_json_parse_work_for_test() -> (usize, usize) {
    FINAL_HTTP_JSON_PARSE_WORK.with(std::cell::Cell::take)
}

/// Parse final HTTP error evidence once so adapters can also use the decoded value.
pub(super) fn parse_final_http_error_json(body: &[u8]) -> serde_json::Result<Value> {
    #[cfg(test)]
    FINAL_HTTP_JSON_PARSE_WORK.with(|work| {
        let (passes, bytes) = work.get();
        work.set((passes + 1, bytes + body.len()));
    });
    serde_json::from_slice(body)
}

/// Classify a fully received HTTP error before a response adapter can strip
/// its policy. An empty body is definitive by status, but unreadable JSON
/// can hide an exclusion or retry veto.
pub(super) fn final_http_recovery_decision(
    status: u16,
    body: &[u8],
    expects_json: bool,
    allow_automatic: bool,
    reason: &'static str,
) -> RecoveryDecision {
    if !recovery_http_status_is_terminal(status) || body.len() > MAX_RECOVERY_BODY_BYTES {
        return RecoveryDecision::Ignore;
    }
    match parse_final_http_error_json(body.trim_ascii()) {
        Ok(payload) => {
            parsed_final_http_recovery_decision(status, &payload, allow_automatic, reason)
        }
        Err(_) => unparsed_final_http_recovery_decision(
            status,
            body,
            expects_json,
            allow_automatic,
            reason,
        ),
    }
}

/// A completed body that failed to parse as JSON may be empty or plaintext.
/// Neither malformed structured data nor an SSE frame is plain-text evidence.
pub(super) fn unparsed_final_http_recovery_decision(
    status: u16,
    body: &[u8],
    expects_json: bool,
    allow_automatic: bool,
    reason: &'static str,
) -> RecoveryDecision {
    if !recovery_http_status_is_terminal(status) || body.len() > MAX_RECOVERY_BODY_BYTES {
        return RecoveryDecision::Ignore;
    }
    let body = body.trim_ascii();
    if body.is_empty() {
        return parsed_final_http_recovery_decision(status, &Value::Null, allow_automatic, reason);
    }
    let stream = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    if expects_json
        || matches!(body.first(), Some(b'{' | b'[' | b'"'))
        || stream.split(|byte| *byte == b'\n').any(|line| {
            let field = line.trim_ascii_end().split(|byte| *byte == b':').next();
            matches!(field, Some(b"" | b"data" | b"event" | b"id" | b"retry"))
                && !line.trim_ascii().is_empty()
        })
    {
        return RecoveryDecision::Ignore;
    }
    let Ok(plain) = std::str::from_utf8(body) else {
        return RecoveryDecision::Ignore;
    };
    parsed_final_http_recovery_decision(
        status,
        &Value::String(plain.to_owned()),
        allow_automatic,
        reason,
    )
}

/// Apply the same terminal policy to a payload already decoded by an adapter.
/// Callers must prove framing and enforce MAX_RECOVERY_BODY_BYTES before parsing.
pub(super) fn parsed_final_http_recovery_decision(
    status: u16,
    payload: &Value,
    allow_automatic: bool,
    reason: &'static str,
) -> RecoveryDecision {
    if !recovery_http_status_is_terminal(status) {
        return RecoveryDecision::Ignore;
    }
    // Forwarded permission responses may include usage-limit wording. The
    // upstream boundary must honor the stable permission category before the
    // generic quota/manual policy can publish a recovery candidate.
    if terminal_error_code("error", payload) == Some("permission_denied")
        && super::providers::codex_terminal::has_usage_limit_evidence(payload)
    {
        return RecoveryDecision::Ignore;
    }
    blocking_terminal_decision(
        "error",
        payload,
        reason,
        allow_automatic && super::providers::codex_terminal::http_error_status_is_retryable(status),
        status == http::StatusCode::FORBIDDEN.as_u16(),
    )
}

fn blocking_terminal_decision(
    event_name: &str,
    payload: &Value,
    reason: &'static str,
    automatic_allowed: bool,
    auth_status: bool,
) -> RecoveryDecision {
    if terminal_excludes_manual_continuation(event_name, payload) {
        return RecoveryDecision::Ignore;
    }
    let facts = usage_limit_facts(event_name, payload);
    let temporary = facts.temporary;
    if facts.period.is_some() || (temporary && auth_status) || (!temporary && facts.deferred_typed)
    {
        return RecoveryDecision::DeferredUsageLimit;
    }
    // An upstream `retryable: false` (or canonical non-retryable code/message)
    // is authoritative even when the transport status is normally retryable.
    // Preserve a manual ribbon candidate, but never turn an explicit refusal
    // into an automatic prompt replay.
    if facts.retry_decision == Some(false) {
        return RecoveryDecision::Manual;
    }
    match terminal_error_code(event_name, payload) {
        None if automatic_allowed => RecoveryDecision::Recover(reason),
        // Do not promote an ambiguous quota/billing reply to an exact usage limit.
        Some("insufficient_quota") => RecoveryDecision::Ignore,
        _ => RecoveryDecision::Manual,
    }
}

#[cfg(test)]
fn forward_error_is_recoverable(error: &super::error::ProxyError) -> bool {
    matches!(
        forward_recovery_decision(error, "test"),
        RecoveryDecision::Recover(_)
    )
}

pub(crate) fn handle_recovery_forward_error(
    context: TurnRecoveryContext,
    error: &super::error::ProxyError,
    reason: &'static str,
) {
    apply_recovery_decision(&context, forward_recovery_decision(error, reason));
}

/// Record one terminal result for the currently owned request. Registering
/// evidence and deciding whether an automatic attempt owns the turn are one
/// transition: a poll cannot publish a clickable ticket between the two.
fn observe_final_blocking_failure(
    context: &TurnRecoveryContext,
    automatic_reason: Option<&'static str>,
) {
    let next_attempt = {
        let Ok(mut states) = recovery_states().lock() else {
            return;
        };
        let Some(state) = states.get_mut(&context.desktop_thread_id) else {
            return;
        };
        if !owns_active_proxy_turn(state, context) {
            return;
        }
        let now = Instant::now();
        state.usage_limit = UsageLimitCandidate::from_active_proxy_turn(state, context, now);
        let next_attempt =
            automatic_reason.and_then(|_| reserve_recovery_state(state, context, now));
        if next_attempt.is_none() {
            // A final error does not refund the cap or admit a second callback
            // for this request. A new user action advances the epoch instead.
            if state.usage_limit.is_some() && context.desktop_turn_id.is_some() {
                // Preserve a distinct, persisted definitive failure. It is
                // eligible for an exact native/manual ribbon projection but
                // can never be mistaken for an interrupted request on restart.
                mark_terminal_failure(state, now);
            } else if context.desktop_turn_id.is_some() || state.submitted > 0 {
                make_automatic_budget_dormant(state);
            } else {
                reset_automatic_state(state, false);
                if state.continuations.is_empty() {
                    states.remove(&context.desktop_thread_id);
                }
            }
        }
        if persist_states(&mut states) {
            next_attempt
        } else {
            // No task was dispatched if the reservation could not be saved.
            if next_attempt.is_some() {
                if let Some(state) = states.get_mut(&context.desktop_thread_id) {
                    make_automatic_budget_dormant(state);
                }
            }
            None
        }
    };
    if let Some(reason) = automatic_reason {
        dispatch_reserved_recovery(context, reason, next_attempt);
    }
}

/// A locally rejected Responses request has no upstream retry to await and no
/// usable body/provider binding for automatic recovery. Its verified header
/// identity can only corroborate a fresh, exact native main-chat failure.
pub(super) fn observe_final_request_admission_failure(
    thread_id: &str,
    turn_id: &str,
    observed_at_ms: i64,
) {
    let turn = ObservedUsageLimitTurn {
        thread_id: thread_id.to_owned(),
        turn_id: turn_id.to_owned(),
        model: None,
        model_provider: None,
        observed_at_ms,
    };
    if !turn.is_valid() {
        return;
    }
    ensure_owner_ledger_loaded();
    if let Ok(mut states) = recovery_states().lock() {
        let now = Instant::now();
        prune_stale_recovery_states(&mut states, now);
        let state = states.entry(turn.thread_id.clone()).or_default();
        if matches!(
            state.phase,
            RecoveryPhase::ActiveRequest
                | RecoveryPhase::ReservedRecovery
                | RecoveryPhase::CommittingRecovery
        ) || state.tracked.as_ref().is_some_and(|tracked| {
            tracked.observed_at_ms > observed_at_ms
                || (state.phase == RecoveryPhase::AwaitingContinuation
                    && tracked.desktop_turn_id.as_deref() == Some(turn_id))
        }) || state.usage_limit.as_ref().is_some_and(|candidate| {
            candidate.turn.observed_at_ms >= observed_at_ms
                || (candidate.turn.turn_id == turn_id && candidate.has_current_observation(now))
        }) {
            // A second, malformed request cannot displace active retries, an
            // uncertain/settled mutation, or stronger evidence for this turn.
            return;
        }
        state.usage_limit = Some(UsageLimitCandidate {
            turn,
            proxy_observed_at: Some(now),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        mark_terminal_failure(state, now);
        persist_states(&mut states);
    }
}

pub(super) fn observe_final_turn_interruption(context: &TurnRecoveryContext, reason: &'static str) {
    // This is downstream of request replay. Starting a new turn here never
    // replays tool calls or text from the failed request.
    observe_final_blocking_failure(context, Some(reason));
}

impl ObservedUsageLimitTurn {
    pub(crate) fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub(crate) fn binding(&self) -> (&str, &str, i64) {
        (&self.thread_id, &self.turn_id, self.observed_at_ms)
    }

    pub(crate) fn is_valid(&self) -> bool {
        valid_continuation_identifier(&self.thread_id)
            && valid_continuation_identifier(&self.turn_id)
            && self
                .model
                .as_deref()
                .is_none_or(|model| exact_recovery_model(model).is_some())
            && self
                .model_provider
                .as_deref()
                .is_none_or(valid_continuation_identifier)
            && self.observed_at_ms > 0
    }

    pub(crate) fn is_valid_main_chat_proxy_turn(&self) -> bool {
        self.model.is_some() && self.is_valid()
    }
}

pub(crate) fn proxy_recovery_scan_turns() -> Vec<ProxyRecoveryScanTurn> {
    ensure_owner_ledger_loaded();
    recovery_states()
        .lock()
        .map(|states| states.proxy_recovery_scan_turns())
        .unwrap_or_default()
}

// Tests that only assert ticket identity use the receipt shape. Production scans
// keep the additional trusted request-model evidence in the outbound wrapper.
#[cfg(test)]
pub(crate) fn proxy_usage_limit_turns() -> Vec<ProxyUsageLimitTurn> {
    proxy_recovery_scan_turns()
        .into_iter()
        .map(|scan| scan.turn)
        .collect()
}

pub(crate) fn record_native_usage_limit_scan_result(
    result: Result<NativeUsageLimitSnapshot, NativeUsageRefreshError>,
) {
    ensure_owner_ledger_loaded();
    let Ok(mut states) = recovery_states().lock() else {
        return;
    };
    let now = Instant::now();
    let durable_change = match result {
        Ok(snapshot) => states.apply_native_usage_limit_snapshot_at(Some(snapshot), now),
        Err(error) => {
            states.apply_native_usage_limit_scan_failure(error, now);
            false
        }
    };
    if durable_change {
        persist_states(&mut states);
    }
}

#[cfg(test)]
pub(crate) fn replace_native_usage_limit_candidates(snapshot: Option<NativeUsageLimitSnapshot>) {
    record_native_usage_limit_scan_result(
        snapshot.ok_or(NativeUsageRefreshError::ObserverUnavailable),
    );
}

pub(crate) fn clear_native_usage_limit_candidates() {
    ensure_owner_ledger_loaded();
    let Ok(mut states) = recovery_states().lock() else {
        return;
    };
    states.clear_native_usage_limit_snapshot();
}

impl RecoveryStates {
    fn proxy_recovery_scan_turns(&self) -> Vec<ProxyRecoveryScanTurn> {
        self.proxy_recovery_scan_turns_at(Instant::now())
    }

    fn proxy_recovery_scan_turns_at(&self, now: Instant) -> Vec<ProxyRecoveryScanTurn> {
        self.threads
            .values()
            .filter_map(|state| state.proxy_candidate_for_native_scan(now))
            .map(|candidate| ProxyRecoveryScanTurn {
                turn: ProxyUsageLimitTurn {
                    thread_id: candidate.turn.thread_id.clone(),
                    turn_id: candidate.turn.turn_id.clone(),
                    observed_at_ms: candidate.turn.observed_at_ms,
                },
                request_model: candidate.request_model_for_scan().map(str::to_owned),
            })
            .collect()
    }

    #[cfg(test)]
    fn replace_native_usage_limit_snapshot(
        &mut self,
        turns: Vec<ObservedUsageLimitTurn>,
        conflicting_thread_ids: Vec<String>,
        complete: bool,
    ) {
        self.replace_native_usage_limit_snapshot_at(
            turns,
            conflicting_thread_ids,
            complete,
            Instant::now(),
        );
    }

    #[cfg(test)]
    fn replace_native_usage_limit_snapshot_at(
        &mut self,
        turns: Vec<ObservedUsageLimitTurn>,
        conflicting_thread_ids: Vec<String>,
        complete: bool,
        now: Instant,
    ) {
        self.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                candidates: turns,
                conflicting_thread_ids,
                complete,
                ..Default::default()
            }),
            now,
        );
    }

    #[cfg(test)]
    fn apply_native_usage_limit_snapshot(
        &mut self,
        snapshot: Option<NativeUsageLimitSnapshot>,
    ) -> bool {
        self.apply_native_usage_limit_snapshot_at(snapshot, Instant::now())
    }

    fn apply_native_usage_limit_snapshot_at(
        &mut self,
        snapshot: Option<NativeUsageLimitSnapshot>,
        now: Instant,
    ) -> bool {
        let Some(mut snapshot) = snapshot else {
            // Runnable bindings expire normally. The manual count requires
            // a verified renderer, so withdraw it when the scan is unavailable.
            self.native_usage_limit_scan = None;
            self.displaced_saved_interruptions.clear();
            self.threads.retain(|_, state| {
                state.manual_recovery.take().is_none() || state.has_other_recovery_evidence()
            });
            return false;
        };
        let complete = snapshot.complete;
        let scan_in_progress = snapshot.scan_in_progress;
        let now_ms = chrono::Utc::now().timestamp_millis();
        // Keep a fresh contradiction across the rotating saved discovery pages.
        // These observations only suppress the exact saved head in the ribbon.
        self.displaced_saved_interruptions
            .retain(|_, receipt| receipt.expires_at >= now);
        for receipt in std::mem::take(&mut snapshot.displaced_saved_interruptions) {
            let read_at_ms = receipt.read_at_ms;
            let Some(expires_at) = native_recovery_expiry(now, now_ms, read_at_ms) else {
                continue;
            };
            let entry = self.displaced_saved_interruptions.entry(receipt.head);
            if matches!(&entry, Entry::Occupied(previous) if previous.get().read_at_ms >= read_at_ms)
            {
                continue;
            }
            entry.insert_entry(SavedInterruptionDisplacement {
                read_at_ms,
                expires_at,
            });
        }
        let (durable_change, tool_exclusions) =
            merge_native_usage_limit_candidates_at(&mut self.threads, snapshot, now, now_ms);
        self.native_usage_limit_scan = Some(NativeUsageLimitScanReceipt {
            observed_at: now,
            outcome: Ok(VerifiedNativeUsageLimitScan {
                verified_at_ms: now_ms,
                complete,
                scan_in_progress,
                tool_exclusions,
            }),
        });
        durable_change
    }

    fn apply_native_usage_limit_scan_failure(
        &mut self,
        error: NativeUsageRefreshError,
        now: Instant,
    ) {
        use NativeUsageRefreshError::*;

        let previous_failure = self
            .native_usage_limit_scan
            .as_ref()
            .and_then(|receipt| receipt.outcome.as_ref().err());
        match error {
            DesktopNotRunning | DesktopNotLinked => {
                if !matches!(previous_failure, Some(DesktopNotRunning | DesktopNotLinked)) {
                    self.clear_native_usage_limit_snapshot();
                }
            }
            ObserverUnavailable | DesktopConnecting => {
                // Keep the original expiry and action cutoff for detection.
                // Only a fresh positive scan can restore dispatch authority.
                if previous_failure.is_none() {
                    for state in self.threads.values_mut() {
                        if let Some(manual) = state.manual_recovery.as_mut() {
                            manual.readiness =
                                manual.readiness.min(ManualRecoveryReadiness::Detected);
                        }
                    }
                }
            }
            ScanTimedOut | ObserverStopped => return,
        }
        self.native_usage_limit_scan = Some(NativeUsageLimitScanReceipt {
            observed_at: now,
            outcome: Err(error),
        });
    }

    fn clear_native_usage_limit_snapshot(&mut self) {
        self.native_usage_limit_scan = None;
        self.displaced_saved_interruptions.clear();
        merge_native_usage_limit_candidates(
            &mut self.threads,
            NativeUsageLimitSnapshot {
                complete: true,
                ..Default::default()
            },
        );
    }

    fn usage_limit_resume_count(&self) -> UsageLimitResumeCount {
        self.usage_limit_resume_count_at(Instant::now())
    }

    fn current_native_usage_limit_scan_receipt(
        &self,
        now: Instant,
    ) -> Option<&NativeUsageLimitScanReceipt> {
        self.native_usage_limit_scan.as_ref().filter(|scan| {
            now.saturating_duration_since(scan.observed_at) <= NATIVE_USAGE_LIMIT_CONFIRMATION_TTL
        })
    }

    fn current_native_usage_limit_scan(
        &self,
        now: Instant,
    ) -> Option<&VerifiedNativeUsageLimitScan> {
        self.current_native_usage_limit_scan_receipt(now)?
            .outcome
            .as_ref()
            .ok()
    }

    fn manual_proxy_failures_at(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = (i64, uuid::Uuid)> + '_ {
        let handoff_available = cfg!(any(windows, target_os = "macos", target_os = "linux"))
            && self.current_native_usage_limit_scan(now).is_none();
        handoff_available
            .then_some(&self.threads)
            .into_iter()
            .flatten()
            .filter_map(move |(thread_id, state)| {
                let candidate = state.manual_proxy_failure_at(now)?;
                if candidate.turn.thread_id != *thread_id {
                    return None;
                }
                canonical_local_uuid(thread_id).map(|id| (candidate.turn.observed_at_ms, id))
            })
    }

    fn latest_manual_proxy_failure_url_at(&self, now: Instant) -> Option<String> {
        let (_, thread_id) = self.manual_proxy_failures_at(now).max()?;
        Some(format!("codex://threads/{thread_id}"))
    }

    fn interrupted_head_is_current(&self, thread_id: &str, turn_id: &str, now: Instant) -> bool {
        self.threads.get(thread_id).is_some_and(|state| {
            state.manual_recovery.as_ref().is_some_and(|manual| {
                manual.kind == ManualRecoveryKind::Interrupted
                    && manual.readiness != ManualRecoveryReadiness::Conflicting
                    && manual.is_current(now)
                    && manual.turn.turn_id == turn_id
                    && state.can_observe_manual_recovery(&manual.turn)
            })
        })
    }

    fn saved_interruption_displacement_is_current(
        &self,
        thread_id: &str,
        receipt: &SavedInterruptionDisplacement,
        now: Instant,
    ) -> bool {
        now <= receipt.expires_at
            && self
                .threads
                .get(thread_id)
                .is_none_or(|state| receipt.read_at_ms > state.last_action_at_ms)
    }

    fn usage_limit_resume_count_at(&self, now: Instant) -> UsageLimitResumeCount {
        let outcome = self
            .current_native_usage_limit_scan_receipt(now)
            .map(|receipt| receipt.outcome.as_ref());
        let scan = outcome.and_then(Result::ok);
        let complete = scan.is_some_and(|scan| scan.complete);
        let mut count = 0;
        let mut interrupted_count = 0;
        let mut unloaded_failure_count = 0;
        let mut interrupted_heads = Vec::new();
        let mut open_interrupted_heads = Vec::new();
        let mut bulk_recovery = BulkRecoveryCount::default();
        let mut detected_thread_ids = HashSet::new();
        for (thread_id, state) in &self.threads {
            if let Some(source) = RibbonRecoverySource::current(state, now) {
                detected_thread_ids.insert(thread_id.clone());
                match source.dispatch_readiness(state, now) {
                    Ok(ManualRecoveryReadiness::Ready) => {
                        bulk_recovery.ready_count += 1;
                        count += usize::from(matches!(source, RibbonRecoverySource::UsageLimit(_)));
                    }
                    Ok(ManualRecoveryReadiness::Loadable) => bulk_recovery.loadable_count += 1,
                    _ => {}
                }
            }
            if let Some(manual) = state.manual_recovery.as_ref().filter(|manual| {
                manual.is_current(now)
                    && manual.readiness != ManualRecoveryReadiness::Conflicting
                    && state.can_observe_manual_recovery(&manual.turn)
            }) {
                match manual.kind {
                    ManualRecoveryKind::Interrupted => {
                        interrupted_count += 1;
                        open_interrupted_heads.push(InterruptedChatReference {
                            thread_id: manual.turn.thread_id.clone(),
                            turn_id: manual.turn.turn_id.clone(),
                        });
                        if matches!(
                            RibbonRecoverySource::Manual(manual).dispatch_readiness(state, now),
                            Ok(ManualRecoveryReadiness::Ready)
                        ) {
                            interrupted_heads.push(manual.turn.clone());
                        }
                    }
                    ManualRecoveryKind::UsageLimit => {}
                    ManualRecoveryKind::UnloadedFailure => unloaded_failure_count += 1,
                }
            }
        }
        interrupted_heads.sort_by(|left, right| {
            right
                .read_at_ms
                .cmp(&left.read_at_ms)
                .then_with(|| left.thread_id.cmp(&right.thread_id))
        });
        open_interrupted_heads.sort_by(|left, right| {
            left.thread_id
                .cmp(&right.thread_id)
                .then_with(|| left.turn_id.cmp(&right.turn_id))
        });
        bulk_recovery.detected_count = detected_thread_ids.len();
        UsageLimitResumeCount {
            count,
            bulk_recovery,
            detected_thread_ids,
            displaced_saved_interruptions: self
                .displaced_saved_interruptions
                .iter()
                .filter_map(|(head, receipt)| {
                    let mut buffer = uuid::Uuid::encode_buffer();
                    self.saved_interruption_displacement_is_current(
                        head.thread_id.hyphenated().encode_lower(&mut buffer),
                        receipt,
                        now,
                    )
                    .then_some(*head)
                })
                .collect(),
            interrupted_count,
            unloaded_failure_count,
            proxy_failure_count: self.manual_proxy_failures_at(now).count(),
            interrupted_heads,
            open_interrupted_heads,
            saved_interrupted_heads: Vec::new(),
            saved_interrupted_unconfirmed_count: 0,
            saved_interrupted_unavailable: false,
            saved_interrupted_scan_in_progress: false,
            complete,
            scan_state: match scan {
                Some(scan) if scan.complete => "complete",
                Some(scan) if scan.scan_in_progress => "partial",
                Some(_) => "incomplete",
                None => "unverified",
            },
            scan_verified_at_ms: scan.map(|scan| scan.verified_at_ms),
            scan_error: outcome.and_then(Result::err).copied(),
            tool_exclusions: scan.map(|scan| scan.tool_exclusions).unwrap_or_default(),
        }
    }
}

enum UsageLimitScanObservation {
    Native(ObservedUsageLimitTurn),
    ProxyMainChat {
        model: String,
        model_provider: Option<String>,
        native: Option<ObservedUsageLimitTurn>,
    },
    Manual(ManualRecoveryObservation),
    Conflicting,
}

impl UsageLimitScanObservation {
    fn native_turn(&self) -> Option<&ObservedUsageLimitTurn> {
        match self {
            Self::Native(turn) => Some(turn),
            Self::ProxyMainChat { native, .. } => native.as_ref(),
            Self::Manual(_) | Self::Conflicting => None,
        }
    }

    fn runnable_turn<'a>(&'a self, proxy_turn: Option<&'a UsageLimitCandidate>) -> Option<&'a str> {
        match self {
            Self::Native(turn) => Some(&turn.turn_id),
            Self::ProxyMainChat { native, .. } => native
                .as_ref()
                .map(|turn| turn.turn_id.as_str())
                .or_else(|| proxy_turn.map(|candidate| candidate.turn.turn_id.as_str())),
            _ => None,
        }
    }
}

fn merge_observed_model_provider(
    model_provider: &mut Option<String>,
    peer: &Option<String>,
) -> bool {
    if model_provider.is_none() {
        model_provider.clone_from(peer);
    }
    peer.is_none() || model_provider.as_deref() == peer.as_deref()
}

fn merge_native_usage_limit_candidates(
    states: &mut HashMap<String, RecoveryState>,
    snapshot: NativeUsageLimitSnapshot,
) -> bool {
    merge_native_usage_limit_candidates_at(
        states,
        snapshot,
        Instant::now(),
        chrono::Utc::now().timestamp_millis(),
    )
    .0
}

impl ToolStepExclusions {
    fn allows_terminal(
        &mut self,
        state: &RecoveryState,
        thread_id: &str,
        turn_id: &str,
        model: Option<&str>,
        read_at_ms: i64,
    ) -> bool {
        if state.tracked_epoch.as_deref() != Some(state.action_epoch.as_str())
            || read_at_ms <= state.last_action_at_ms
            || state
                .tool_step_completed_at_ms
                .is_none_or(|at| read_at_ms < at)
            || state
                .tracked
                .as_ref()
                .is_some_and(|tracked| read_at_ms <= tracked.observed_at_ms)
        {
            self.stale += 1;
        } else if !state.tracked.as_ref().is_some_and(|tracked| {
            tracked.desktop_eligible
                && tracked.desktop_thread_id == thread_id
                && tracked.desktop_turn_id.as_deref() == Some(turn_id)
                && model == Some(tracked.desktop_model.as_str())
        }) {
            self.binding += 1;
        } else if has_owner_transaction_for_current_epoch(state) {
            self.owner_busy += 1;
        } else {
            return true;
        }
        false
    }
}

fn merge_native_usage_limit_candidates_at(
    states: &mut HashMap<String, RecoveryState>,
    snapshot: NativeUsageLimitSnapshot,
    now: Instant,
    now_ms: i64,
) -> (bool, ToolStepExclusions) {
    use ManualRecoveryReadiness::{Detected, Loadable, Ready};
    use UsageLimitScanObservation::{Conflicting, Manual, Native, ProxyMainChat};

    let NativeUsageLimitSnapshot {
        candidates: turns,
        conflicting_thread_ids,
        stale_proxy_turns,
        blocked_proxy_turns,
        main_chat_proxy_turns,
        interrupted_turns,
        ready_interrupted_turns,
        loadable_interrupted_turns,
        loadable_usage_limit_turns,
        unloaded_failure_turns,
        unready_turns,
        current_thread_heads,
        complete,
        ..
    } = snapshot;
    let mut observed = HashMap::new();
    for turn in turns.into_iter().filter(ObservedUsageLimitTurn::is_valid) {
        observed
            .entry(turn.thread_id.clone())
            .and_modify(|previous| {
                // Overlapping renderer windows must agree on the turn and
                // every model or provider binding they both know.
                let Native(old) = previous else {
                    return;
                };
                if old.turn_id != turn.turn_id
                    || !merge_observed_model_provider(&mut old.model_provider, &turn.model_provider)
                {
                    *previous = Conflicting;
                    return;
                }
                match (&old.model, &turn.model) {
                    (None, Some(_)) => {
                        old.model.clone_from(&turn.model);
                        old.observed_at_ms = turn.observed_at_ms;
                    }
                    (Some(_), None) => {}
                    (left, right) if left == right => {
                        old.observed_at_ms = old.observed_at_ms.min(turn.observed_at_ms);
                    }
                    _ => *previous = Conflicting,
                }
            })
            .or_insert(Native(turn));
    }
    for thread_id in conflicting_thread_ids {
        // A reported conflict takes precedence over a positive observation
        // from another renderer during the same scan.
        observed.insert(thread_id, Conflicting);
    }
    prune_stale_recovery_states(states, now);
    for confirmation in main_chat_proxy_turns
        .into_iter()
        .filter(ObservedUsageLimitTurn::is_valid_main_chat_proxy_turn)
    {
        let Some(candidate) = states
            .get(&confirmation.thread_id)
            .and_then(|state| state.proxy_candidate_for_native_scan(now))
            .filter(|candidate| {
                candidate.turn.turn_id == confirmation.turn_id
                    && candidate.turn.observed_at_ms == confirmation.observed_at_ms
            })
        else {
            continue;
        };
        // A proxy error identifies the failed request. Only the Desktop
        // read can verify it is a settled turn in a main chat.
        let Some(model) = confirmation.model else {
            continue;
        };
        if candidate
            .turn
            .model
            .as_ref()
            .is_some_and(|expected| expected != &model)
        {
            observed.insert(confirmation.thread_id, Conflicting);
            continue;
        }
        use std::collections::hash_map::Entry;
        match observed.entry(confirmation.thread_id) {
            Entry::Vacant(entry) => {
                entry.insert(ProxyMainChat {
                    model,
                    model_provider: confirmation.model_provider,
                    native: None,
                });
            }
            Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                let (mut model_provider, mut native) =
                    match std::mem::replace(previous, Conflicting) {
                        Native(turn)
                            if turn.turn_id == confirmation.turn_id
                                && turn.model.as_ref().is_none_or(|native| native == &model) =>
                        {
                            (turn.model_provider.clone(), Some(turn))
                        }
                        ProxyMainChat {
                            model: peer,
                            model_provider,
                            native,
                        } if peer == model => (model_provider, native),
                        _ => continue,
                    };
                if !merge_observed_model_provider(&mut model_provider, &confirmation.model_provider)
                {
                    continue;
                }
                if let Some(turn) = native.as_mut() {
                    turn.model_provider.clone_from(&model_provider);
                }
                *previous = ProxyMainChat {
                    model,
                    model_provider,
                    native,
                };
            }
        }
    }
    // A loaded owner and an unloaded peer can read the same head in either
    // order. Keep the owner's own cutoff; a different head remains a conflict.
    for manual in interrupted_turns
        .into_iter()
        .map(|turn| {
            let verified_at_ms = turn.read_at_ms;
            (
                turn,
                verified_at_ms,
                ManualRecoveryKind::Interrupted,
                Detected,
            )
        })
        .chain(ready_interrupted_turns.into_iter().map(|turn| {
            let verified_at_ms = turn.read_at_ms;
            (turn, verified_at_ms, ManualRecoveryKind::Interrupted, Ready)
        }))
        .chain(loadable_interrupted_turns.into_iter().map(|receipt| {
            (
                receipt.turn,
                receipt.verified_at_ms,
                ManualRecoveryKind::Interrupted,
                Loadable,
            )
        }))
        .chain(loadable_usage_limit_turns.into_iter().map(|receipt| {
            (
                receipt.turn,
                receipt.verified_at_ms,
                ManualRecoveryKind::UsageLimit,
                Loadable,
            )
        }))
        .filter_map(|(turn, verified_at_ms, kind, readiness)| {
            ManualRecoveryObservation::from_receipt(
                turn,
                verified_at_ms,
                kind,
                readiness,
                now,
                now_ms,
            )
        })
    {
        let receipt = &manual.turn;
        match observed.entry(receipt.thread_id.clone()) {
            Entry::Vacant(slot) => {
                if manual.kind == ManualRecoveryKind::UsageLimit
                    && !complete
                    && states.get(&receipt.thread_id).is_some_and(|state| {
                        state.usage_limit.as_ref().is_some_and(|candidate| {
                            candidate.turn.turn_id == receipt.turn_id
                                && candidate.has_current_evidence(now)
                        })
                    })
                {
                    continue;
                }
                slot.insert(Manual(manual));
            }
            Entry::Occupied(mut slot) => match slot.get_mut() {
                Manual(other)
                    if other.turn.turn_id == receipt.turn_id
                        && other.kind == manual.kind
                        && (other.turn.model.is_none()
                            || receipt.model.is_none()
                            || other.turn.model == receipt.model) =>
                {
                    if (manual.readiness, manual.verified_at_ms, receipt.read_at_ms)
                        > (other.readiness, other.verified_at_ms, other.turn.read_at_ms)
                    {
                        *other = manual;
                    }
                }
                Native(turn)
                    if turn.turn_id == receipt.turn_id
                        && manual.kind == ManualRecoveryKind::Interrupted
                        && manual.readiness != Loadable
                        && turn.observed_at_ms <= receipt.read_at_ms =>
                {
                    slot.insert(Manual(manual));
                }
                ProxyMainChat { native, .. }
                    if manual.kind == ManualRecoveryKind::Interrupted
                        && manual.readiness != Loadable
                        && native
                            .as_ref()
                            .is_none_or(|turn| turn.turn_id == receipt.turn_id)
                        && states.get(&receipt.thread_id).is_some_and(|state| {
                            state.usage_limit.as_ref().is_some_and(|candidate| {
                                candidate.turn.turn_id == receipt.turn_id
                                    && candidate.turn.observed_at_ms <= receipt.read_at_ms
                            })
                        }) =>
                {
                    slot.insert(Manual(manual));
                }
                observation
                    if manual.kind == ManualRecoveryKind::UsageLimit
                        && observation.runnable_turn(
                            states
                                .get(&receipt.thread_id)
                                .and_then(|state| state.usage_limit.as_ref()),
                        ) == Some(receipt.turn_id.as_str()) => {}
                _ => {
                    slot.insert(Conflicting);
                }
            },
        }
    }
    for unloaded in unloaded_failure_turns.into_iter().filter_map(|turn| {
        let verified_at_ms = turn.read_at_ms;
        ManualRecoveryObservation::from_receipt(
            turn,
            verified_at_ms,
            ManualRecoveryKind::UnloadedFailure,
            Detected,
            now,
            now_ms,
        )
    }) {
        let receipt = &unloaded.turn;
        let state = states.get(&receipt.thread_id);
        let existing = state.and_then(|state| state.usage_limit.as_ref());
        match observed.entry(receipt.thread_id.clone()) {
            Entry::Vacant(slot) => {
                if existing.is_some_and(|candidate| {
                    candidate.turn.turn_id == receipt.turn_id
                        && matches!(
                            candidate.native_evidence,
                            NativeUsageLimitEvidence::Conflicting
                                | NativeUsageLimitEvidence::Displaced
                        )
                }) {
                    slot.insert(Conflicting);
                    continue;
                }
                if existing.is_some_and(|candidate| {
                    candidate.turn.turn_id != receipt.turn_id
                        && candidate.turn.observed_at_ms >= receipt.read_at_ms
                }) {
                    continue;
                }
                if !complete
                    && state
                        .and_then(|state| eligible_usage_limit_candidate_at(state, now))
                        .is_some_and(|candidate| {
                            candidate.turn.turn_id == receipt.turn_id
                                && match &candidate.native_evidence {
                                    NativeUsageLimitEvidence::Confirmed {
                                        confirmed_at, ..
                                    }
                                    | NativeUsageLimitEvidence::ConfirmedProxyMainChat {
                                        confirmed_at,
                                        ..
                                    } => {
                                        unloaded.expires_at
                                            <= *confirmed_at + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL
                                    }
                                    _ => false,
                                }
                        })
                {
                    // An older partial snapshot cannot replace a newer
                    // confirmation from a loaded owner.
                    continue;
                }
                slot.insert(Manual(unloaded));
            }
            Entry::Occupied(mut slot) => {
                let previous = slot.get_mut();
                match previous {
                    Conflicting => {}
                    Manual(manual) if manual.turn.turn_id == receipt.turn_id => {
                        if manual.kind == ManualRecoveryKind::UnloadedFailure
                            && manual.turn.read_at_ms < receipt.read_at_ms
                        {
                            *manual = unloaded;
                        }
                    }
                    observation
                        if observation.runnable_turn(existing)
                            == Some(receipt.turn_id.as_str()) => {}
                    _ => {
                        slot.insert(Conflicting);
                    }
                }
            }
        }
    }
    for blocked in blocked_proxy_turns {
        let Some(candidate) = states
            .get(&blocked.thread_id)
            .and_then(|state| state.proxy_candidate_for_native_scan(now))
            .filter(|candidate| blocked.matches_observation(&candidate.turn))
        else {
            continue;
        };
        if matches!(
            observed.get(&blocked.thread_id),
            Some(Manual(manual)) if manual.kind == ManualRecoveryKind::Interrupted
        ) || observed
            .get(&blocked.thread_id)
            .and_then(UsageLimitScanObservation::native_turn)
            .is_some_and(|turn| {
                turn.turn_id != candidate.turn.turn_id
                    && turn.observed_at_ms > candidate.turn.observed_at_ms
            })
        {
            continue;
        }
        // An exact fresh peer veto withholds the ribbon, but is not enough
        // to retire a ticket permanently. A later agreeing scan can restore it.
        observed.insert(blocked.thread_id, Conflicting);
    }
    for unready in unready_turns
        .into_iter()
        .filter(UnreadyUsageLimitTurn::is_valid)
    {
        let stored = states
            .get(&unready.thread_id)
            .and_then(|state| state.usage_limit.as_ref());
        let observation = observed.get(&unready.thread_id);
        let interrupted = match observation {
            Some(Manual(interrupted)) => Some(interrupted),
            _ => states
                .get(&unready.thread_id)
                .and_then(|state| state.manual_recovery.as_ref()),
        };
        if interrupted.is_some_and(|manual| {
            unready.read_at_ms > manual.verified_at_ms
                || (unready.read_at_ms == manual.verified_at_ms
                    && (unready.turn_id != manual.turn.turn_id
                        || manual.kind != ManualRecoveryKind::Interrupted))
        }) {
            observed.insert(unready.thread_id, Conflicting);
            continue;
        }
        if matches!(observation, Some(Manual(_) | Conflicting)) {
            continue;
        }
        let turn = observation
            .and_then(UsageLimitScanObservation::native_turn)
            .or_else(|| stored.map(|candidate| &candidate.turn));
        let Some(turn) = turn.filter(|turn| turn.turn_id == unready.turn_id) else {
            continue;
        };
        let stored_observed_at_ms = stored
            .filter(|candidate| candidate.turn.turn_id == turn.turn_id)
            .map_or(0, |candidate| {
                candidate.turn.observed_at_ms.max(
                    candidate
                        .native_evidence
                        .confirmed_at_ms(now)
                        .unwrap_or_default(),
                )
            });
        if turn.observed_at_ms.max(stored_observed_at_ms) <= unready.read_at_ms {
            // A fresh same-turn blocker wins over ready evidence from a peer.
            // Unlike displacement, a later ready scan can confirm it again.
            observed.insert(unready.thread_id, Conflicting);
        }
    }
    // A partial scan can report a current head without re-emitting a cached
    // recovery receipt. Only a fresh contradiction can withdraw that receipt.
    for head in current_thread_heads {
        let Entry::Vacant(slot) = observed.entry(head.turn.thread_id.clone()) else {
            continue;
        };
        let Some(state) = states.get(slot.key()) else {
            continue;
        };
        let Ok(age_ms) = u64::try_from(now_ms.saturating_sub(head.turn.read_at_ms)) else {
            continue;
        };
        if !head.turn.is_valid()
            || Duration::from_millis(age_ms) > NATIVE_USAGE_LIMIT_CONFIRMATION_TTL
            || head.turn.read_at_ms <= state.last_action_at_ms
        {
            continue;
        }
        let contradicts_usage_limit = state.usage_limit.as_ref().is_some_and(|candidate| {
            let cutoff = candidate.turn.observed_at_ms.max(
                candidate
                    .native_evidence
                    .confirmed_at_ms(now)
                    .unwrap_or_default(),
            );
            candidate.has_current_evidence(now) && head.contradicts(&candidate.turn.turn_id, cutoff)
        });
        let contradicts_manual = state.manual_recovery.as_ref().is_some_and(|manual| {
            manual.readiness >= Loadable
                && manual.is_current(now)
                && state.manual_head_matches_current_action(&manual.turn)
                && head.contradicts(&manual.turn.turn_id, manual.verified_at_ms)
        });
        if contradicts_usage_limit || contradicts_manual {
            slot.insert(Conflicting);
        }
    }
    for (thread_id, observation) in &mut observed {
        let Some(state) = states.get(thread_id) else {
            continue;
        };
        let Some(previous) = state
            .manual_recovery
            .as_ref()
            .filter(|interrupted| interrupted.is_current(now))
        else {
            continue;
        };
        match observation {
            Manual(interrupted)
                if interrupted.verified_at_ms == previous.verified_at_ms
                    && (interrupted.turn.turn_id != previous.turn.turn_id
                        || interrupted.kind != previous.kind)
                    && previous.kind != ManualRecoveryKind::UnloadedFailure
                    && interrupted.kind != ManualRecoveryKind::UnloadedFailure =>
            {
                *observation = Conflicting;
            }
            Manual(manual)
                if manual.kind == ManualRecoveryKind::UnloadedFailure
                    && previous.kind == ManualRecoveryKind::Interrupted
                    && previous.turn.turn_id == manual.turn.turn_id =>
            {
                *observation = Manual(previous.clone());
            }
            Manual(_) | Conflicting => {}
            _ => {
                // A partial renderer may still report an older ready ticket
                // for the same turn. Keep the latest verified stop in force.
                let ready = observation
                    .native_turn()
                    .or_else(|| state.usage_limit.as_ref().map(|candidate| &candidate.turn));
                if previous.kind == ManualRecoveryKind::Interrupted
                    && previous.readiness != ManualRecoveryReadiness::Conflicting
                    && ready.is_some_and(|turn| {
                        turn.turn_id == previous.turn.turn_id
                            && turn.observed_at_ms <= previous.verified_at_ms
                    })
                {
                    *observation = Manual(previous.clone());
                } else if previous.kind == ManualRecoveryKind::UnloadedFailure
                    && ready.is_some_and(|turn| {
                        turn.turn_id != previous.turn.turn_id
                            && turn.observed_at_ms <= previous.verified_at_ms
                    })
                {
                    *observation = Conflicting;
                }
            }
        }
    }
    let mut durable_change = false;
    for stale in stale_proxy_turns {
        let Some(state) = states.get_mut(&stale.thread_id) else {
            continue;
        };
        let displaced = state
            .proxy_candidate_for_native_scan(now)
            .is_some_and(|candidate| {
                candidate.native_evidence != NativeUsageLimitEvidence::Displaced
                    && stale.matches_observation(&candidate.turn)
            });
        if displaced {
            if let Some(candidate) = state.usage_limit.as_mut() {
                candidate.native_evidence = NativeUsageLimitEvidence::Displaced;
                durable_change = true;
            }
            let manual = match observed.get(&stale.thread_id) {
                Some(Manual(manual)) => Some(manual),
                None => state.manual_recovery.as_ref(),
                _ => None,
            };
            if manual.is_some_and(|manual| {
                manual.kind == ManualRecoveryKind::UnloadedFailure
                    && manual.turn.turn_id == stale.turn_id
            }) {
                observed.insert(stale.thread_id, Conflicting);
            }
        }
    }
    // A renderer snapshot observes native state, not the proxy retry loop.
    // A live request keeps ownership. A settled tool leg can only be retired
    // by fresh native failure evidence for that exact action below.
    let mut tool_exclusions = ToolStepExclusions::default();
    let mut reconcile_candidate =
        |state: &mut RecoveryState, observation: Option<&UsageLimitScanObservation>| {
            if let (RecoveryPhase::ToolStepComplete, Some(Manual(manual))) =
                (state.phase, observation)
            {
                let head = &manual.turn;
                if manual.readiness < Loadable || manual.kind == ManualRecoveryKind::UnloadedFailure
                {
                    tool_exclusions.passive += 1;
                } else if tool_exclusions.allows_terminal(
                    state,
                    &head.thread_id,
                    &head.turn_id,
                    head.model.as_deref(),
                    head.read_at_ms,
                ) {
                    mark_terminal_failure(state, now);
                    durable_change = true;
                }
            }
            let had_interruption = state.manual_recovery.is_some();
            let interrupted = match observation {
                Some(Manual(interrupted))
                    if state.manual_head_matches_current_action(&interrupted.turn) =>
                {
                    match state.manual_recovery.take() {
                        Some(previous)
                            if !complete
                                && previous.kind == interrupted.kind
                                && previous.readiness > interrupted.readiness
                                && previous.turn.turn_id == interrupted.turn.turn_id
                                && previous.is_current(now) =>
                        {
                            // A partial or cold renderer can report the same
                            // exact stopped turn without being able to prove
                            // readiness. Keep the stronger live receipt until
                            // a newer turn, action, conflict, or expiry fences
                            // it; otherwise a polling race turns Play into a
                            // false "skipped" result.
                            Some(previous)
                        }
                        Some(previous)
                            if previous.is_current(now)
                                && previous.verified_at_ms > interrupted.verified_at_ms
                                && previous.readiness != ManualRecoveryReadiness::Conflicting =>
                        {
                            Some(previous)
                        }
                        _ => Some(interrupted.clone()),
                    }
                }
                Some(Conflicting) => state.manual_recovery.take().and_then(|mut previous| {
                    (previous.readiness != Detected && previous.is_current(now)).then(|| {
                        previous.readiness = ManualRecoveryReadiness::Conflicting;
                        previous
                    })
                }),
                _ => None,
            };
            state.manual_recovery = interrupted;
            let has_proxy_evidence = state.proxy_candidate_for_native_scan(now).is_some();
            let Some(candidate) = state.usage_limit.as_mut() else {
                return !had_interruption
                    || state.manual_recovery.is_some()
                    || state.has_other_recovery_evidence();
            };
            let observed_turn = observation.and_then(UsageLimitScanObservation::native_turn);
            if candidate.native_evidence == NativeUsageLimitEvidence::Displaced
                && !observed_turn.is_some_and(|turn| {
                    turn.turn_id != candidate.turn.turn_id
                        && turn.observed_at_ms > candidate.turn.observed_at_ms
                })
                && (observed_turn.is_some() || has_proxy_evidence)
            {
                // A renderer still reporting the displaced turn cannot make it
                // eligible again. A proven newer failed turn can replace it.
                return true;
            }
            let needs_main_chat_model =
                candidate.proxy_observed_at.is_some() && candidate.turn.model.is_none();
            candidate.native_evidence = match (observation, observed_turn) {
                (_, Some(turn))
                    if !needs_main_chat_model
                        && turn.turn_id == candidate.turn.turn_id
                        && (turn.model == candidate.turn.model
                            || (turn.model.is_none() && candidate.proxy_observed_at.is_some())) =>
                {
                    NativeUsageLimitEvidence::Confirmed {
                        observed_at_ms: turn.observed_at_ms,
                        confirmed_at: now,
                    }
                }
                (Some(ProxyMainChat { model, .. }), _) => {
                    NativeUsageLimitEvidence::ConfirmedProxyMainChat {
                        confirmed_at: now,
                        model: model.clone(),
                    }
                }
                (Some(Manual(manual)), _) if manual.kind != ManualRecoveryKind::Interrupted => {
                    NativeUsageLimitEvidence::Absent
                }
                (Some(_), _)
                    if candidate.proxy_observed_at.is_some()
                        && observed_turn
                            .is_none_or(|turn| turn.turn_id == candidate.turn.turn_id) =>
                {
                    // Keep the proxy's binding while the renderer disagrees, so a
                    // later poll cannot reinsert the conflicting turn as native only.
                    NativeUsageLimitEvidence::Conflicting
                }
                _ if candidate.native_evidence == NativeUsageLimitEvidence::Conflicting
                    && !observed_turn.is_some_and(|turn| {
                        turn.observed_at_ms > candidate.turn.observed_at_ms
                    }) =>
                {
                    // Missing evidence cannot restore a vetoed proxy failure.
                    // Keep the veto until a positive binding or proxy expiry.
                    NativeUsageLimitEvidence::Conflicting
                }
                _ => NativeUsageLimitEvidence::Absent,
            };
            if has_proxy_evidence || candidate.native_evidence.confirmed_at_ms(now).is_some() {
                return true;
            }
            state.usage_limit = None;
            state.manual_recovery.is_some()
                || state.phase != RecoveryPhase::Idle
                || state.tracked.is_some()
                || !state.continuations.is_empty()
        };
    if complete {
        states.retain(|thread_id, state| reconcile_candidate(state, observed.get(thread_id)));
    } else {
        // Only an observed thread has enough evidence to change its binding
        // when the renderer could not enumerate every thread.
        for (thread_id, observation) in &observed {
            if states
                .get_mut(thread_id)
                .is_some_and(|state| !reconcile_candidate(state, Some(observation)))
            {
                states.remove(thread_id);
            }
        }
    }
    for (thread_id, observation) in observed {
        let turn = match observation {
            Native(turn)
            | ProxyMainChat {
                native: Some(turn), ..
            } => turn,
            Manual(interrupted) => {
                if let Entry::Vacant(slot) = states.entry(thread_id) {
                    slot.insert(RecoveryState {
                        manual_recovery: Some(interrupted),
                        ..Default::default()
                    });
                }
                continue;
            }
            _ => continue,
        };
        let state = states.entry(thread_id).or_default();
        if state.usage_limit.as_ref().is_some_and(|candidate| {
            candidate.native_evidence != NativeUsageLimitEvidence::Absent
                || candidate.turn.observed_at_ms >= turn.observed_at_ms
        }) || state.phase == RecoveryPhase::ActiveRequest
            || state.tracked.as_ref().is_some_and(|tracked| {
                tracked.observed_at_ms > turn.observed_at_ms
                    || (matches!(state.phase, RecoveryPhase::AwaitingContinuation)
                        && tracked.desktop_turn_id.as_deref() == Some(turn.turn_id.as_str()))
            })
        {
            continue;
        }
        if state.phase == RecoveryPhase::ToolStepComplete {
            if !tool_exclusions.allows_terminal(
                state,
                &turn.thread_id,
                &turn.turn_id,
                turn.model.as_deref(),
                turn.observed_at_ms,
            ) {
                continue;
            }
            mark_terminal_failure(state, now);
            durable_change = true;
        }
        state.usage_limit = Some(UsageLimitCandidate {
            native_evidence: NativeUsageLimitEvidence::Confirmed {
                observed_at_ms: turn.observed_at_ms,
                confirmed_at: now,
            },
            turn,
            proxy_observed_at: None,
        });
    }
    (durable_change, tool_exclusions)
}

fn ribbon_continuation_is_blocked(phase: RecoveryPhase) -> bool {
    matches!(
        phase,
        RecoveryPhase::ActiveRequest
            | RecoveryPhase::ToolStepComplete
            | RecoveryPhase::ReservedRecovery
            | RecoveryPhase::CommittingRecovery
    )
}

#[cfg(test)]
fn eligible_usage_limit_candidate(state: &RecoveryState) -> Option<&UsageLimitCandidate> {
    eligible_usage_limit_candidate_at(state, Instant::now())
}

fn eligible_usage_limit_candidate_at(
    state: &RecoveryState,
    now: Instant,
) -> Option<&UsageLimitCandidate> {
    let source = RibbonRecoverySource::current(state, now)?;
    if let RibbonRecoverySource::UsageLimit(candidate) = source {
        source.dispatch_readiness(state, now).ok()?;
        return Some(candidate);
    }
    None
}

#[cfg(test)]
pub(super) fn ribbon_candidate_for_test(thread_id: &str) -> Option<ProxyUsageLimitTurn> {
    let states = recovery_states().lock().ok()?;
    let candidate = eligible_usage_limit_candidate(states.get(thread_id)?)?;
    Some(ProxyUsageLimitTurn {
        thread_id: candidate.turn.thread_id.clone(),
        turn_id: candidate.turn.turn_id.clone(),
        observed_at_ms: candidate.turn.observed_at_ms,
    })
}

fn usage_limit_resume_states() -> Result<MutexGuard<'static, RecoveryStates>, String> {
    ensure_owner_ledger_loaded();
    if !RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
        return Err("Codex continuation evidence storage is unavailable".into());
    }
    let mut states = recovery_states()
        .lock()
        .map_err(|_| String::from("Codex continuation evidence storage is unavailable"))?;
    prune_stale_recovery_states(&mut states, Instant::now());
    Ok(states)
}

#[cfg(test)]
fn usage_limit_resume_snapshot(
) -> Result<Vec<(OwnerContinuationEpoch, UsageLimitCandidate)>, String> {
    Ok(usage_limit_resume_states()?
        .iter()
        .filter_map(|(thread_id, state)| {
            let candidate = eligible_usage_limit_candidate(state)?;
            Some((
                OwnerContinuationEpoch {
                    thread_id: thread_id.clone(),
                    process_epoch: native_continuation_process_epoch().to_owned(),
                    action_epoch: state.action_epoch.clone(),
                },
                candidate.clone(),
            ))
        })
        .collect())
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct UsageLimitResumeCount {
    count: usize,
    #[serde(rename = "bulkRecovery")]
    bulk_recovery: BulkRecoveryCount,
    #[serde(skip)]
    detected_thread_ids: HashSet<String>,
    #[serde(skip)]
    displaced_saved_interruptions: HashSet<SavedThreadHead>,
    #[serde(rename = "interruptedCount")]
    interrupted_count: usize,
    #[serde(rename = "unloadedFailureCount")]
    unloaded_failure_count: usize,
    #[serde(rename = "proxyFailureCount")]
    proxy_failure_count: usize,
    #[serde(rename = "interruptedHeads", skip_serializing_if = "Vec::is_empty")]
    interrupted_heads: Vec<UnreadyUsageLimitTurn>,
    #[serde(rename = "openInterruptedHeads", skip_serializing_if = "Vec::is_empty")]
    open_interrupted_heads: Vec<InterruptedChatReference>,
    #[serde(
        rename = "savedInterruptedHeads",
        skip_serializing_if = "Vec::is_empty"
    )]
    saved_interrupted_heads: Vec<InterruptedChatReference>,
    #[serde(
        rename = "savedInterruptedUnconfirmedCount",
        skip_serializing_if = "is_zero"
    )]
    saved_interrupted_unconfirmed_count: usize,
    #[serde(
        rename = "savedInterruptedUnavailable",
        skip_serializing_if = "is_false"
    )]
    saved_interrupted_unavailable: bool,
    #[serde(
        rename = "savedInterruptedScanInProgress",
        skip_serializing_if = "is_false"
    )]
    saved_interrupted_scan_in_progress: bool,
    complete: bool,
    /// `"complete"`, `"partial"` (enumeration is in progress),
    /// `"incomplete"` (the scan ended with gaps), or `"unverified"`
    /// (no verified snapshot within the confirmation window).
    #[serde(rename = "scanState")]
    scan_state: &'static str,
    #[serde(rename = "scanVerifiedAtMs", skip_serializing_if = "Option::is_none")]
    scan_verified_at_ms: Option<i64>,
    #[serde(rename = "scanError", skip_serializing_if = "Option::is_none")]
    scan_error: Option<NativeUsageRefreshError>,
    #[serde(skip)]
    tool_exclusions: ToolStepExclusions,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct BulkRecoveryCount {
    detected_count: usize,
    loadable_count: usize,
    ready_count: usize,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InterruptedChatReference {
    thread_id: String,
    turn_id: String,
}

impl Default for UsageLimitResumeCount {
    fn default() -> Self {
        Self {
            count: 0,
            bulk_recovery: BulkRecoveryCount::default(),
            detected_thread_ids: HashSet::new(),
            displaced_saved_interruptions: HashSet::new(),
            interrupted_count: 0,
            unloaded_failure_count: 0,
            proxy_failure_count: 0,
            interrupted_heads: Vec::new(),
            open_interrupted_heads: Vec::new(),
            saved_interrupted_heads: Vec::new(),
            saved_interrupted_unconfirmed_count: 0,
            saved_interrupted_unavailable: false,
            saved_interrupted_scan_in_progress: false,
            complete: false,
            scan_state: "unverified",
            scan_verified_at_ms: None,
            scan_error: None,
            tool_exclusions: ToolStepExclusions::default(),
        }
    }
}

impl UsageLimitResumeCount {
    pub(crate) fn with_saved_interrupted_heads(
        mut self,
        saved: impl IntoIterator<Item = SavedThreadHead>,
        in_progress: bool,
        unconfirmed: impl IntoIterator<Item = SavedThreadHead>,
    ) -> Self {
        // A verified live thread owns its head, even if the saved projection
        // still references an older turn of that same chat.
        let mut seen: std::collections::HashSet<_> = self
            .interrupted_heads
            .iter()
            .map(|head| head.thread_id.clone())
            .chain(
                self.open_interrupted_heads
                    .iter()
                    .map(|head| head.thread_id.clone()),
            )
            .collect();
        self.detected_thread_ids.extend(seen.iter().cloned());
        self.saved_interrupted_heads = saved
            .into_iter()
            .filter(|head| !self.displaced_saved_interruptions.contains(head))
            .filter_map(|head| {
                let thread_id = head.thread_id.to_string();
                self.detected_thread_ids.insert(thread_id.clone()).then(|| {
                    seen.insert(thread_id.clone());
                    InterruptedChatReference {
                        thread_id,
                        turn_id: head.turn_id.to_string(),
                    }
                })
            })
            .collect();
        self.bulk_recovery.detected_count = self.detected_thread_ids.len();
        let unconfirmed_count = unconfirmed
            .into_iter()
            .filter(|head| !self.displaced_saved_interruptions.contains(head))
            .map(|head| head.thread_id)
            .filter(|thread_id| {
                let mut buffer = uuid::Uuid::encode_buffer();
                let thread: &str = thread_id.hyphenated().encode_lower(&mut buffer);
                !self.detected_thread_ids.contains(thread)
            })
            .collect::<HashSet<_>>()
            .len();
        self.interrupted_count = seen.len().saturating_add(unconfirmed_count);
        self.saved_interrupted_scan_in_progress = in_progress;
        self.saved_interrupted_unconfirmed_count = unconfirmed_count;
        self
    }

    pub(crate) fn with_saved_interrupted_unavailable(mut self) -> Self {
        self.saved_interrupted_unavailable = true;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RibbonInventorySummary {
    detected: usize,
    ready: usize,
    loadable: usize,
    interrupted: usize,
    interrupted_live: usize,
    interrupted_ready: usize,
    saved: usize,
    saved_unconfirmed: usize,
    scan_error: Option<NativeUsageRefreshError>,
    tool_exclusions: ToolStepExclusions,
    proxy_failures: usize,
    unloaded_failures: usize,
    native_scan: &'static str,
    saved_scan: &'static str,
}

impl UsageLimitResumeCount {
    fn inventory_summary(&self) -> RibbonInventorySummary {
        RibbonInventorySummary {
            detected: self.bulk_recovery.detected_count,
            ready: self.bulk_recovery.ready_count,
            loadable: self.bulk_recovery.loadable_count,
            interrupted: self.interrupted_count,
            interrupted_live: self
                .interrupted_count
                .saturating_sub(self.saved_interrupted_heads.len())
                .saturating_sub(self.saved_interrupted_unconfirmed_count),
            interrupted_ready: self.interrupted_heads.len(),
            saved: self.saved_interrupted_heads.len(),
            saved_unconfirmed: self.saved_interrupted_unconfirmed_count,
            scan_error: self.scan_error,
            tool_exclusions: self.tool_exclusions,
            proxy_failures: self.proxy_failure_count,
            unloaded_failures: self.unloaded_failure_count,
            native_scan: self.scan_state,
            saved_scan: if self.saved_interrupted_unavailable {
                "unavailable"
            } else if self.saved_interrupted_scan_in_progress {
                "partial"
            } else {
                "complete"
            },
        }
    }

    pub(crate) fn log_inventory_changes(&self) {
        let current = self.inventory_summary();
        let changed = recovery_states().lock().is_ok_and(|mut states| {
            states.last_logged_usage_limit_count.replace(current) != Some(current)
        });
        if !changed {
            return;
        }
        log::info!(
            "[Codex/Recovery] session count detected={} eligible={} ready={} loadable={} interrupted={} scan={} proxy_failures={} interrupted_ready={} unloaded_failures={} interrupted_live={} saved_only={} saved_scan={} saved_unconfirmed={} scan_error={:?} tool_passive={} tool_stale={} tool_binding_mismatch={} tool_owner_busy={}",
            current.detected,
            current.ready + current.loadable,
            current.ready,
            current.loadable,
            current.interrupted,
            current.native_scan,
            current.proxy_failures,
            current.interrupted_ready,
            current.unloaded_failures,
            current.interrupted_live,
            current.saved,
            current.saved_scan,
            current.saved_unconfirmed,
            current.scan_error,
            current.tool_exclusions.passive,
            current.tool_exclusions.stale,
            current.tool_exclusions.binding,
            current.tool_exclusions.owner_busy,
        );
    }
}

pub(crate) fn codex_usage_limit_resume_count() -> Result<UsageLimitResumeCount, String> {
    Ok(usage_limit_resume_states()?.usage_limit_resume_count())
}

pub(crate) fn canonical_local_uuid(value: &str) -> Option<uuid::Uuid> {
    let id = uuid::Uuid::try_parse(value).ok()?;
    let mut buffer = uuid::Uuid::encode_buffer();
    let canonical: &str = id.hyphenated().encode_lower(&mut buffer);
    (!id.is_nil() && canonical == value).then_some(id)
}

pub(crate) fn latest_codex_proxy_failure_url() -> Result<Option<String>, String> {
    let states = usage_limit_resume_states()?;
    Ok(states.latest_manual_proxy_failure_url_at(Instant::now()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsageLimitResumeOutcome {
    Submitted,
    Deferred,
    DesktopUnavailable(&'static str),
    Skipped,
    Uncertain,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimitResumeReport {
    candidate_count: usize,
    submitted: usize,
    deferred: usize,
    desktop_unavailable: usize,
    skipped: usize,
    uncertain: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    blockers: BTreeMap<&'static str, usize>,
    #[serde(skip)]
    blockers_by_stage: BTreeMap<&'static str, BTreeMap<&'static str, usize>>,
}

impl UsageLimitResumeReport {
    fn record_attempt(
        &mut self,
        position: usize,
        outcome: UsageLimitResumeOutcome,
        blocker: &'static str,
        stage: CodexContinuationStage,
    ) {
        self.record(outcome);
        let reason = match outcome {
            UsageLimitResumeOutcome::Submitted => return,
            UsageLimitResumeOutcome::DesktopUnavailable(reason) => reason,
            UsageLimitResumeOutcome::Uncertain => "submission_uncertain",
            _ => blocker,
        };
        // The batch position identifies this attempt without logging chat IDs.
        log::info!(
            "[Codex/Recovery] bulk attempt={position}/{} stage={} outcome={outcome:?} blocker={reason}",
            self.candidate_count,
            stage.log_label()
        );
        if !matches!(outcome, UsageLimitResumeOutcome::DesktopUnavailable(_)) {
            *self.blockers.entry(reason).or_default() += 1;
        }
        *self
            .blockers_by_stage
            .entry(stage.log_label())
            .or_default()
            .entry(reason)
            .or_default() += 1;
    }

    fn log_batch(&self, batch: &str) {
        log::info!(
            "[Codex/Recovery] {batch} batch candidates={} submitted={} skipped={} deferred={} uncertain={} desktop_unavailable={} blockers={:?} blockers_by_stage={:?}",
            self.candidate_count, self.submitted, self.skipped, self.deferred, self.uncertain,
            self.desktop_unavailable, self.blockers, self.blockers_by_stage,
        );
    }

    fn record(&mut self, outcome: UsageLimitResumeOutcome) {
        match outcome {
            UsageLimitResumeOutcome::Submitted => self.submitted += 1,
            UsageLimitResumeOutcome::Deferred => self.deferred += 1,
            UsageLimitResumeOutcome::DesktopUnavailable(blocker) => {
                self.deferred += 1;
                self.desktop_unavailable += 1;
                log::warn!("[Codex/Recovery] ribbon submission deferred: {blocker}");
            }
            UsageLimitResumeOutcome::Skipped => self.skipped += 1,
            UsageLimitResumeOutcome::Uncertain => self.uncertain += 1,
        }
    }
}

type RibbonRefresh = Result<(), crate::codex_guardian::NativeUsageRefreshError>;

// One successful guardian refresh can publish only a page. Ask the existing
// observer to advance that same inventory within one deadline for the click.
async fn refresh_ribbon_inventory<F: std::future::Future<Output = RibbonRefresh>>(
    mut refresh: impl FnMut() -> F,
    in_progress: impl Fn() -> Option<bool>,
) -> RibbonRefresh {
    use crate::codex_guardian::NativeUsageRefreshError::{ObserverUnavailable, ScanTimedOut};
    tokio::time::timeout(NATIVE_USAGE_LIMIT_CONFIRMATION_TTL, async {
        loop {
            refresh().await?;
            if !in_progress().ok_or(ObserverUnavailable)? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or(Err(ScanTimedOut))
}

fn ribbon_inventory_in_progress() -> Option<bool> {
    let states = recovery_states().lock().ok()?;
    let scan = states.current_native_usage_limit_scan(Instant::now())?;
    Some(scan.scan_in_progress)
}

pub(crate) async fn resume_codex_recoverable_turns<
    F: std::future::Future<Output = RibbonRefresh>,
>(
    refresh: impl FnMut() -> F,
) -> Result<UsageLimitResumeReport, String> {
    static BATCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _batch = BATCH
        .try_lock()
        .map_err(|_| "CC Switch is already sending continue to recoverable Codex sessions")?;
    let mut candidates = ribbon_recovery_snapshot()?;
    if let Err(error) = refresh_ribbon_inventory(refresh, ribbon_inventory_in_progress).await {
        let eligible = candidates.values().filter(|ticket| ticket.eligible).count();
        return Ok(deferred_refresh("bulk recovery", eligible, error));
    }
    {
        let states = usage_limit_resume_states()?;
        refresh_ribbon_tickets(&mut candidates, &states, Instant::now());
    }
    let mut report = UsageLimitResumeReport {
        candidate_count: candidates.len(),
        ..Default::default()
    };
    let mut outcomes = futures::stream::iter(candidates.into_values())
        .enumerate()
        .map(|(index, ticket)| async move {
            let mut stage = CodexContinuationStage::Ticket;
            let (outcome, blocker) = resume_ribbon_ticket(ticket, &mut stage).await;
            (index + 1, outcome, blocker, stage)
        })
        .buffer_unordered(4);
    while let Some((position, outcome, blocker, stage)) = outcomes.next().await {
        report.record_attempt(position, outcome, blocker, stage);
    }
    report.log_batch("bulk recovery");
    Ok(report)
}

type RibbonAttempt = (UsageLimitResumeOutcome, &'static str);

fn reservation_failure(error: OwnerContinuationError) -> RibbonAttempt {
    use UsageLimitResumeOutcome::{Deferred, Skipped};
    match error {
        OwnerContinuationError::Busy => (Deferred, "owner_busy"),
        OwnerContinuationError::JournalFull | OwnerContinuationError::StorageUnavailable => {
            (Deferred, "storage_unavailable")
        }
        OwnerContinuationError::StaleEpoch => (Skipped, "turn_changed"),
        _ => (Skipped, "binding_changed"),
    }
}

#[derive(Clone, Copy)]
enum RibbonRecoverySource<'a> {
    UsageLimit(&'a UsageLimitCandidate),
    Manual(&'a ManualRecoveryObservation),
}

impl<'a> RibbonRecoverySource<'a> {
    fn current(state: &'a RecoveryState, now: Instant) -> Option<Self> {
        let manual = state.manual_recovery.as_ref().filter(|manual| {
            manual.kind != ManualRecoveryKind::UnloadedFailure
                && manual.is_current(now)
                && state.manual_head_matches_current_action(&manual.turn)
        });
        if let Some(interrupted) = manual.filter(|manual| {
            manual.kind == ManualRecoveryKind::Interrupted
                && manual.readiness == ManualRecoveryReadiness::Ready
        }) {
            return Some(Self::Manual(interrupted));
        }
        if let Some(candidate) = state
            .usage_limit
            .as_ref()
            .filter(|candidate| candidate.has_current_evidence(now))
        {
            return Some(Self::UsageLimit(candidate));
        }
        manual.map(Self::Manual)
    }

    fn dispatch_readiness(
        self,
        state: &RecoveryState,
        now: Instant,
    ) -> Result<ManualRecoveryReadiness, RibbonAttempt> {
        use ManualRecoveryReadiness::{Conflicting, Detected, Ready};
        use UsageLimitResumeOutcome::{Deferred, Skipped};
        if state.phase == RecoveryPhase::ActiveRequest {
            return Err((Deferred, "thread_active"));
        }
        if ribbon_continuation_is_blocked(state.phase)
            || (matches!(self, Self::Manual(_)) && has_owner_transaction_for_current_epoch(state))
        {
            return Err((Deferred, "owner_busy"));
        }
        let (turn_id, readiness, usage_limit) = match self {
            Self::UsageLimit(candidate) => {
                (candidate.turn.turn_id.as_str(), Ready, Some(candidate))
            }
            Self::Manual(manual) => (manual.turn.turn_id.as_str(), manual.readiness, None),
        };
        match readiness {
            Conflicting => return Err((Skipped, "binding_changed")),
            Detected => return Err((Deferred, "thread_not_loaded")),
            _ => {}
        }
        if let Some(existing) = continuation_availability(state, turn_id, usage_limit, now)
            .map_err(reservation_failure)?
        {
            return Err(attached_attempt(existing.status));
        }
        if usage_limit
            .is_some_and(|candidate| state.continuations.contains_key(&candidate.operation_id()))
        {
            return Err((Skipped, "turn_changed"));
        }
        Ok(readiness)
    }
}

#[derive(Clone, Debug)]
enum RibbonRecoveryBinding {
    UsageLimit(UsageLimitCandidate),
    Manual {
        kind: ManualRecoveryKind,
        head: UnreadyUsageLimitTurn,
        readiness: ManualRecoveryReadiness,
    },
}

struct RibbonRecoveryTicket {
    epoch: OwnerContinuationEpoch,
    binding: RibbonRecoveryBinding,
    eligible: bool,
}

impl RibbonRecoveryTicket {
    fn dispatch_binding(
        &self,
        states: &RecoveryStates,
        now: Instant,
    ) -> Result<RibbonRecoveryBinding, RibbonAttempt> {
        let source = self.resolve(states, now)?;
        if let (
            RibbonRecoveryBinding::Manual {
                readiness: ManualRecoveryReadiness::Detected,
                ..
            },
            RibbonRecoverySource::Manual(manual),
        ) = (&self.binding, source)
        {
            // A passive receipt does not grant loading. Use the verified
            // receipt and retain the earlier click's action cutoff.
            return Ok(RibbonRecoveryBinding::Manual {
                kind: manual.kind,
                head: manual.turn.clone(),
                readiness: manual.readiness,
            });
        }
        // A cold ticket stays bound to its original renderer receipt even
        // when another scan reports that the chat has already loaded.
        Ok(self.binding.clone())
    }

    fn resolve<'a>(
        &'a self,
        states: &'a RecoveryStates,
        now: Instant,
    ) -> Result<RibbonRecoverySource<'a>, RibbonAttempt> {
        use UsageLimitResumeOutcome::{Deferred, Skipped};
        let state = states
            .get(&self.epoch.thread_id)
            .ok_or((Deferred, "observation_unavailable"))?;
        if state.action_epoch != self.epoch.action_epoch {
            return Err((Skipped, "turn_changed"));
        }
        if state.phase == RecoveryPhase::ActiveRequest {
            return Err((Deferred, "thread_active"));
        }
        if ribbon_continuation_is_blocked(state.phase)
            || (matches!(&self.binding, RibbonRecoveryBinding::Manual { .. })
                && has_owner_transaction_for_current_epoch(state))
        {
            return Err((Deferred, "owner_busy"));
        }
        match &self.binding {
            RibbonRecoveryBinding::UsageLimit(candidate) => {
                if !usage_limit_candidate_is_current_at(state, candidate, now) {
                    return Err((Skipped, "binding_changed"));
                }
                let source = RibbonRecoverySource::UsageLimit(candidate);
                source.dispatch_readiness(state, now)?;
                Ok(source)
            }
            RibbonRecoveryBinding::Manual {
                kind,
                head,
                readiness,
            } => {
                let source = manual_ribbon_source_at(state, *kind, head, now)?;
                source.dispatch_readiness(state, now)?;
                if *readiness == ManualRecoveryReadiness::Ready
                    && matches!(source, RibbonRecoverySource::Manual(manual)
                        if manual.readiness == ManualRecoveryReadiness::Loadable)
                {
                    return Err((Deferred, "thread_not_loaded"));
                }
                if *readiness == ManualRecoveryReadiness::Loadable
                    && matches!(source, RibbonRecoverySource::Manual(manual)
                        if manual.readiness == ManualRecoveryReadiness::Loadable
                            && manual.turn.read_at_ms != head.read_at_ms)
                {
                    return Err((Deferred, "binding_changed"));
                }
                Ok(source)
            }
        }
    }
}

fn manual_ribbon_source_at<'a>(
    state: &'a RecoveryState,
    kind: ManualRecoveryKind,
    head: &UnreadyUsageLimitTurn,
    now: Instant,
) -> Result<RibbonRecoverySource<'a>, RibbonAttempt> {
    use UsageLimitResumeOutcome::{Deferred, Skipped};
    if !state.manual_head_matches_current_action(head) {
        return Err((Skipped, "turn_changed"));
    }
    match RibbonRecoverySource::current(state, now) {
        Some(source @ RibbonRecoverySource::UsageLimit(candidate))
            if candidate.turn.thread_id == head.thread_id
                && candidate.turn.turn_id == head.turn_id =>
        {
            (kind == ManualRecoveryKind::UsageLimit)
                .then_some(source)
                .ok_or((Skipped, "binding_changed"))
        }
        Some(source @ RibbonRecoverySource::Manual(manual))
            if manual.kind == kind
                && manual.turn.thread_id == head.thread_id
                && manual.turn.turn_id == head.turn_id =>
        {
            (manual.turn.read_at_ms >= head.read_at_ms)
                .then_some(source)
                .ok_or((Deferred, "observation_unavailable"))
        }
        Some(_) => Err((Skipped, "turn_changed")),
        None if state.manual_recovery.as_ref().is_some_and(|manual| {
            manual.kind == kind && manual.turn.turn_id == head.turn_id && !manual.is_current(now)
        }) =>
        {
            Err((Deferred, "observation_expired"))
        }
        None => Err((Deferred, "observation_unavailable")),
    }
}

type RibbonRecoveryBatch = HashMap<String, RibbonRecoveryTicket>;

fn ribbon_recovery_tickets(states: &RecoveryStates, now: Instant) -> RibbonRecoveryBatch {
    states
        .iter()
        .filter_map(|(thread_id, state)| {
            let source = RibbonRecoverySource::current(state, now)?;
            let eligible = source.dispatch_readiness(state, now).is_ok();
            let binding = match source {
                RibbonRecoverySource::UsageLimit(candidate) => {
                    RibbonRecoveryBinding::UsageLimit(candidate.clone())
                }
                RibbonRecoverySource::Manual(manual) => RibbonRecoveryBinding::Manual {
                    kind: manual.kind,
                    head: manual.turn.clone(),
                    readiness: manual.readiness,
                },
            };
            Some((
                thread_id.clone(),
                RibbonRecoveryTicket {
                    epoch: OwnerContinuationEpoch {
                        thread_id: thread_id.clone(),
                        process_epoch: native_continuation_process_epoch().to_owned(),
                        action_epoch: state.action_epoch.clone(),
                    },
                    binding,
                    eligible,
                },
            ))
        })
        .collect()
}

fn ribbon_recovery_snapshot() -> Result<RibbonRecoveryBatch, String> {
    let states = usage_limit_resume_states()?;
    Ok(ribbon_recovery_tickets(&states, Instant::now()))
}

fn refresh_ribbon_tickets(click: &mut RibbonRecoveryBatch, states: &RecoveryStates, now: Instant) {
    // Discovery can add threads to this click. A thread already known to the
    // click keeps its original turn, action epoch and observation cutoff.
    for (thread_id, ticket) in ribbon_recovery_tickets(states, now) {
        click.entry(thread_id).or_insert(ticket);
    }
    click.retain(|_, ticket| ticket.eligible || ticket.resolve(states, now).is_ok());
}

#[cfg(test)]
fn interrupted_epoch(
    states: &RecoveryStates,
    head: &UnreadyUsageLimitTurn,
    now: Instant,
) -> Result<OwnerContinuationEpoch, RibbonAttempt> {
    use UsageLimitResumeOutcome::Deferred;
    let missing = (Deferred, "observation_unavailable");
    let state = states.get(&head.thread_id).ok_or(missing)?;
    if state.phase == RecoveryPhase::ActiveRequest {
        return Err((Deferred, "thread_active"));
    }
    if ribbon_continuation_is_blocked(state.phase) || has_owner_transaction_for_current_epoch(state)
    {
        return Err((Deferred, "owner_busy"));
    }
    manual_ribbon_source_at(state, ManualRecoveryKind::Interrupted, head, now)?
        .dispatch_readiness(state, now)?;
    Ok(OwnerContinuationEpoch {
        thread_id: head.thread_id.clone(),
        process_epoch: native_continuation_process_epoch().to_owned(),
        action_epoch: state.action_epoch.clone(),
    })
}

pub(crate) fn interrupted_chat_can_open(head: SavedThreadHead, saved: bool) -> bool {
    let Ok(states) = usage_limit_resume_states() else {
        // The saved projection may still support opening when the native
        // continuation ledger is unavailable.
        return saved;
    };
    let now = Instant::now();
    let mut thread_buffer = uuid::Uuid::encode_buffer();
    let mut turn_buffer = uuid::Uuid::encode_buffer();
    let thread_id = head.thread_id.hyphenated().encode_lower(&mut thread_buffer);
    let turn_id = head.turn_id.hyphenated().encode_lower(&mut turn_buffer);
    states.interrupted_head_is_current(thread_id, turn_id, now)
        || (saved
            && states
                .displaced_saved_interruptions
                .get(&head)
                .is_none_or(|receipt| {
                    !states.saved_interruption_displacement_is_current(thread_id, receipt, now)
                }))
}

/// Return the currently verified interrupted heads from the backend ledger.
///
/// The ribbon supplies a read-time projection as a convenience, but it is not
/// the authority for a bulk dispatch. Re-read the ledger at the command
/// boundary so a stale or partially populated frontend projection cannot omit
/// another eligible interrupted session.
#[cfg(test)]
fn ready_interrupted_resume_heads(
    states: &RecoveryStates,
    now: Instant,
) -> Vec<UnreadyUsageLimitTurn> {
    states
        .values()
        .filter_map(|state| {
            let manual = state.manual_recovery.as_ref().filter(|manual| {
                manual.kind == ManualRecoveryKind::Interrupted
                    && manual.is_current(now)
                    && state.can_observe_manual_recovery(&manual.turn)
                    && matches!(
                        RibbonRecoverySource::Manual(manual).dispatch_readiness(state, now),
                        Ok(ManualRecoveryReadiness::Ready)
                    )
            })?;
            Some(manual.turn.clone())
        })
        .collect()
}

fn deferred_refresh(
    batch: &str,
    count: usize,
    error: crate::codex_guardian::NativeUsageRefreshError,
) -> UsageLimitResumeReport {
    log::warn!("[Codex/Recovery] {batch} batch refresh unavailable: {error:?}");
    let timed_out = matches!(
        error,
        crate::codex_guardian::NativeUsageRefreshError::ScanTimedOut
    );
    let mut report = UsageLimitResumeReport {
        candidate_count: count,
        deferred: count,
        desktop_unavailable: if timed_out { 0 } else { count },
        ..Default::default()
    };
    if timed_out && count > 0 {
        report.blockers.insert("scan_in_progress", count);
    }
    report.log_batch(batch);
    report
}

async fn resume_ribbon_ticket(
    ticket: RibbonRecoveryTicket,
    stage: &mut CodexContinuationStage,
) -> RibbonAttempt {
    let binding = {
        let Ok(states) = usage_limit_resume_states() else {
            return (UsageLimitResumeOutcome::Deferred, "storage_unavailable");
        };
        match ticket.dispatch_binding(&states, Instant::now()) {
            Ok(binding) => binding,
            Err(attempt) => return attempt,
        }
    };
    match binding {
        RibbonRecoveryBinding::UsageLimit(candidate) => {
            resume_usage_limited_turn(ticket.epoch, candidate, stage).await
        }
        RibbonRecoveryBinding::Manual {
            kind,
            head,
            readiness,
        } => {
            let RibbonRecoveryBinding::Manual { head: clicked, .. } = ticket.binding else {
                return (UsageLimitResumeOutcome::Skipped, "binding_changed");
            };
            resume_manual_ribbon_turn(
                ticket.epoch,
                kind,
                head,
                clicked.read_at_ms,
                readiness == ManualRecoveryReadiness::Loadable,
                stage,
            )
            .await
        }
    }
}

async fn resume_manual_ribbon_turn(
    epoch: OwnerContinuationEpoch,
    kind: ManualRecoveryKind,
    head: UnreadyUsageLimitTurn,
    action_cutoff_ms: i64,
    load_required: bool,
    stage: &mut CodexContinuationStage,
) -> RibbonAttempt {
    *stage = CodexContinuationStage::Reservation;
    let operation_id = uuid::Uuid::new_v4().to_string();
    let operation = match reserve_owner_continuation(&epoch, &head.turn_id, &operation_id) {
        Ok(OwnerContinuationReservation::Reserved(operation)) => operation,
        Ok(OwnerContinuationReservation::AttachOnly(receipt)) => {
            return attached_attempt(receipt.status);
        }
        Err(error) => return reservation_failure(error),
    };
    let commit_started = AtomicBool::new(false);
    let authorize = |final_commit: bool| {
        if !final_commit {
            return owner_continuation_is_reserved(&operation);
        }
        let cutoff = UnreadyUsageLimitTurn {
            read_at_ms: action_cutoff_ms,
            ..head.clone()
        };
        let authorized = authorize_continuation_commit_if(
            &operation,
            |state| match manual_ribbon_source_at(state, kind, &cutoff, Instant::now()) {
                Ok(RibbonRecoverySource::Manual(manual)) => match manual.readiness {
                    ManualRecoveryReadiness::Ready => manual.turn.read_at_ms >= head.read_at_ms,
                    ManualRecoveryReadiness::Loadable => {
                        load_required && manual.turn.read_at_ms == head.read_at_ms
                    }
                    _ => false,
                },
                Ok(RibbonRecoverySource::UsageLimit(_)) => load_required,
                Err(_) => false,
            },
            persist_states,
        );
        if authorized {
            commit_started.store(true, Ordering::Relaxed);
        }
        authorized
    };
    let result = await_desktop_continuation(
        crate::codex_desktop::submit_codex_loadable_continuation(
            &head,
            &operation_id,
            action_cutoff_ms,
            kind == ManualRecoveryKind::UsageLimit,
            load_required,
            CodexContinuationDispatch {
                authorize: &authorize,
                stage,
            },
        ),
        tokio::time::Instant::now() + DESKTOP_READY_TIMEOUT,
        || commit_started.load(Ordering::Relaxed),
    )
    .await;
    finish_ribbon_attempt(&operation, None, result)
}

fn attached_attempt(status: OwnerContinuationStatus) -> RibbonAttempt {
    use UsageLimitResumeOutcome::{Deferred, Skipped, Uncertain};
    match status {
        OwnerContinuationStatus::Reserved => (Deferred, "owner_busy"),
        OwnerContinuationStatus::Committing | OwnerContinuationStatus::Uncertain => {
            (Uncertain, "submission_uncertain")
        }
        // Attaching to an earlier submission did not send a new Continue.
        OwnerContinuationStatus::Submitted => (Skipped, "already_submitted"),
        OwnerContinuationStatus::Refused => (Skipped, "already_settled"),
    }
}

fn ribbon_blocker(blocker: &'static str) -> &'static str {
    match blocker {
        "latest_turn_active" => "thread_active",
        "thread_identity_changed"
        | "thread_changed_or_cancelled"
        | "latest_turn_not_recoverable" => "turn_changed",
        "thread_model_changed" => "binding_changed",
        "desktop_protocol_error"
        | "desktop_evaluation_failed"
        | "desktop_preparation_unresponsive" => "renderer_unavailable",
        _ => blocker,
    }
}

async fn await_desktop_continuation<F: std::future::Future>(
    submit: F,
    preparation_deadline: tokio::time::Instant,
    commit_started: impl FnOnce() -> bool,
) -> Option<F::Output> {
    tokio::pin!(submit);
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(preparation_deadline) => {}
        result = &mut submit => return Some(result),
    }
    // Once authorized, only the already-polled submission can finish. Its
    // renderer has its own acknowledgement deadline.
    if commit_started() {
        tokio::time::timeout(crate::codex_desktop::CODEX_CONTINUATION_ACK_TIMEOUT, submit)
            .await
            .ok()
    } else {
        None
    }
}

async fn resume_usage_limited_turn(
    epoch: OwnerContinuationEpoch,
    candidate: UsageLimitCandidate,
    stage: &mut CodexContinuationStage,
) -> RibbonAttempt {
    *stage = CodexContinuationStage::Reservation;
    let turn = &candidate.turn;
    let operation = match reserve_continuation(
        &epoch,
        &turn.turn_id,
        &candidate.operation_id(),
        Some(&candidate),
    ) {
        Ok(OwnerContinuationReservation::Reserved(operation)) => operation,
        Ok(OwnerContinuationReservation::AttachOnly(receipt)) => {
            return attached_attempt(receipt.status)
        }
        Err(error) => return reservation_failure(error),
    };
    let renderer_operation_id = uuid::Uuid::new_v4().to_string();
    let (observed_at_ms, evidence) = candidate.continuation_observation();
    let commit_started = AtomicBool::new(false);
    let authorize = |final_commit: bool| {
        if !final_commit {
            return owner_continuation_is_reserved(&operation);
        }
        let authorized =
            authorize_continuation_commit(&operation, Some(&candidate), persist_states);
        if authorized {
            commit_started.store(true, Ordering::Relaxed);
        }
        authorized
    };
    let result = await_desktop_continuation(
        crate::codex_desktop::submit_codex_usage_limit_continuation(
            &turn.thread_id,
            &renderer_operation_id,
            candidate.expected_model(),
            observed_at_ms,
            &turn.turn_id,
            evidence,
            CodexContinuationDispatch {
                authorize: &authorize,
                stage,
            },
        ),
        tokio::time::Instant::now() + DESKTOP_READY_TIMEOUT,
        || commit_started.load(Ordering::Relaxed),
    )
    .await;
    finish_ribbon_attempt(&operation, Some(&candidate), result)
}

fn finish_ribbon_attempt(
    operation: &OwnerContinuationOperation,
    candidate: Option<&UsageLimitCandidate>,
    result: Option<Result<crate::codex_desktop::CodexContinuationResult, String>>,
) -> RibbonAttempt {
    let already_submitted_marker = matches!(
        result.as_ref(),
        Some(Ok(result))
            if result.submitted
                && result.message == "Continuation was already submitted for this interrupted turn"
    );
    let blocker = match result.as_ref() {
        Some(Ok(result)) if !result.submitted => Some(desktop_readiness_blocker(&result.message)),
        Some(Err(error)) => Some(desktop_readiness_blocker(error)),
        None => Some("desktop_preparation_unresponsive"),
        _ => None,
    };
    let reason = ribbon_blocker(blocker.unwrap_or("desktop_readiness_unknown"));
    let desktop_unavailable = blocker.filter(|blocker| {
        matches!(
            *blocker,
            "compatibility_runtime_unavailable"
                | "desktop_request_client_unavailable"
                | "desktop_command_timeout"
                | "desktop_connection_unavailable"
                | "desktop_target_unavailable"
        )
    });
    let (outcome, deferred) = match result {
        Some(Ok(result)) if result.submitted => (
            result
                .turn_id
                .map_or(OwnerContinuationOutcome::Uncertain, |turn_id| {
                    OwnerContinuationOutcome::Submitted { turn_id }
                }),
            false,
        ),
        Some(Ok(result)) if result.mutation_attempted => {
            (OwnerContinuationOutcome::Uncertain, false)
        }
        Some(Ok(result)) => (
            OwnerContinuationOutcome::Refused,
            result.usage_limit_deferred
                || desktop_unavailable.is_some()
                || matches!(
                    reason,
                    "thread_active"
                        | "thread_not_loaded"
                        | "thread_load_unconfirmed"
                        | "thread_pending_work"
                        | "observation_unavailable"
                        | "renderer_unavailable"
                ),
        ),
        // The journal distinguishes read-only preparation from an authorized
        // send when the transport stops yielding a result.
        Some(Err(_)) | None => (OwnerContinuationOutcome::Uncertain, true),
    };
    let receipt = finish_owner_continuation(operation, outcome);
    let status = match receipt.status {
        // Keep the accepted turn in the journal so later clicks can attach.
        OwnerContinuationStatus::Submitted if already_submitted_marker => {
            return attached_attempt(receipt.status);
        }
        OwnerContinuationStatus::Submitted => UsageLimitResumeOutcome::Submitted,
        OwnerContinuationStatus::Committing | OwnerContinuationStatus::Uncertain => {
            UsageLimitResumeOutcome::Uncertain
        }
        OwnerContinuationStatus::Refused => {
            let Ok(mut states) = recovery_states().lock() else {
                return (UsageLimitResumeOutcome::Skipped, "storage_unavailable");
            };
            let Some(state) = states.get_mut(&operation.epoch.thread_id) else {
                return (UsageLimitResumeOutcome::Skipped, "observation_unavailable");
            };
            let current = state.action_epoch == operation.epoch.action_epoch
                && candidate
                    .is_none_or(|candidate| usage_limit_candidate_is_current(state, candidate));
            // Interrupted clicks have random IDs. A definitive no-send must
            // not fill the per-thread journal with a new tombstone per click.
            if deferred || candidate.is_none() {
                if owner_operation_matches(state, operation)
                    && state.continuations[&operation.operation_id].status
                        == OwnerContinuationStatus::Refused
                {
                    state.continuations.remove(&operation.operation_id);
                    persist_states(&mut states);
                }
                if !current {
                    return (UsageLimitResumeOutcome::Skipped, "turn_changed");
                }
                let outcome = if deferred {
                    desktop_unavailable.map_or(
                        UsageLimitResumeOutcome::Deferred,
                        UsageLimitResumeOutcome::DesktopUnavailable,
                    )
                } else {
                    UsageLimitResumeOutcome::Skipped
                };
                return (outcome, reason);
            }
            if current {
                state.usage_limit = None;
            }
            UsageLimitResumeOutcome::Skipped
        }
        OwnerContinuationStatus::Reserved => UsageLimitResumeOutcome::Uncertain,
    };
    (status, reason)
}

pub(crate) fn schedule_turn_recovery(context: TurnRecoveryContext, reason: &'static str) {
    let next_attempt = reserve_recovery(&context);
    dispatch_reserved_recovery(&context, reason, next_attempt);
}

fn dispatch_reserved_recovery(
    context: &TurnRecoveryContext,
    reason: &'static str,
    next_attempt: Option<u32>,
) {
    let Some(next_attempt) = next_attempt else {
        if context.desktop_eligible {
            log_recovery_event(
                context,
                if context.max_recoveries == 0 {
                    "disabled"
                } else {
                    "not_scheduled"
                },
                reason,
                None,
            );
        }
        return;
    };

    log_recovery_event(context, "scheduled", reason, Some(next_attempt));
    #[cfg(not(test))]
    {
        let binding = Arc::new(RecoveryProviderBinding::new(
            RECOVERY_DATABASE.get().cloned().unwrap_or_default(),
        ));
        let submit_binding = Arc::clone(&binding);
        tokio::spawn(run_turn_recovery(
            context.clone(),
            reason,
            next_attempt,
            move |context, next_attempt| {
                let submit_binding = Arc::clone(&submit_binding);
                async move {
                    let authorization_context = context.clone();
                    crate::codex_desktop::submit_codex_continuation(
                        &context.desktop_thread_id,
                        &format!("{}:{next_attempt}", context.recovery_id),
                        &context.desktop_model,
                        context.observed_at_ms,
                        context.desktop_turn_id.as_deref(),
                        move |final_commit| {
                            recovery_is_active(&authorization_context)
                                && recovery_binding_is_current(
                                    &submit_binding,
                                    &authorization_context,
                                    next_attempt,
                                )
                                && (!final_commit
                                    || authorize_reserved_recovery(&authorization_context))
                        },
                    )
                    .await
                }
            },
            move |context, next_attempt| {
                recovery_binding_is_current(&binding, context, next_attempt)
            },
        ));
    }
}

/// Logical failed-chat continuation has its own backoff. It never replays the
/// completed tool calls/text of the failed request. The attempt budget stays in
/// the existing per-thread ledger, not in a second timer-owned state store.
fn continuation_backoff(attempt: u32) -> Duration {
    Duration::from_secs(300 * (1u64 << attempt.saturating_sub(1).min(2)))
}

async fn wait_for_continuation_backoff(
    state_lock: &Mutex<RecoveryStates>,
    context: &TurnRecoveryContext,
    next_attempt: u32,
    binding_is_current: &impl Fn(&TurnRecoveryContext, u32) -> bool,
    recovery_now: impl Fn() -> Instant,
) -> bool {
    let until = tokio::time::Instant::now() + continuation_backoff(next_attempt);
    loop {
        if !recovery_is_active_in(state_lock, context) {
            // A new user turn or another owner may clear the reservation while
            // this task is asleep. Surface that cancellation to the activity
            // feed instead of making the scheduled retry look like it vanished.
            log_recovery_event(
                context,
                "cancelled",
                "turn_activity_changed",
                Some(next_attempt),
            );
            return false;
        }
        if !binding_is_current(context, next_attempt) {
            cancel_reserved_recovery_with_clock(state_lock, context, &recovery_now);
            log_recovery_event(
                context,
                "cancelled",
                "recovery_settings_or_provider_changed",
                Some(next_attempt),
            );
            return false;
        }
        // Refresh the canonical lease during a long wait. Otherwise unrelated
        // thread activity could prune a third (20-minute) wait at the 15m TTL.
        let lease_current = state_lock.lock().is_ok_and(|mut states| {
            refresh_recovery_lease(
                &mut states,
                context,
                RecoveryPhase::ReservedRecovery,
                recovery_now(),
            )
        });
        if !lease_current {
            cancel_reserved_recovery_with_clock(state_lock, context, &recovery_now);
            let reason = if RECOVERY_STORAGE_HEALTHY.load(Ordering::SeqCst) {
                "turn_activity_changed"
            } else {
                "recovery_storage_unavailable"
            };
            log_recovery_event(context, "cancelled", reason, Some(next_attempt));
            return false;
        }
        if tokio::time::Instant::now() >= until {
            return true;
        }
        tokio::time::sleep_until(until.min(tokio::time::Instant::now() + Duration::from_secs(5)))
            .await;
    }
}

async fn run_turn_recovery<Submit, SubmitFuture, Binding>(
    context: TurnRecoveryContext,
    reason: &'static str,
    next_attempt: u32,
    submit: Submit,
    binding_is_current: Binding,
) where
    Submit: FnMut(TurnRecoveryContext, u32) -> SubmitFuture,
    SubmitFuture:
        std::future::Future<Output = Result<crate::codex_desktop::CodexContinuationResult, String>>,
    Binding: Fn(&TurnRecoveryContext, u32) -> bool,
{
    if !wait_for_continuation_backoff(
        recovery_states(),
        &context,
        next_attempt,
        &binding_is_current,
        Instant::now,
    )
    .await
    {
        return;
    }
    run_turn_recovery_with_deadline_reporter(
        context,
        reason,
        next_attempt,
        submit,
        binding_is_current,
        |context, attempt, commit_started, blocker| {
            log_recovery_event_with_blocker(
                context,
                if commit_started {
                    "outcome_unknown"
                } else {
                    "submit_failed"
                },
                "desktop_ready_deadline",
                Some(attempt),
                Some(blocker),
            );
        },
    )
    .await;
}

// Classify only known bridge diagnostics. Arbitrary renderer/transport errors
// may contain request data or credentials and must never enter recovery logs.
fn desktop_readiness_blocker(message: &str) -> &'static str {
    if message == DESKTOP_EXACT_TURN_ACTIVE {
        return "thread_active";
    }
    let message = message.to_ascii_lowercase();
    if message.contains("compatibility layer is not ready")
        || message.contains("continuation commit is not ready")
        || message.contains("compatibility runtime was replaced")
    {
        "compatibility_runtime_unavailable"
    } else if message.contains("request client was not found") {
        "desktop_request_client_unavailable"
    } else if message == "the interrupted codex thread is still active" {
        "thread_active"
    } else if message == "the interrupted codex thread is not loaded" {
        "thread_not_loaded"
    } else if message == "thread_load_unconfirmed"
        || message == "the codex thread load could not be confirmed"
        || message.contains("codex did not confirm loading the recoverable chat")
    {
        "thread_load_unconfirmed"
    } else if message == "the interrupted codex thread has pending work" {
        "thread_pending_work"
    } else if message.contains("codex turn is no longer current")
        || message.contains("usage-limit interruption is no longer current")
        || message.contains("does not own the interrupted turn")
        || message.contains("does not have the usage-limit interruption")
        || message.contains("does not have a current loadable chat")
        || message.contains("continuation authorization was revoked")
        || message == "the interrupted codex thread status is unavailable"
        || message == "the codex thread is not ready for continuation"
        || message == "the codex thread could not be confirmed"
        || message == "codex returned an unavailable thread binding"
        || message == "codex returned an unavailable read state"
        || message == "the codex bounded turn metadata is unavailable"
    {
        "observation_unavailable"
    } else if message.contains("codex turn changed")
        || message.contains("turn does not match the recovery candidate")
        || message.contains("turn already completed")
        || message.contains("unread codex usage-limit result changed")
    {
        "thread_identity_changed"
    } else if message.contains("codex provider changed")
        || message.contains("codex model changed")
        || message.contains("changed provider or model")
        || message.contains("not a main chat")
        || message.contains("thread was archived")
    {
        "binding_changed"
    } else if message.contains("submission evidence") || message.contains("user-action persistence")
    {
        "storage_unavailable"
    } else if matches!(
        message.as_str(),
        "the codex turn is still active" | "the usage-limited codex turn is still active"
    ) {
        "latest_turn_active"
    } else if message.starts_with("the latest codex turn is ") {
        // The renderer can report a completed (terminal) turn here, too.
        "latest_turn_not_recoverable"
    } else if message.contains("interrupted without a recoverable error") {
        "interrupted_error_unrecognized"
    } else if message.contains("needs a user action") {
        "permanent_thread_error"
    } else if message.contains("cancelled") || message.contains("user changed or stopped") {
        "thread_changed_or_cancelled"
    } else if message.contains("different thread")
        || message.contains("different codex thread")
        || message.contains("different interrupted request")
        || message.contains("latest codex turn changed")
        || message.contains("did not identify the interrupted turn")
    {
        "thread_identity_changed"
    } else if message.contains("changed model") {
        "thread_model_changed"
    } else if message.contains("timed out waiting for cdp command") {
        "desktop_command_timeout"
    } else if message.contains("connect cdp websocket")
        || message.contains("connecting cdp websocket")
        || message.contains("thread/read timed out")
        || message.contains("failed to send cdp command")
        || message.contains("cdp websocket closed before")
        || message.contains("failed to read cdp message")
    {
        "desktop_connection_unavailable"
    } else if message.contains("failed to parse cdp message")
        || (message.contains("cdp command ") && message.contains(" failed:"))
    {
        "desktop_protocol_error"
    } else if message.contains("cdp evaluation failed")
        || message.contains("cdp continuation commit failed")
    {
        "desktop_evaluation_failed"
    } else if message.contains("continuation is still pending") {
        "desktop_preparation_unresponsive"
    } else if message.contains("codex desktop page target")
        || message.contains("list cdp targets")
        || message.contains("no codex desktop cdp target")
    {
        "desktop_target_unavailable"
    } else {
        "desktop_readiness_unknown"
    }
}

async fn run_turn_recovery_with_deadline_reporter<Submit, SubmitFuture, Binding, Report>(
    context: TurnRecoveryContext,
    reason: &'static str,
    next_attempt: u32,
    mut submit: Submit,
    binding_is_current: Binding,
    mut report_deadline: Report,
) where
    Submit: FnMut(TurnRecoveryContext, u32) -> SubmitFuture,
    SubmitFuture:
        std::future::Future<Output = Result<crate::codex_desktop::CodexContinuationResult, String>>,
    Binding: Fn(&TurnRecoveryContext, u32) -> bool,
    Report: FnMut(&TurnRecoveryContext, u32, bool, &'static str),
{
    let mut last_blocker = "desktop_preparation_unresponsive";
    let mut deadline = tokio::time::Instant::now() + DESKTOP_READY_TIMEOUT;
    let mut checking_late_idle = false;
    while tokio::time::Instant::now() < deadline {
        if !recovery_is_active(&context) {
            // Readiness preparation is still read-only. A manual turn that
            // supersedes this reservation must remain untouched, but the
            // previously scheduled activity needs a terminal explanation.
            log_recovery_event(
                &context,
                "cancelled",
                "turn_activity_changed",
                Some(next_attempt),
            );
            return;
        }
        if !binding_is_current(&context, next_attempt) {
            cancel_reserved_recovery(&context);
            log_recovery_event(
                &context,
                "cancelled",
                "recovery_settings_or_provider_changed",
                Some(next_attempt),
            );
            return;
        }
        // The renderer bridge checks the exact thread's terminal state;
        // it never types into whichever composer happens to be visible.
        let result =
            await_desktop_continuation(submit(context.clone(), next_attempt), deadline, || {
                recovery_commit_started(&context)
            })
            .await;
        let exact_turn_active = match result {
            None => {
                // CDP can lose the acknowledgement after the renderer has
                // started its mutation. Consume only a potentially committed
                // attempt; read-only preparation has not spent the budget.
                let commit_started = recovery_commit_started(&context);
                finish_automatic_dispatch(&context, commit_started, None);
                report_deadline(
                    &context,
                    next_attempt,
                    commit_started,
                    if commit_started {
                        "desktop_commit_acknowledgement_pending"
                    } else {
                        last_blocker
                    },
                );
                return;
            }
            Some(result) => match result {
                Ok(result) if result.submitted => {
                    // The renderer also reports pre-existing mutation markers
                    // as submitted. Only its receipt for this dispatched
                    // request attributes the acknowledgement to this attempt.
                    let acknowledgement = result.turn_id.as_deref().filter(|_| {
                        result.message == "Continuation submitted to the interrupted Codex thread"
                    });
                    let submitted = finish_automatic_dispatch(&context, true, acknowledgement);
                    log_recovery_event(&context, "submitted", reason, Some(submitted));
                    log::warn!(
                        "[Codex/Recovery] submitted continue for session {} ({submitted}/{}) through CDP port {:?}, target {:?}",
                        context.session_id,
                        context.max_recoveries,
                        result.debug_port,
                        result.target_id,
                    );
                    return;
                }
                Ok(result) if result.mutation_attempted => {
                    // The app-server may have accepted the turn while its
                    // acknowledgement was lost. Consume the reservation and
                    // let its persisted renderer marker prevent duplicates.
                    finish_automatic_dispatch(&context, true, None);
                    log_recovery_event(&context, "outcome_unknown", reason, Some(next_attempt));
                    log::warn!(
                        "[Codex/Recovery] continuation outcome unknown for session {}: {}",
                        context.session_id,
                        desktop_readiness_blocker(&result.message)
                    );
                    return;
                }
                Ok(result) => {
                    // A positive no-mutation result makes another preparation
                    // safe. Do not leave a phantom commit for an arriving
                    // manual continuation to charge against this budget.
                    release_refused_recovery_commit(&context);
                    if result.message == DESKTOP_HEAD_CHANGED {
                        finish_automatic_dispatch(&context, false, None);
                        log_recovery_event(
                            &context,
                            "cancelled",
                            "thread_identity_changed",
                            Some(next_attempt),
                        );
                        return;
                    }
                    last_blocker = desktop_readiness_blocker(&result.message);
                    context.desktop_turn_id.is_some() && result.message == DESKTOP_EXACT_TURN_ACTIVE
                }
                Err(_) if recovery_commit_started(&context) => {
                    // A transport or polling error after final authorization
                    // cannot prove that the renderer mutation did not run.
                    finish_automatic_dispatch(&context, true, None);
                    log_recovery_event(
                        &context,
                        "outcome_unknown",
                        "desktop_commit_acknowledgement_disconnected",
                        Some(next_attempt),
                    );
                    return;
                }
                Err(error) => {
                    last_blocker = desktop_readiness_blocker(&error);
                    false
                }
            },
        };
        if checking_late_idle {
            break;
        }
        tokio::time::sleep_until(std::cmp::min(
            deadline,
            tokio::time::Instant::now() + DESKTOP_READY_DELAY,
        ))
        .await;
        if exact_turn_active && tokio::time::Instant::now() >= deadline {
            // Keep the same reservation and job for a single later check.
            // Only a definite refusal for the exact turn can extend readiness.
            checking_late_idle = true;
            let recheck_at = deadline + DESKTOP_LATE_IDLE_DELAY;
            tokio::time::sleep_until(recheck_at).await;
            deadline = recheck_at + DESKTOP_LATE_IDLE_TIMEOUT;
        }
    }

    finish_automatic_dispatch(&context, false, None);
    report_deadline(&context, next_attempt, false, last_blocker);
    log::error!(
        "[Codex/Recovery] failed to submit continue for session {}: {}",
        context.session_id,
        last_blocker
    );
}

fn log_recovery_event(
    context: &TurnRecoveryContext,
    status: &str,
    reason: &str,
    attempt: Option<u32>,
) {
    log_recovery_event_with_blocker(context, status, reason, attempt, None);
}

fn log_recovery_event_with_blocker(
    context: &TurnRecoveryContext,
    status: &str,
    reason: &str,
    attempt: Option<u32>,
    readiness_blocker: Option<&'static str>,
) {
    use super::providers::streaming_retry::sanitize_diagnostic_token;
    crate::usage_events::notify_stream_retry_activity(crate::usage_events::StreamRetryActivity {
        timestamp: chrono::Utc::now().to_rfc3339(),
        stage: "desktop_continuation".into(),
        event: format!("continuation_{}", sanitize_diagnostic_token(status)),
        attempt: attempt.unwrap_or(0),
        max_attempts: Some(context.max_recoveries),
        session_id: sanitize_diagnostic_token(&context.session_id),
        model: sanitize_diagnostic_token(&context.model),
        provider_id: sanitize_diagnostic_token(&context.provider_id),
        reason_class: Some(sanitize_diagnostic_token(readiness_blocker.unwrap_or(
            if status == "disabled" {
                "continuation_policy_disabled"
            } else {
                reason
            },
        ))),
        retry_after_seconds: if status == "scheduled" {
            attempt.map(|attempt| continuation_backoff(attempt).as_secs())
        } else {
            None
        },
    });
    let mut fields = vec![
        ("session", context.session_id.clone()),
        ("model", context.model.clone()),
        ("provider", context.provider_id.clone()),
        ("status", status.to_string()),
        ("reason", reason.to_string()),
        ("budget", context.max_recoveries.to_string()),
    ];
    if let Some(attempt) = attempt {
        fields.push(("attempt", attempt.to_string()));
    }
    if let Some(blocker) = readiness_blocker {
        fields.push(("readiness_blocker", blocker.to_string()));
    }
    crate::proxy::codex_router_log::append_event("turn_recovery", &fields);
}

struct RecoverySseInspection {
    frames: BoundedSseFrames,
    evidence: NativeResponsesEvidence,
}

impl Default for RecoverySseInspection {
    fn default() -> Self {
        Self {
            frames: BoundedSseFrames::new(MAX_RECOVERY_SSE_FRAME_BYTES),
            evidence: NativeResponsesEvidence::default(),
        }
    }
}

impl RecoverySseInspection {
    fn inspect_chunk(&mut self, mut chunk: &[u8]) -> Result<Option<RecoveryDecision>, ()> {
        // A frame the observer could not inspect may contain the real terminal
        // event. Do not authorize recovery from a later, unrelated event.
        while let Some(frame) = self.frames.read(&mut chunk) {
            let SseFrame::Complete(frame) = frame else {
                return Err(());
            };
            let Some((event_name, payload)) = parse_event(&String::from_utf8_lossy(&frame)) else {
                continue;
            };
            self.evidence.observe_event(&event_name, &payload);
            if let Some(disposition) =
                classify_native_responses_terminal(&event_name, &payload, self.evidence)
            {
                return Ok(Some(recovery_decision(
                    disposition,
                    &event_name,
                    &payload,
                    self.evidence,
                )));
            }
        }
        Ok(None)
    }
}

/// Observe the final Responses SSE seen by Codex Desktop without altering it.
/// This works for both native Responses providers and Chat-to-Responses routes.
pub(crate) fn observe_responses_turn_stream(
    stream: impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    context: TurnRecoveryContext,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    let tracked = track_turn(&context);
    async_stream::stream! {
        let _tracked = tracked;
        let mut stream = Box::pin(stream);
        let mut inspection = Some(RecoverySseInspection::default());

        while let Some(item) = stream.next().await {
            if let Some(observer) = inspection.as_mut() {
                match &item {
                    Ok(chunk) => match observer.inspect_chunk(chunk) {
                        Ok(Some(decision)) => {
                            apply_recovery_decision(&context, decision);
                            inspection = None;
                        }
                        Ok(None) => {}
                        Err(()) => {
                            retire_uninspectable_response(&context);
                            log_recovery_event(&context, "not_scheduled", "sse_frame_too_large", None);
                            inspection = None;
                        }
                    },
                    Err(_) => {
                        observe_final_turn_interruption(&context, "downstream_stream_error");
                        inspection = None;
                    }
                }
            }
            yield item;
        }

        if inspection.is_some() {
            observe_final_turn_interruption(&context, "terminal_event_missing");
        }
    }
}

/// Non-SSE Responses bodies use the same terminal classifier and recovery
/// ownership as streams. Unknown JSON cannot prove an interrupted turn.
pub(crate) fn observe_responses_turn_json(value: &Value, context: &TurnRecoveryContext) {
    let event_type = value.get("type").and_then(Value::as_str);
    let status = value
        .pointer("/response/status")
        .or_else(|| value.get("status"))
        .and_then(Value::as_str);
    let event_name = match event_type {
        Some(
            event @ ("response.completed"
            | "response.failed"
            | "response.incomplete"
            | "response.cancelled"
            | "response.canceled"
            | "response.aborted"
            | "response.error"
            | "error"),
        ) => event,
        _ => match status {
            Some("completed") => "response.completed",
            Some("failed") => "response.failed",
            Some("incomplete") => "response.incomplete",
            Some("cancelled") => "response.cancelled",
            Some("canceled") => "response.canceled",
            Some("aborted") => "response.aborted",
            _ if value.get("error").is_some_and(|error| !error.is_null()) => "error",
            _ => {
                mark_observed_turn_completed(context);
                return;
            }
        },
    };
    let payload =
        if value.get("response").is_some() || matches!(event_name, "error" | "response.error") {
            value.clone()
        } else {
            serde_json::json!({"response": value})
        };
    let mut evidence = NativeResponsesEvidence::default();
    evidence.observe_event(event_name, &payload);
    if let Some(disposition) = classify_native_responses_terminal(event_name, &payload, evidence) {
        apply_recovery_decision(
            context,
            recovery_decision(disposition, event_name, &payload, evidence),
        );
    } else {
        mark_observed_turn_completed(context);
    }
}

pub(super) fn apply_recovery_decision(context: &TurnRecoveryContext, decision: RecoveryDecision) {
    match decision {
        RecoveryDecision::Complete => mark_observed_turn_completed(context),
        RecoveryDecision::Ignore => settle_observed_turn(context, false, false),
        RecoveryDecision::ToolStepComplete => mark_observed_tool_step_completed(context),
        RecoveryDecision::Recover(reason) => observe_final_blocking_failure(context, Some(reason)),
        RecoveryDecision::Manual | RecoveryDecision::DeferredUsageLimit => {
            observe_final_blocking_failure(context, None)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecoveryDecision {
    Complete,
    ToolStepComplete,
    Recover(&'static str),
    Manual,
    DeferredUsageLimit,
    Ignore,
}

fn recovery_decision(
    disposition: NativeResponsesTerminalDisposition,
    event_name: &str,
    payload: &Value,
    evidence: NativeResponsesEvidence,
) -> RecoveryDecision {
    let reason = match disposition {
        NativeResponsesTerminalDisposition::Completed => {
            if terminal_excludes_manual_continuation(event_name, payload) {
                return RecoveryDecision::Ignore;
            }
            if deferred_usage_limit_period(event_name, payload).is_some() {
                return RecoveryDecision::DeferredUsageLimit;
            }
            return if evidence.valid_tool_calls > 0 {
                RecoveryDecision::ToolStepComplete
            } else {
                RecoveryDecision::Complete
            };
        }
        NativeResponsesTerminalDisposition::Incomplete => "response_incomplete",
        NativeResponsesTerminalDisposition::Failed => "response_failed",
        NativeResponsesTerminalDisposition::ProtocolError { .. } => "protocol_error",
    };
    blocking_terminal_decision(event_name, payload, reason, true, false)
}

fn parse_event(block: &str) -> Option<(String, Value)> {
    let mut event_name = None;
    let mut data = Vec::new();
    for line in block.lines() {
        if let Some(value) = strip_sse_field(line, "event") {
            event_name = Some(value.trim().to_string());
        } else if let Some(value) = strip_sse_field(line, "data") {
            data.push(value);
        }
    }
    let payload = serde_json::from_str::<Value>(&data.join("\n")).ok()?;
    let event_name = event_name
        .or_else(|| {
            payload
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            // Responses-to-Chat adapters expose a failed Responses event as a
            // plain Chat error envelope. Preserve the terminal boundary for the
            // recovery observer without changing the client-facing payload.
            payload
                .get("error")
                .filter(|error| error.is_object())
                .map(|_| "response.failed".to_string())
        })?;
    Some((event_name, payload))
}

#[cfg(test)]
fn terminal_is_recoverable(event_name: &str, payload: &Value) -> bool {
    terminal_error_code(event_name, payload).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_desktop::NativeLoadableRecoveryTurn;

    #[test]
    fn queue_timeout_and_incompatible_accounts_do_not_submit_another_turn() {
        use crate::proxy::error::ProxyError;
        let error = ProxyError::AdmissionQueueTimeout {
            provider_id: "fixture".into(),
            max_in_flight: 2,
            waited_ms: 30_000,
        };
        assert_eq!(
            forward_recovery_decision(&error, "failed"),
            RecoveryDecision::Manual
        );
        let protocol_error = ProxyError::UpstreamError {
            status: 400,
            body: Some(
                r#"{"error":{"message":"gpt-6.2-sol requires Responses for tool calls; this account only supports Chat Completions","retryable":true}}"#
                    .into(),
            ),
        };
        assert_eq!(
            forward_recovery_decision(&protocol_error, "failed"),
            RecoveryDecision::Manual
        );
    }

    #[test]
    fn manual_recovery_head_uses_camel_case_wire_fields_and_rejects_invalid_values() {
        let head = UnreadyUsageLimitTurn {
            thread_id: "019c0000-0000-7000-8000-000000000001".to_string(),
            turn_id: "019c0000-0001-7000-8000-000000000001".to_string(),
            model: None,
            read_at_ms: 123,
        };
        assert!(head.is_valid());
        let wire = serde_json::to_value(&head).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "threadId": head.thread_id.clone(),
                "turnId": head.turn_id.clone(),
                "readAtMs": 123,
            })
        );

        for invalid in [
            UnreadyUsageLimitTurn {
                thread_id: String::new(),
                ..head.clone()
            },
            UnreadyUsageLimitTurn {
                turn_id: " turn".to_string(),
                ..head.clone()
            },
            UnreadyUsageLimitTurn {
                read_at_ms: 0,
                ..head.clone()
            },
        ] {
            assert!(!invalid.is_valid());
        }
    }

    fn context(session_id: &str, budget: u32) -> TurnRecoveryContext {
        TurnRecoveryContext {
            session_id: session_id.to_string(),
            desktop_thread_id: session_id.to_string(),
            desktop_turn_id: None,
            recovery_id: format!("recovery-{session_id}"),
            observed_at_ms: chrono::Utc::now().timestamp_millis(),
            model: "gpt-test".to_string(),
            desktop_model: "gpt-test".to_string(),
            provider_id: "provider-test".to_string(),
            durable_provider_id: "provider-test".to_string(),
            provider_fingerprint: "fingerprint-test".to_string(),
            desktop_eligible: true,
            max_recoveries: budget,
        }
    }

    fn exact_usage_limit_context(session_id: &str, budget: u32) -> TurnRecoveryContext {
        let mut turn = context(session_id, budget);
        turn.desktop_turn_id = Some(format!("{session_id}-turn"));
        turn
    }

    fn shutdown_evidence_for(context: &TurnRecoveryContext) -> ShutdownRecoveryEvidence {
        let states = recovery_states().lock().unwrap();
        shutdown_recovery_evidence_at(
            states.get_key_value(&context.desktop_thread_id),
            Instant::now(),
            true,
        )
    }

    #[test]
    fn shutdown_exhaustion_requires_a_budget_stop_and_acknowledges_a_racing_proxy_failure() {
        let base = exact_usage_limit_context("shutdown-exhaustion", 1);
        let base_tracking = track_turn(&base);
        assert!(shutdown_evidence_for(&base).pending);
        observe_final_turn_interruption(&base, "response_failed");
        assert!(shutdown_evidence_for(&base).pending);
        assert!(authorize_reserved_recovery(&base));

        let mut failed = base.clone();
        failed.recovery_id.push_str("-continued");
        failed.observed_at_ms += 1;
        failed.desktop_turn_id = Some("shutdown-exhaustion-continued".into());
        begin_turn(&base.desktop_thread_id, true);
        let failed_tracking = track_turn(&failed);
        observe_final_turn_interruption(&failed, "response_failed");
        let committing = shutdown_evidence_for(&failed);
        assert!(committing.pending);
        assert!(committing.uncertain);
        assert!(committing.exhausted_turns.is_empty());

        let accepted_turn_id = failed.desktop_turn_id.as_deref().unwrap();
        finish_automatic_dispatch(&base, true, Some(accepted_turn_id));
        let settled = shutdown_evidence_for(&failed);
        assert!(!settled.pending);
        assert!(!settled.uncertain);
        assert!(!settled.not_exhausted);
        assert_eq!(
            settled.exhausted_turns,
            vec![(
                failed.desktop_thread_id.clone(),
                accepted_turn_id.to_owned(),
                1
            )]
        );

        begin_turn(&failed.desktop_thread_id, false);
        assert!(shutdown_evidence_for(&failed).exhausted_turns.is_empty());
        drop((base_tracking, failed_tracking));
        mark_turn_completed(&base.desktop_thread_id);
    }

    #[test]
    fn shutdown_exhaustion_rejects_uncertain_acknowledgement_and_deferred_failures() {
        for (thread_id, acknowledge, reason) in [
            ("shutdown-unknown", false, Some("response_failed")),
            ("shutdown-deferred", true, None),
        ] {
            let base = exact_usage_limit_context(thread_id, 1);
            let base_tracking = track_turn(&base);
            observe_final_turn_interruption(&base, "response_failed");
            assert!(authorize_reserved_recovery(&base));

            let mut failed = base.clone();
            failed.recovery_id.push_str("-continued");
            failed.observed_at_ms += 1;
            failed.desktop_turn_id = Some(format!("{thread_id}-continued"));
            let acknowledged_turn = acknowledge.then(|| failed.desktop_turn_id.as_deref().unwrap());
            finish_automatic_dispatch(&base, true, acknowledged_turn);
            assert_eq!(shutdown_evidence_for(&base).pending, acknowledge);

            begin_turn(&base.desktop_thread_id, true);
            let failed_tracking = track_turn(&failed);
            observe_final_blocking_failure(&failed, reason);
            let evidence = shutdown_evidence_for(&failed);
            assert!(evidence.exhausted_turns.is_empty());
            assert!(evidence.not_exhausted);
            assert!(!evidence.pending);
            assert_eq!(evidence.uncertain, !acknowledge);
            drop((base_tracking, failed_tracking));
            mark_turn_completed(&base.desktop_thread_id);
        }
    }

    fn confirm_proxy_main_chats(contexts: &[&TurnRecoveryContext]) {
        recovery_states()
            .lock()
            .unwrap()
            .apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                main_chat_proxy_turns: contexts
                    .iter()
                    .map(|context| ObservedUsageLimitTurn {
                        thread_id: context.desktop_thread_id.clone(),
                        turn_id: context.desktop_turn_id.clone().unwrap(),
                        model: Some(context.desktop_model.clone()),
                        model_provider: None,
                        observed_at_ms: context.observed_at_ms,
                    })
                    .collect(),
                ..Default::default()
            }));
    }

    fn temporary_usage_limit_error() -> Value {
        serde_json::json!({
            "type": "usage_limit_reached",
            "message": "You've hit your usage limit. Try again later."
        })
    }

    #[tokio::test]
    async fn bulk_resume_snapshot_selects_exact_temporary_failures_from_http_and_sse() {
        use super::super::error::ProxyError;

        let http = exact_usage_limit_context("bulk-resume-http", 0);
        let sse = exact_usage_limit_context("bulk-resume-sse", 0);
        let unconfirmed = exact_usage_limit_context("bulk-resume-unconfirmed", 0);
        let pending = exact_usage_limit_context("bulk-resume-pending", 0);
        let cancelled = exact_usage_limit_context("bulk-resume-cancelled", 0);
        let hard_limit = exact_usage_limit_context("bulk-resume-quota", 0);
        let no_turn_id = context("bulk-resume-no-exact-turn", 0);
        let mut external = exact_usage_limit_context("bulk-resume-external", 0);
        external.desktop_eligible = false;
        let temporary = ProxyError::UpstreamError {
            status: 429,
            body: Some(serde_json::json!({"error": temporary_usage_limit_error()}).to_string()),
        };
        for turn in [&http, &unconfirmed, &no_turn_id, &external] {
            let tracking = track_turn(turn);
            handle_recovery_forward_error(turn.clone(), &temporary, "upstream_request_failed");
            drop(tracking);
        }

        let frame = serde_json::json!({
            "type": "response.failed",
            "response": {"status": "failed", "error": temporary_usage_limit_error()}
        });
        let terminal = Bytes::from(format!("event: response.failed\ndata: {frame}\n\n"));
        let events = futures::stream::iter([Ok::<_, std::io::Error>(terminal.clone())]);
        let output = observe_responses_turn_stream(events, sse.clone())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(output[0].as_ref().unwrap(), &terminal);

        let pending_tracking = track_turn(&pending);
        let cancelled_tracking = track_turn(&cancelled);
        drop(cancelled_tracking);
        handle_recovery_forward_error(cancelled.clone(), &temporary, "late_error");
        let quota_tracking = track_turn(&hard_limit);
        handle_recovery_forward_error(
            hard_limit.clone(),
            &ProxyError::UpstreamError {
                status: 429,
                body: Some(
                    serde_json::json!({"error": {"type": "insufficient_quota", "message": "Quota exhausted"}})
                        .to_string(),
                ),
            },
            "upstream_request_failed",
        );
        drop(quota_tracking);

        let proxy_turns = proxy_recovery_scan_turns();
        for turn in [&http, &sse, &unconfirmed] {
            let proxy_turn = proxy_turns
                .iter()
                .find(|proxy_turn| proxy_turn.turn.thread_id == turn.desktop_thread_id)
                .unwrap();
            assert_eq!(
                Some(&proxy_turn.turn.turn_id),
                turn.desktop_turn_id.as_ref()
            );
            assert_eq!(proxy_turn.turn.observed_at_ms, turn.observed_at_ms);
        }
        for turn in [&pending, &cancelled, &hard_limit, &no_turn_id, &external] {
            assert!(proxy_turns
                .iter()
                .all(|proxy_turn| proxy_turn.turn.thread_id != turn.desktop_thread_id));
        }

        let candidates = usage_limit_resume_snapshot().unwrap();
        for turn in [&http, &sse, &unconfirmed] {
            assert!(candidates
                .iter()
                .all(|(epoch, _)| epoch.thread_id != turn.desktop_thread_id));
        }

        confirm_proxy_main_chats(&[&http, &sse]);
        let candidates = usage_limit_resume_snapshot().unwrap();
        for turn in [&http, &sse] {
            let (_, candidate) = candidates
                .iter()
                .find(|(epoch, _)| epoch.thread_id == turn.desktop_thread_id)
                .unwrap();
            assert_eq!(Some(&candidate.turn.turn_id), turn.desktop_turn_id.as_ref());
        }
        for turn in [
            &pending,
            &cancelled,
            &hard_limit,
            &no_turn_id,
            &external,
            &unconfirmed,
        ] {
            assert!(candidates
                .iter()
                .all(|(epoch, _)| epoch.thread_id != turn.desktop_thread_id));
        }
        drop(pending_tracking);
        for turn in [&http, &sse, &unconfirmed] {
            mark_turn_completed(&turn.desktop_thread_id);
        }
    }

    #[test]
    fn terminal_usage_limit_response_records_exact_active_proxy_turn() {
        let context = exact_usage_limit_context("response-boundary", 1);
        let tracking = track_turn(&context);
        let decision = final_http_recovery_decision(
            429,
            br#"{"error":{"code":"usage_limit_reached","message":"Daily usage limit exceeded."}}"#,
            true,
            true,
            "final_http_error",
        );
        assert_eq!(decision, RecoveryDecision::DeferredUsageLimit);
        apply_recovery_decision(&context, decision);
        let candidate = proxy_recovery_scan_turns()
            .into_iter()
            .map(|candidate| candidate.turn)
            .find(|candidate| candidate.thread_id == context.desktop_thread_id);
        assert_eq!(
            candidate.map(|candidate| candidate.turn_id),
            context.desktop_turn_id
        );
        drop(tracking);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn terminal_http_returns_retry_only_for_complete_allowed_errors() {
        let raw_rate_limit =
            br#"{"error":{"code":"rate_limit_exceeded","message":"Try again later."}}"#;
        assert_eq!(
            final_http_recovery_decision(429, raw_rate_limit, true, true, "final_http_error"),
            RecoveryDecision::Recover("final_http_error")
        );
        assert_eq!(
            final_http_recovery_decision(429, raw_rate_limit, true, false, "final_http_error"),
            RecoveryDecision::Manual
        );
        for expects_json in [true, false] {
            assert_eq!(
                final_http_recovery_decision(
                    429,
                    &raw_rate_limit[..raw_rate_limit.len() - 1],
                    expects_json,
                    true,
                    "final_http_error",
                ),
                RecoveryDecision::Ignore
            );
        }
    }

    #[test]
    fn upstream_http_error_without_inspectable_evidence_never_offers_recovery() {
        use super::super::error::ProxyError;

        let reason = "final_http_error";
        assert_eq!(
            forward_recovery_decision(
                &ProxyError::UpstreamError {
                    status: 503,
                    body: None
                },
                reason
            ),
            RecoveryDecision::Ignore,
        );
        assert_eq!(
            forward_recovery_decision(
                &ProxyError::UpstreamError {
                    status: 503,
                    body: Some(String::new())
                },
                reason,
            ),
            RecoveryDecision::Recover(reason),
        );
        for body in [
            "event: response.cancelled\ndata: {\"type\":\"response.cancelled\"}\n\n",
            ": upstream comment\r\nevent: error\r\ndata: {\"error\":{\"code\":\"cc_switch_response_pending\"}}\r\n\r\n",
            "\u{feff}event: error\ndata: {\"retryable\":false}\n\n",
        ] {
            assert_eq!(
                forward_recovery_decision(
                    &ProxyError::UpstreamError { status: 503, body: Some(body.into()) },
                    reason,
                ),
                RecoveryDecision::Ignore,
                "SSE on HTTP errors must not become definitive plaintext evidence: {body}",
            );
        }
    }

    #[test]
    fn invalid_request_model_keeps_only_native_corroborated_manual_failure() {
        for (index, invalid_model) in ["unknown", "", " ", " bad-model "].into_iter().enumerate() {
            let mut context = exact_usage_limit_context(&format!("no-request-model-{index}"), 3);
            context.desktop_model = invalid_model.into();
            let tracking = track_turn(&context);
            apply_recovery_decision(
                &context,
                RecoveryDecision::Recover("upstream_request_failed"),
            );
            drop(tracking);

            assert!(!recovery_is_active(&context));
            assert!(ribbon_candidate_for_test(&context.desktop_thread_id).is_none());
            assert!(proxy_recovery_scan_turns().iter().any(|ticket| {
                ticket.turn.thread_id == context.desktop_thread_id
                    && Some(&ticket.turn.turn_id) == context.desktop_turn_id.as_ref()
                    && ticket.request_model.is_none()
            }));
            // The original request did not bind a model. A fresh native read
            // supplies the real model, but must still corroborate this exact turn.
            context.desktop_model = "gpt-test".into();
            confirm_proxy_main_chats(&[&context]);
            assert_eq!(
                ribbon_candidate_for_test(&context.desktop_thread_id).map(|turn| turn.turn_id),
                context.desktop_turn_id
            );
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn ribbon_waits_for_automatic_reservation_and_commit_to_finish() {
        let context = exact_usage_limit_context("bulk-resume-aggressive", 1);
        let tracking = track_turn(&context);
        apply_recovery_decision(&context, RecoveryDecision::Recover("response_failed"));
        drop(tracking);
        assert!(recovery_is_active(&context));
        confirm_proxy_main_chats(&[&context]);
        assert!(ribbon_candidate_for_test(&context.desktop_thread_id).is_none());
        let epoch = capture_owner_continuation_epoch(&context.desktop_thread_id).unwrap();
        let queued_candidate = recovery_states().lock().unwrap()[&epoch.thread_id]
            .usage_limit
            .clone()
            .unwrap();
        assert!(matches!(
            reserve_continuation(
                &epoch,
                &queued_candidate.turn.turn_id,
                &queued_candidate.operation_id(),
                Some(&queued_candidate),
            ),
            Err(OwnerContinuationError::StaleEpoch)
        ));
        assert!(authorize_reserved_recovery(&context));
        confirm_proxy_main_chats(&[&context]);
        assert!(ribbon_candidate_for_test(&context.desktop_thread_id).is_none());
        assert_eq!(finish_reserved_recovery(&context, false), 0);
        let (_, candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(epoch, _)| epoch.thread_id == context.desktop_thread_id)
            .expect("a proven no-send may expose one ticket");
        assert_eq!(candidate.operation_id(), queued_candidate.operation_id());
        let OwnerContinuationReservation::Reserved(operation) = reserve_continuation(
            &epoch,
            &candidate.turn.turn_id,
            &candidate.operation_id(),
            Some(&candidate),
        )
        .unwrap() else {
            panic!("the explicit click should reserve the exact turn after automatic retries");
        };
        begin_turn(&context.desktop_thread_id, false);
        assert!(!authorize_continuation_commit(
            &operation,
            Some(&candidate),
            persist_states,
        ));
        assert_eq!(
            finish_ribbon_attempt(&operation, Some(&candidate), None).0,
            UsageLimitResumeOutcome::Skipped,
        );
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn long_automatic_backoff_refreshes_only_exact_unmutated_proxy_failure() {
        let backoff = continuation_backoff(3);
        assert!(backoff > RECOVERY_STATE_TTL);
        for (case, committed, submitted, displaced) in [
            ("not-authorized", false, false, false),
            ("no-send", true, false, false),
            ("uncertain", true, true, false),
            ("displaced", true, false, true),
        ] {
            let context = exact_usage_limit_context(&format!("long-auto-backoff-{case}"), 3);
            let original_observation = Instant::now();
            let settled_at = original_observation + backoff;
            let mut state = RecoveryState {
                phase: RecoveryPhase::ActiveRequest,
                tracked: Some(context.clone()),
                ..RecoveryState::default()
            };
            state.tracked_epoch = Some(state.action_epoch.clone());
            state.usage_limit =
                UsageLimitCandidate::from_active_proxy_turn(&state, &context, original_observation);
            assert_eq!(
                reserve_recovery_state(&mut state, &context, original_observation),
                Some(1)
            );
            let candidate = state.usage_limit.as_ref().unwrap();
            assert!(!candidate.has_current_proxy_observation(settled_at));
            let confirmed_turn = candidate.turn.clone();
            let proxy_turn = ProxyRecoveryScanTurn {
                turn: ProxyUsageLimitTurn {
                    thread_id: confirmed_turn.thread_id.clone(),
                    turn_id: confirmed_turn.turn_id.clone(),
                    observed_at_ms: confirmed_turn.observed_at_ms,
                },
                request_model: confirmed_turn.model.clone(),
            };
            let mut states = RecoveryStates::default();
            states.insert(context.desktop_thread_id.clone(), state);
            assert_eq!(
                states.proxy_recovery_scan_turns_at(settled_at),
                vec![proxy_turn.clone()]
            );
            // Empty complete scans may run repeatedly during the backoff.
            for _ in 0..2 {
                states.apply_native_usage_limit_snapshot_at(
                    Some(NativeUsageLimitSnapshot {
                        complete: true,
                        ..Default::default()
                    }),
                    settled_at,
                );
                assert_eq!(
                    states.proxy_recovery_scan_turns_at(settled_at),
                    vec![proxy_turn.clone()]
                );
            }
            if committed {
                let state = states.get_mut(&context.desktop_thread_id).unwrap();
                state.phase = RecoveryPhase::CommittingRecovery;
                state.commit_charged = true;
                state.submitted += 1;
            }
            let confirm = |states: &mut RecoveryStates, displaced| {
                states.apply_native_usage_limit_snapshot_at(
                    Some(NativeUsageLimitSnapshot {
                        main_chat_proxy_turns: vec![confirmed_turn.clone()],
                        stale_proxy_turns: if displaced {
                            vec![proxy_turn.turn.clone()]
                        } else {
                            vec![]
                        },
                        complete: true,
                        ..Default::default()
                    }),
                    settled_at,
                );
            };
            confirm(&mut states, displaced);
            assert_eq!(states.usage_limit_resume_count_at(settled_at).count, 0);

            let state = states.get_mut(&context.desktop_thread_id).unwrap();
            assert_eq!(
                finish_owned_automatic_reservation(state, submitted, settled_at),
                u32::from(submitted)
            );
            if submitted || displaced {
                confirm(&mut states, false);
                assert_eq!(states.usage_limit_resume_count_at(settled_at).count, 0);
            } else {
                let candidate = state.usage_limit.as_ref().unwrap();
                assert_eq!(candidate.proxy_observed_at, Some(settled_at));
                assert_eq!(state.phase, RecoveryPhase::TerminalFailure);
                assert!(state.proxy_candidate_for_native_scan(settled_at).is_some());
                assert!(state
                    .proxy_candidate_for_native_scan(
                        settled_at + RECOVERY_STATE_TTL + Duration::from_secs(1)
                    )
                    .is_none());
                assert_eq!(states.usage_limit_resume_count_at(settled_at).count, 1);
            }
        }
    }

    #[tokio::test]
    async fn long_backoff_policy_cancellation_keeps_only_current_unmutated_proxy_failure() {
        for case in ["no-mutation", "displaced", "unknown-commit"] {
            let context = exact_usage_limit_context(&format!("long-policy-cancel-{case}"), 3);
            let old_proxy_observation = Instant::now();
            let old_native_confirmation = old_proxy_observation;
            let now = old_proxy_observation + continuation_backoff(3);
            let mut state = RecoveryState {
                phase: RecoveryPhase::ActiveRequest,
                tracked: Some(context.clone()),
                submitted: 2,
                ..RecoveryState::default()
            };
            state.tracked_epoch = Some(state.action_epoch.clone());
            state.usage_limit = UsageLimitCandidate::from_active_proxy_turn(
                &state,
                &context,
                old_proxy_observation,
            );
            assert_eq!(
                reserve_recovery_state(&mut state, &context, old_proxy_observation),
                Some(3)
            );
            let evidence = if case == "displaced" {
                NativeUsageLimitEvidence::Displaced
            } else {
                NativeUsageLimitEvidence::ConfirmedProxyMainChat {
                    confirmed_at: old_native_confirmation,
                    model: context.desktop_model.clone(),
                }
            };
            let candidate = state.usage_limit.as_mut().unwrap();
            let original_turn = candidate.turn.clone();
            candidate.native_evidence = evidence.clone();
            assert!(!candidate.has_current_proxy_observation(now));
            if case == "unknown-commit" {
                state.phase = RecoveryPhase::CommittingRecovery;
                state.commit_charged = true;
                state.submitted = 3;
            }
            let mut states = RecoveryStates::default();
            states.insert(context.desktop_thread_id.clone(), state);
            let state_lock = Mutex::new(states);

            assert!(
                !wait_for_continuation_backoff(&state_lock, &context, 3, &|_, _| false, || now)
                    .await
            );

            let mut states = state_lock.into_inner().unwrap();
            let state = states.remove(&context.desktop_thread_id).unwrap();
            assert!(eligible_usage_limit_candidate_at(&state, now).is_none());
            let candidate = state.usage_limit.as_ref().unwrap();
            assert_eq!(candidate.turn, original_turn);
            assert_eq!(candidate.native_evidence, evidence);
            match case {
                "no-mutation" => {
                    assert_eq!(state.phase, RecoveryPhase::TerminalFailure);
                    assert_eq!(state.submitted, 2);
                    assert_eq!(candidate.proxy_observed_at, Some(now));
                    states.insert(context.desktop_thread_id.clone(), state);
                    states.apply_native_usage_limit_snapshot_at(
                        Some(NativeUsageLimitSnapshot {
                            main_chat_proxy_turns: vec![original_turn.clone()],
                            complete: true,
                            ..Default::default()
                        }),
                        now,
                    );
                    let candidate =
                        eligible_usage_limit_candidate_at(&states[&context.desktop_thread_id], now)
                            .unwrap();
                    assert_eq!(candidate.turn, original_turn);
                }
                "displaced" => {
                    assert_ne!(state.phase, RecoveryPhase::TerminalFailure);
                    assert_eq!(state.submitted, 2);
                    assert_eq!(candidate.proxy_observed_at, Some(old_proxy_observation));
                }
                "unknown-commit" => {
                    assert_eq!(state.phase, RecoveryPhase::CommittingRecovery);
                    assert!(state.commit_charged);
                    assert_eq!(state.submitted, 3);
                    assert_eq!(candidate.proxy_observed_at, Some(old_proxy_observation));
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn exhausted_turn_is_not_rearmed_by_duplicate_final_callbacks() {
        let mut turn = exact_usage_limit_context("ribbon-exhausted-terminal-once", 1);
        assert_eq!(reserve_recovery(&turn), Some(1));
        assert!(authorize_reserved_recovery(&turn));
        assert_eq!(finish_reserved_recovery(&turn, true), 1);
        let previous_turn = turn.desktop_turn_id.clone().unwrap();
        turn.desktop_turn_id = Some(format!("{previous_turn}-next"));
        let tracking = observe_next_continuation(&mut turn);
        observe_final_turn_interruption(&turn, "terminal_event_missing");
        drop(tracking);
        confirm_proxy_main_chats(&[&turn]);
        let candidate = ribbon_candidate_for_test(&turn.desktop_thread_id).unwrap();
        assert_eq!(Some(&candidate.turn_id), turn.desktop_turn_id.as_ref());

        let duplicate_tracking = track_turn(&turn);
        mark_observed_turn_completed(&turn);
        observe_final_turn_interruption(&turn, "late_callback");
        drop(duplicate_tracking);
        assert_eq!(
            ribbon_candidate_for_test(&turn.desktop_thread_id),
            Some(candidate)
        );
        assert_eq!(
            recovery_states().lock().unwrap()[&turn.desktop_thread_id].submitted,
            1
        );
        assert!(!recovery_reserved_for_test(&turn.desktop_thread_id));
        mark_turn_completed(&turn.desktop_thread_id);
    }

    #[test]
    fn bulk_resume_can_retry_after_native_confirmation_temporarily_conflicts() {
        let context = exact_usage_limit_context("bulk-resume-confirmation-conflict", 0);
        let tracking = track_turn(&context);
        apply_recovery_decision(&context, RecoveryDecision::Manual);
        drop(tracking);
        confirm_proxy_main_chats(&[&context]);
        let (epoch, candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(epoch, _)| epoch.thread_id == context.desktop_thread_id)
            .unwrap();
        let OwnerContinuationReservation::Reserved(operation) = reserve_continuation(
            &epoch,
            &candidate.turn.turn_id,
            &candidate.operation_id(),
            Some(&candidate),
        )
        .unwrap() else {
            panic!("the first click should reserve");
        };
        recovery_states()
            .lock()
            .unwrap()
            .apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                main_chat_proxy_turns: vec![candidate.turn.clone()],
                conflicting_thread_ids: vec![epoch.thread_id.clone()],
                ..Default::default()
            }));
        assert!(!authorize_continuation_commit(
            &operation,
            Some(&candidate),
            persist_states,
        ));
        assert_eq!(
            finish_ribbon_attempt(
                &operation,
                Some(&candidate),
                Some(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: false,
                    mutation_attempted: false,
                    usage_limit_deferred: true,
                    turn_id: None,
                    debug_port: None,
                    target_id: None,
                    message: String::new(),
                })),
            )
            .0,
            UsageLimitResumeOutcome::Skipped,
        );
        recovery_states()
            .lock()
            .unwrap()
            .replace_native_usage_limit_snapshot(vec![candidate.turn.clone()], Vec::new(), false);
        let (_, confirmed) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(observed, _)| observed.thread_id == epoch.thread_id)
            .expect("fresh confirmation should make the turn eligible again");
        assert!(matches!(
            reserve_continuation(
                &epoch,
                &confirmed.turn.turn_id,
                &confirmed.operation_id(),
                Some(&confirmed),
            ),
            Ok(OwnerContinuationReservation::Reserved(_))
        ));
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn bulk_resume_retries_preparation_after_timeout_and_fences_a_possible_send() {
        let context = exact_usage_limit_context("bulk-resume-timeout", 0);
        let tracking = track_turn(&context);
        apply_recovery_decision(&context, RecoveryDecision::Manual);
        drop(tracking);
        confirm_proxy_main_chats(&[&context]);
        let (epoch, candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(epoch, _)| epoch.thread_id == context.desktop_thread_id)
            .unwrap();
        let reserve = || {
            reserve_continuation(
                &epoch,
                &candidate.turn.turn_id,
                &candidate.operation_id(),
                Some(&candidate),
            )
            .unwrap()
        };
        let OwnerContinuationReservation::Reserved(operation) = reserve() else {
            panic!("the first click should reserve");
        };
        assert!(matches!(
            reserve(),
            OwnerContinuationReservation::AttachOnly(_)
        ));
        assert_eq!(
            finish_ribbon_attempt(&operation, Some(&candidate), None).0,
            UsageLimitResumeOutcome::Deferred,
        );
        let OwnerContinuationReservation::Reserved(retry) = reserve() else {
            panic!("an uncommitted timeout should leave the turn available");
        };
        assert!(authorize_continuation_commit(
            &retry,
            Some(&candidate),
            persist_states
        ));
        assert_eq!(
            finish_ribbon_attempt(&retry, Some(&candidate), None).0,
            UsageLimitResumeOutcome::Uncertain,
        );
        let OwnerContinuationReservation::AttachOnly(receipt) = reserve() else {
            panic!("an unconfirmed send must retain its receipt");
        };
        assert_eq!(receipt.status, OwnerContinuationStatus::Uncertain);
        assert!(usage_limit_resume_snapshot()
            .unwrap()
            .iter()
            .all(|(observed, _)| observed.thread_id != epoch.thread_id));
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn bulk_resume_counts_only_new_sends_and_keeps_accepted_turn_evidence() {
        for (thread_id, message, expected) in [
            (
                "bulk-ribbon-prior-send",
                "Continuation was already submitted for this interrupted turn",
                (UsageLimitResumeOutcome::Skipped, "already_submitted"),
            ),
            (
                "bulk-ribbon-new-send",
                "Continuation submitted to the interrupted Codex thread",
                (
                    UsageLimitResumeOutcome::Submitted,
                    "desktop_readiness_unknown",
                ),
            ),
        ] {
            let epoch = capture_owner_continuation_epoch(thread_id).unwrap();
            let operation_id = uuid::Uuid::new_v4().to_string();
            let OwnerContinuationReservation::Reserved(operation) =
                reserve_owner_continuation(&epoch, "base-turn", &operation_id).unwrap()
            else {
                panic!("the click should reserve");
            };
            assert!(authorize_owner_continuation_commit(&operation));

            let result = finish_ribbon_attempt(
                &operation,
                None,
                Some(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: true,
                    mutation_attempted: true,
                    usage_limit_deferred: false,
                    turn_id: Some("accepted-turn".into()),
                    debug_port: None,
                    target_id: None,
                    message: message.into(),
                })),
            );
            assert_eq!(result, expected);
            let retry_id = uuid::Uuid::new_v4().to_string();
            let OwnerContinuationReservation::AttachOnly(receipt) =
                reserve_owner_continuation(&epoch, "base-turn", &retry_id).unwrap()
            else {
                panic!("the next click should attach to the accepted turn");
            };
            assert_eq!(receipt.status, OwnerContinuationStatus::Submitted);
            assert_eq!(
                receipt.acknowledged_turn_id.as_deref(),
                Some("accepted-turn")
            );
            cleanup_owner_test(&epoch);
        }
    }

    #[test]
    fn bulk_resume_reports_an_unavailable_desktop_only_before_a_possible_send() {
        let context = exact_usage_limit_context("bulk-resume-desktop-unavailable", 0);
        let tracking = track_turn(&context);
        apply_recovery_decision(&context, RecoveryDecision::Manual);
        drop(tracking);
        confirm_proxy_main_chats(&[&context]);
        let (epoch, candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(epoch, _)| epoch.thread_id == context.desktop_thread_id)
            .unwrap();
        let reserve = || {
            reserve_continuation(
                &epoch,
                &candidate.turn.turn_id,
                &candidate.operation_id(),
                Some(&candidate),
            )
            .unwrap()
        };
        let unavailable = || Some(Err("port 9229: failed to list CDP targets: REDACTED".into()));
        let OwnerContinuationReservation::Reserved(operation) = reserve() else {
            panic!("the first click should reserve");
        };
        let (deferred, reason) = finish_ribbon_attempt(&operation, Some(&candidate), unavailable());
        assert_eq!(
            deferred,
            UsageLimitResumeOutcome::DesktopUnavailable("desktop_target_unavailable"),
        );

        let OwnerContinuationReservation::Reserved(retry) = reserve() else {
            panic!("a connection error before authorization should allow retry");
        };
        assert!(authorize_continuation_commit(
            &retry,
            Some(&candidate),
            persist_states,
        ));
        let (uncertain, unconfirmed) =
            finish_ribbon_attempt(&retry, Some(&candidate), unavailable());
        assert_eq!(uncertain, UsageLimitResumeOutcome::Uncertain);
        assert!(matches!(
            reserve(),
            OwnerContinuationReservation::AttachOnly(receipt)
                if receipt.status == OwnerContinuationStatus::Uncertain
        ));

        let mut report = UsageLimitResumeReport {
            candidate_count: 2,
            ..Default::default()
        };
        report.record_attempt(1, deferred, reason, CodexContinuationStage::Preparation);
        report.record_attempt(
            2,
            uncertain,
            unconfirmed,
            CodexContinuationStage::CommitAcknowledgement,
        );
        assert_eq!(
            report.blockers_by_stage,
            BTreeMap::from([
                (
                    "preparation",
                    BTreeMap::from([("desktop_target_unavailable", 1)]),
                ),
                (
                    "commit_acknowledgement",
                    BTreeMap::from([("submission_uncertain", 1)]),
                ),
            ])
        );
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::json!({
                "candidateCount": 2,
                "submitted": 0,
                "deferred": 1,
                "desktopUnavailable": 1,
                "skipped": 0,
                "uncertain": 1,
                "blockers": {"submission_uncertain": 1},
            }),
        );
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn native_snapshots_merge_matching_turns_and_require_current_evidence() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "bulk-resume-overlapping-views".into(),
            turn_id: "matching-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        let mut duplicate = turn.clone();
        duplicate.observed_at_ms += 1;
        let mut states = HashMap::new();
        merge_native_usage_limit_candidates(
            &mut states,
            NativeUsageLimitSnapshot {
                candidates: vec![duplicate, turn.clone()],
                complete: true,
                ..Default::default()
            },
        );
        let state = &states[&turn.thread_id];
        assert_eq!(eligible_usage_limit_candidate(state).unwrap().turn, turn);

        let mut conflict = turn.clone();
        conflict.turn_id = "conflicting-turn".into();
        merge_native_usage_limit_candidates(
            &mut states,
            NativeUsageLimitSnapshot {
                candidates: vec![turn.clone(), conflict],
                complete: true,
                ..Default::default()
            },
        );
        assert!(!states.contains_key(&turn.thread_id));

        let observed_at = Instant::now();
        let now = observed_at + RECOVERY_STATE_TTL + Duration::from_secs(1);
        let proxy = UsageLimitCandidate {
            turn: turn.clone(),
            proxy_observed_at: Some(observed_at),
            native_evidence: NativeUsageLimitEvidence::Absent,
        };
        let mut state = RecoveryState {
            usage_limit: Some(proxy),
            ..Default::default()
        };
        assert!(eligible_usage_limit_candidate_at(&state, now).is_none());
        state.updated_at = now;
        states.insert(turn.thread_id.clone(), state);
        merge_native_usage_limit_candidates_at(
            &mut states,
            NativeUsageLimitSnapshot {
                candidates: vec![turn.clone()],
                complete: true,
                ..Default::default()
            },
            now,
            1,
        );
        assert!(eligible_usage_limit_candidate_at(&states[&turn.thread_id], now).is_some());
        merge_native_usage_limit_candidates_at(
            &mut states,
            NativeUsageLimitSnapshot {
                complete: true,
                ..Default::default()
            },
            now,
            1,
        );
        assert!(!states.contains_key(&turn.thread_id));
    }

    #[test]
    fn exact_native_failure_cannot_retire_a_live_request_or_override_a_success() {
        let tracked = exact_usage_limit_context("native-active-current-process", 3);
        let exact_failure_read = || NativeUsageLimitSnapshot {
            candidates: vec![ObservedUsageLimitTurn {
                thread_id: tracked.desktop_thread_id.clone(),
                turn_id: tracked.desktop_turn_id.clone().unwrap(),
                model: Some(tracked.desktop_model.clone()),
                model_provider: None,
                observed_at_ms: tracked.observed_at_ms + 1,
            }],
            ..Default::default()
        };
        let tracking = track_turn(&tracked);
        replace_native_usage_limit_candidates(Some(exact_failure_read()));
        {
            let states = recovery_states().lock().unwrap();
            let state = &states[&tracked.desktop_thread_id];
            assert_eq!(state.phase, RecoveryPhase::ActiveRequest);
            assert!(owns_active_proxy_turn(state, &tracked));
            assert!(state.usage_limit.is_none());
        }
        mark_observed_turn_completed(&tracked);
        drop(tracking);
        replace_native_usage_limit_candidates(Some(exact_failure_read()));
        assert!(ribbon_candidate_for_test(&tracked.desktop_thread_id).is_none());
        assert!(!proxy_recovery_scan_turns()
            .iter()
            .any(|ticket| ticket.turn.thread_id == tracked.desktop_thread_id));
        mark_turn_completed(&tracked.desktop_thread_id);
    }

    #[test]
    fn verified_manual_terminals_retire_only_the_exact_settled_tool_step() {
        let now = Instant::now();
        let at = chrono::Utc::now().timestamp_millis() - 100;
        let mut tracked = exact_usage_limit_context("manual-tool-step", 3);
        tracked.observed_at_ms = at - 10;
        let head = UnreadyUsageLimitTurn {
            thread_id: tracked.desktop_thread_id.clone(),
            turn_id: tracked.desktop_turn_id.clone().unwrap(),
            model: Some(tracked.desktop_model.clone()),
            read_at_ms: at,
        };
        let settled = || {
            let mut states = RecoveryStates::default();
            let mut state = RecoveryState {
                phase: RecoveryPhase::ToolStepComplete,
                submitted: 2,
                tracked: Some(tracked.clone()),
                tool_step_completed_at_ms: Some(at),
                ..Default::default()
            };
            state.tracked_epoch = Some(state.action_epoch.clone());
            states.insert(head.thread_id.clone(), state);
            states
        };
        let ready = |turn| NativeUsageLimitSnapshot {
            ready_interrupted_turns: vec![turn],
            ..Default::default()
        };
        let mut states = settled();
        for rejected in [
            UnreadyUsageLimitTurn {
                model: None,
                ..head.clone()
            },
            UnreadyUsageLimitTurn {
                model: Some("other".into()),
                ..head.clone()
            },
            UnreadyUsageLimitTurn {
                turn_id: "other".into(),
                ..head.clone()
            },
        ] {
            assert!(!states.apply_native_usage_limit_snapshot_at(Some(ready(rejected)), now));
            assert_eq!(
                states
                    .usage_limit_resume_count_at(now)
                    .inventory_summary()
                    .tool_exclusions
                    .binding,
                1
            );
        }
        let passive = NativeUsageLimitSnapshot {
            interrupted_turns: vec![head.clone()],
            ..Default::default()
        };
        assert!(!states.apply_native_usage_limit_snapshot_at(Some(passive), now));
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .inventory_summary()
                .tool_exclusions
                .passive,
            1
        );
        let earlier = NativeUsageLimitSnapshot {
            loadable_usage_limit_turns: vec![NativeLoadableRecoveryTurn {
                turn: UnreadyUsageLimitTurn {
                    read_at_ms: at - 1,
                    ..head.clone()
                },
                verified_at_ms: at + 10,
            }],
            ..Default::default()
        };
        assert!(!states.apply_native_usage_limit_snapshot_at(Some(earlier), now));
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .inventory_summary()
                .tool_exclusions
                .stale,
            1
        );
        states.get_mut(&head.thread_id).unwrap().last_action_at_ms = at;
        assert!(!states.apply_native_usage_limit_snapshot_at(Some(ready(head.clone())), now));
        let state = states.get_mut(&head.thread_id).unwrap();
        state.last_action_at_ms = at - 1;
        state.tracked_epoch = Some("superseded".into());
        assert!(!states.apply_native_usage_limit_snapshot_at(Some(ready(head.clone())), now));
        assert_eq!(
            states[&head.thread_id].phase,
            RecoveryPhase::ToolStepComplete
        );
        assert!(ribbon_recovery_tickets(&states, now).is_empty());

        let loadable = NativeLoadableRecoveryTurn::from_turn_for_test(head.clone());
        for (snapshot, ready_count) in [
            (ready(head.clone()), 1),
            (
                NativeUsageLimitSnapshot {
                    loadable_interrupted_turns: vec![loadable.clone()],
                    ..Default::default()
                },
                0,
            ),
            (
                NativeUsageLimitSnapshot {
                    loadable_usage_limit_turns: vec![loadable],
                    ..Default::default()
                },
                0,
            ),
        ] {
            let mut states = settled();
            assert!(states.apply_native_usage_limit_snapshot_at(Some(snapshot), now));
            assert_eq!(
                states[&head.thread_id].phase,
                RecoveryPhase::TerminalFailure
            );
            assert_eq!(states[&head.thread_id].submitted, 2);
            let summary = states.usage_limit_resume_count_at(now).inventory_summary();
            assert_eq!(
                (summary.detected, summary.ready, summary.loadable),
                (1, ready_count, 1 - ready_count)
            );
            assert!(ribbon_recovery_tickets(&states, now)[&head.thread_id].eligible);
        }
    }

    #[test]
    fn only_a_current_exact_native_failure_can_retire_a_settled_tool_step() {
        let mut tracked = exact_usage_limit_context("settled-tool-step", 3);
        tracked.observed_at_ms = 100;
        let action_epoch = "tool-action-epoch".to_owned();
        let mut states = RecoveryStates::default();
        let thread = tracked.desktop_thread_id.clone();
        let ready = ObservedUsageLimitTurn {
            thread_id: thread.clone(),
            turn_id: tracked.desktop_turn_id.clone().unwrap(),
            model: Some(tracked.desktop_model.clone()),
            model_provider: None,
            observed_at_ms: 200,
        };
        states.insert(
            thread.clone(),
            RecoveryState {
                phase: RecoveryPhase::ToolStepComplete,
                submitted: 2,
                tracked: Some(tracked),
                tracked_epoch: Some(action_epoch.clone()),
                action_epoch: action_epoch.clone(),
                tool_step_completed_at_ms: Some(200),
                ..RecoveryState::default()
            },
        );
        let publish = |states: &mut RecoveryStates, row| {
            states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                candidates: vec![row],
                ..Default::default()
            }))
        };
        for row in [
            ObservedUsageLimitTurn {
                observed_at_ms: 199,
                ..ready.clone()
            },
            ObservedUsageLimitTurn {
                model: None,
                ..ready.clone()
            },
            ObservedUsageLimitTurn {
                model: Some("wrong-model".into()),
                ..ready.clone()
            },
            ObservedUsageLimitTurn {
                turn_id: "wrong-turn".into(),
                ..ready.clone()
            },
        ] {
            assert!(!publish(&mut states, row));
            assert_eq!(states[&thread].phase, RecoveryPhase::ToolStepComplete);
            assert!(states[&thread].usage_limit.is_none());
        }
        states.get_mut(&thread).unwrap().tracked_epoch = Some("stale-epoch".into());
        assert!(!publish(&mut states, ready.clone()));
        states.get_mut(&thread).unwrap().tracked_epoch = Some(action_epoch);
        assert!(
            !states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                candidates: vec![ready.clone()],
                unready_turns: vec![UnreadyUsageLimitTurn {
                    thread_id: thread.clone(),
                    turn_id: ready.turn_id.clone(),
                    model: None,
                    read_at_ms: 201,
                }],
                ..Default::default()
            }))
        );
        assert_eq!(states[&thread].phase, RecoveryPhase::ToolStepComplete);
        assert!(states[&thread].usage_limit.is_none());
        assert!(publish(&mut states, ready.clone()));
        assert_eq!(states[&thread].phase, RecoveryPhase::TerminalFailure);
        assert_eq!(states[&thread].submitted, 2);
        let candidate = eligible_usage_limit_candidate(&states[&thread]).unwrap();
        assert_eq!(
            candidate.continuation_observation(),
            (200, CodexRibbonEvidence::NativeUsageLimit)
        );
        assert_eq!(candidate.turn, ready);
        assert!(!publish(&mut states, ready));
    }

    #[test]
    fn stale_native_failure_cannot_reclassify_cancelled_or_pending_turns() {
        use super::super::error::ProxyError;
        for (fixture, error) in [
            ("pending", ProxyError::ResponsePending("fixture".into())),
            (
                "bare-424",
                ProxyError::UpstreamError {
                    status: 424,
                    body: Some(String::new()),
                },
            ),
            (
                "cancelled",
                ProxyError::UpstreamError {
                    status: 400,
                    body: Some(r#"{"error":{"code":"cancelled"}}"#.into()),
                },
            ),
        ] {
            let tracked = exact_usage_limit_context(&format!("native-excluded-{fixture}"), 3);
            let tracking = track_turn(&tracked);
            handle_recovery_forward_error(tracked.clone(), &error, "upstream_request_failed");
            drop(tracking);
            replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                candidates: vec![ObservedUsageLimitTurn {
                    thread_id: tracked.desktop_thread_id.clone(),
                    turn_id: tracked.desktop_turn_id.clone().unwrap(),
                    model: Some(tracked.desktop_model.clone()),
                    model_provider: None,
                    observed_at_ms: tracked.observed_at_ms + 1,
                }],
                ..Default::default()
            }));
            assert!(
                ribbon_candidate_for_test(&tracked.desktop_thread_id).is_none(),
                "{fixture}"
            );
            assert!(!recovery_reserved_for_test(&tracked.desktop_thread_id));
            mark_turn_completed(&tracked.desktop_thread_id);
        }
    }

    #[test]
    fn mismatched_native_terminal_turn_does_not_clear_active_request() {
        let mut tracked = exact_usage_limit_context("native-mismatched-active", 3);
        tracked.desktop_turn_id = Some("tracked-turn".into());
        let action_epoch = "current-action-epoch".to_string();
        let mut states = HashMap::from([(
            tracked.desktop_thread_id.clone(),
            RecoveryState {
                phase: RecoveryPhase::ActiveRequest,
                tracked: Some(tracked.clone()),
                tracked_epoch: Some(action_epoch.clone()),
                action_epoch,
                ..RecoveryState::default()
            },
        )]);

        merge_native_usage_limit_candidates(
            &mut states,
            NativeUsageLimitSnapshot {
                candidates: vec![ObservedUsageLimitTurn {
                    thread_id: tracked.desktop_thread_id.clone(),
                    turn_id: "different-turn".into(),
                    model: Some(tracked.desktop_model.clone()),
                    model_provider: None,
                    observed_at_ms: tracked.observed_at_ms + 1,
                }],
                complete: true,
                ..Default::default()
            },
        );

        let state = &states[&tracked.desktop_thread_id];
        assert_eq!(state.phase, RecoveryPhase::ActiveRequest);
        assert!(state.usage_limit.is_none());
        assert!(eligible_usage_limit_candidate(state).is_none());
    }

    #[test]
    fn incomplete_native_snapshot_replaces_a_superseded_turn() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "native-superseded-thread".into(),
            turn_id: "first-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        let newer = ObservedUsageLimitTurn {
            turn_id: "newer-turn".into(),
            observed_at_ms: 200,
            ..turn.clone()
        };
        let mut states = RecoveryStates::default();
        states.replace_native_usage_limit_snapshot(vec![turn.clone()], Vec::new(), true);
        let previous = eligible_usage_limit_candidate(&states[&turn.thread_id])
            .unwrap()
            .clone();

        states.replace_native_usage_limit_snapshot(vec![newer.clone()], Vec::new(), false);

        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());
        let state = &states[&turn.thread_id];
        assert_eq!(eligible_usage_limit_candidate(state).unwrap().turn, newer);
        assert!(!usage_limit_candidate_is_current(state, &previous));
    }

    #[test]
    fn incomplete_native_snapshot_blocks_conflicting_observed_bindings() {
        let native = ObservedUsageLimitTurn {
            thread_id: "native-ambiguous-thread".into(),
            turn_id: "native-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        let proxy = ObservedUsageLimitTurn {
            thread_id: "proxy-conflicting-thread".into(),
            ..native.clone()
        };
        let native_conflict = ObservedUsageLimitTurn {
            turn_id: "different-turn".into(),
            ..native.clone()
        };
        let proxy_conflict = ObservedUsageLimitTurn {
            model: Some("different-model".into()),
            ..proxy.clone()
        };
        let mut states = RecoveryStates::default();
        states.replace_native_usage_limit_snapshot(vec![native.clone()], Vec::new(), true);
        states
            .entry(proxy.thread_id.clone())
            .or_default()
            .usage_limit = Some(UsageLimitCandidate {
            turn: proxy.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });

        states.replace_native_usage_limit_snapshot(
            vec![native.clone(), native_conflict, proxy_conflict],
            Vec::new(),
            false,
        );

        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 0);
        assert!(!count.complete);
        assert_eq!(count.scan_state, "incomplete");
        assert!(count.scan_verified_at_ms.is_some());
        assert!(!states.contains_key(&native.thread_id));
        let proxy_candidate = states[&proxy.thread_id].usage_limit.as_ref().unwrap();
        assert_eq!(proxy_candidate.turn, proxy);
        assert_eq!(
            proxy_candidate.native_evidence,
            NativeUsageLimitEvidence::Conflicting
        );
    }

    #[test]
    fn incomplete_native_snapshot_applies_explicit_conflicts_to_reported_threads() {
        let native = ObservedUsageLimitTurn {
            thread_id: "native-explicit-conflict".into(),
            turn_id: "failed-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        let proxy = ObservedUsageLimitTurn {
            thread_id: "proxy-explicit-conflict".into(),
            ..native.clone()
        };
        let unrelated = ObservedUsageLimitTurn {
            thread_id: "native-unrelated-thread".into(),
            ..native.clone()
        };
        let mut states = RecoveryStates::default();
        states.replace_native_usage_limit_snapshot(
            vec![native.clone(), unrelated.clone()],
            Vec::new(),
            true,
        );
        let proxy_candidate = UsageLimitCandidate {
            turn: proxy.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        };
        states
            .entry(proxy.thread_id.clone())
            .or_default()
            .usage_limit = Some(proxy_candidate.clone());
        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            main_chat_proxy_turns: vec![proxy.clone()],
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 3);

        states.replace_native_usage_limit_snapshot(
            vec![native.clone()],
            vec![native.thread_id.clone(), proxy.thread_id.clone()],
            false,
        );

        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());
        assert!(!states.contains_key(&native.thread_id));
        let proxy_state = &states[&proxy.thread_id];
        assert!(!usage_limit_candidate_is_current(
            proxy_state,
            &proxy_candidate
        ));
        let blocked_proxy = proxy_state.usage_limit.as_ref().unwrap();
        assert_eq!(blocked_proxy.turn, proxy);
        assert_eq!(
            blocked_proxy.proxy_observed_at,
            proxy_candidate.proxy_observed_at
        );
        assert_eq!(
            blocked_proxy.native_evidence,
            NativeUsageLimitEvidence::Conflicting
        );
        assert!(eligible_usage_limit_candidate(&states[&unrelated.thread_id]).is_some());
    }

    #[test]
    fn interrupted_receipts_downgrade_a_runnable_turn_and_deduplicate_matching_renderers() {
        let mut states = RecoveryStates::default();
        let now = Instant::now();
        let read_at_ms = chrono::Utc::now().timestamp_millis();
        let ready = ObservedUsageLimitTurn {
            thread_id: "stopped-thread".into(),
            turn_id: "stopped-turn".into(),
            model: None,
            model_provider: None,
            observed_at_ms: 100,
        };
        let receipt = UnreadyUsageLimitTurn {
            thread_id: ready.thread_id.clone(),
            turn_id: ready.turn_id.clone(),
            model: None,
            read_at_ms,
        };
        states.replace_native_usage_limit_snapshot_at(vec![ready.clone()], vec![], true, now);
        assert_eq!(states.usage_limit_resume_count_at(now).count, 1);
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                candidates: vec![ready.clone()],
                interrupted_turns: vec![receipt.clone(), receipt.clone()],
                unready_turns: vec![receipt.clone()],
                ..Default::default()
            }),
            now,
        );
        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.count, 0);
        assert_eq!(count.interrupted_count, 1);
        assert!(eligible_usage_limit_candidate_at(&states[&ready.thread_id], now).is_none());
        assert!(ledger_from_states(&states).turns.is_empty());
        states.replace_native_usage_limit_snapshot_at(vec![ready.clone()], vec![], false, now);
        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.count, 0);
        assert_eq!(count.interrupted_count, 1);

        let newer_head = UnreadyUsageLimitTurn {
            turn_id: "replacement-turn".into(),
            read_at_ms: read_at_ms + 1,
            ..receipt
        };
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                unready_turns: vec![newer_head],
                ..Default::default()
            }),
            now,
        );
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 0);
    }

    #[test]
    fn transient_observer_loss_preserves_detection_but_requires_fresh_manual_dispatch_proof() {
        use NativeUsageRefreshError::{DesktopConnecting, DesktopNotLinked, ObserverUnavailable};
        let now = Instant::now();
        let head = |id: &str| UnreadyUsageLimitTurn {
            thread_id: id.into(),
            turn_id: format!("{id}-turn"),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let snapshot = || NativeUsageLimitSnapshot {
            ready_interrupted_turns: vec![head("ready")],
            loadable_usage_limit_turns: vec![NativeLoadableRecoveryTurn::from_turn_for_test(head(
                "loadable",
            ))],
            ..Default::default()
        };
        for first in [ObserverUnavailable, DesktopConnecting] {
            let mut states = RecoveryStates::default();
            states.apply_native_usage_limit_snapshot_at(Some(snapshot()), now);
            let clicked = ribbon_recovery_tickets(&states, now);
            assert_eq!(clicked.len(), 2);
            assert!(clicked.values().all(|ticket| ticket.eligible));
            states.apply_native_usage_limit_scan_failure(first, now);
            let count = states.usage_limit_resume_count_at(now);
            let summary = count.inventory_summary();
            assert_eq!(summary.scan_error, Some(first));
            assert_eq!(
                (summary.detected, summary.ready, summary.loadable),
                (2, 0, 0)
            );
            assert_eq!((summary.interrupted, summary.interrupted_ready), (1, 0));
            assert!(clicked
                .values()
                .all(|ticket| ticket.dispatch_binding(&states, now).is_err()));
            let later = now + Duration::from_secs(5);
            states.apply_native_usage_limit_scan_failure(DesktopConnecting, later);
            states.apply_native_usage_limit_snapshot_at(
                Some(NativeUsageLimitSnapshot::default()),
                later,
            );
            let count = states.usage_limit_resume_count_at(later);
            assert_eq!(count.bulk_recovery.detected_count, 2);
            assert!(ribbon_recovery_tickets(&states, later)
                .values()
                .all(|ticket| !ticket.eligible));
            let expired = now + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL + Duration::from_millis(1);
            assert_eq!(
                states
                    .usage_limit_resume_count_at(expired)
                    .bulk_recovery
                    .detected_count,
                0
            );
            states.apply_native_usage_limit_snapshot_at(Some(snapshot()), later);
            let summary = states
                .usage_limit_resume_count_at(later)
                .inventory_summary();
            assert_eq!(
                (summary.detected, summary.ready, summary.loadable),
                (2, 1, 1)
            );
            states.apply_native_usage_limit_scan_failure(first, later);
            states.apply_native_usage_limit_scan_failure(DesktopNotLinked, later);
            assert_eq!(
                states
                    .usage_limit_resume_count_at(later)
                    .bulk_recovery
                    .detected_count,
                0
            );
        }
    }

    #[test]
    fn only_current_confirmed_interrupted_heads_are_counted() {
        let now = Instant::now();
        let ready = UnreadyUsageLimitTurn {
            thread_id: "manual-play".into(),
            turn_id: "manual-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let snapshot = || NativeUsageLimitSnapshot {
            interrupted_turns: vec![ready.clone()],
            ..Default::default()
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(Some(snapshot()), now);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 1);
        states.apply_native_usage_limit_snapshot_at(None, now);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 0);

        let mut conflicting = snapshot();
        conflicting.interrupted_turns.push(UnreadyUsageLimitTurn {
            turn_id: "conflicting-head".into(),
            ..ready.clone()
        });
        states.apply_native_usage_limit_snapshot_at(Some(conflicting), now);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 0);
        let mut excluded = snapshot();
        excluded.conflicting_thread_ids = vec![ready.thread_id.clone()];
        states.apply_native_usage_limit_snapshot_at(Some(excluded), now);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 0);

        states.apply_native_usage_limit_snapshot_at(Some(snapshot()), now);
        let state = states.get_mut(&ready.thread_id).unwrap();
        advance_action_epoch(state);
        state.phase = RecoveryPhase::ActiveRequest;
        states.apply_native_usage_limit_snapshot_at(Some(snapshot()), now);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 0);
        states.get_mut(&ready.thread_id).unwrap().phase = RecoveryPhase::Idle;
        states.apply_native_usage_limit_snapshot_at(Some(snapshot()), now);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 0);
    }

    #[test]
    fn interrupted_projection_exposes_passive_heads_for_manual_opening_and_deduplicates_saved_rows()
    {
        let now = Instant::now();
        let live = saved_head(1, 11);
        let saved = saved_head(2, 22);
        let unconfirmed = saved_head(3, 33);
        let head = UnreadyUsageLimitTurn {
            thread_id: live.thread_id.to_string(),
            turn_id: live.turn_id.to_string(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![head.clone()],
                ..Default::default()
            }),
            now,
        );
        let projection = states.usage_limit_resume_count_at(now);
        assert_eq!(projection.interrupted_count, 1);
        assert!(projection.interrupted_heads.is_empty());
        assert_eq!(projection.open_interrupted_heads.len(), 1);

        let projection = projection.with_saved_interrupted_heads(
            [live, saved_head(1, 10), saved, saved],
            true,
            [live, saved],
        );
        assert_eq!(projection.interrupted_count, 2);
        assert_eq!(projection.saved_interrupted_unconfirmed_count, 0);
        let summary = projection.inventory_summary();
        assert_eq!(
            (
                summary.interrupted,
                summary.interrupted_ready,
                summary.saved
            ),
            (2, 0, 1)
        );
        assert_eq!(summary.saved_scan, "partial");
        assert_eq!(
            serde_json::to_value(&projection).unwrap()["savedInterruptedScanInProgress"],
            true
        );
        assert_eq!(projection.saved_interrupted_heads.len(), 1);
        assert_eq!(
            projection.saved_interrupted_heads[0].thread_id,
            saved.thread_id.to_string()
        );

        let ready = UsageLimitResumeCount {
            interrupted_heads: vec![head.clone()],
            ..Default::default()
        }
        .with_saved_interrupted_heads([live, saved], false, [unconfirmed, unconfirmed]);
        assert_eq!(ready.interrupted_count, 3);
        assert_eq!(ready.saved_interrupted_unconfirmed_count, 1);
        let summary = ready.inventory_summary();
        assert_eq!(summary.interrupted_live, 1);
        assert_eq!(summary.saved_unconfirmed, 1);
        assert_eq!(
            (
                summary.interrupted,
                summary.interrupted_ready,
                summary.saved
            ),
            (3, 1, 1)
        );
        assert_eq!(summary.saved_scan, "complete");
        assert_eq!(
            UsageLimitResumeCount::default()
                .with_saved_interrupted_unavailable()
                .inventory_summary()
                .saved_scan,
            "unavailable"
        );
        assert_eq!(ready.saved_interrupted_heads.len(), 1);
        assert_eq!(
            ready.saved_interrupted_heads[0].thread_id,
            saved.thread_id.to_string()
        );
    }

    fn saved_head(thread: u128, turn: u128) -> SavedThreadHead {
        SavedThreadHead {
            thread_id: uuid::Uuid::from_u128(thread),
            turn_id: uuid::Uuid::from_u128(turn),
        }
    }

    #[test]
    fn saved_projection_excludes_only_the_fresh_displaced_head_across_rotating_scans() {
        use crate::codex_desktop::DisplacedSavedInterruption;

        let now = Instant::now();
        let read_at_ms = chrono::Utc::now().timestamp_millis() - 10;
        let stale = saved_head(1, 11);
        let replaced = saved_head(2, 21);
        let unconfirmed = saved_head(3, 31);
        let expired = saved_head(4, 41);
        let future = saved_head(5, 51);
        let stale_unconfirmed = saved_head(6, 61);
        let receipt = |head, read_at_ms| DisplacedSavedInterruption { head, read_at_ms };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                displaced_saved_interruptions: vec![
                    receipt(stale, read_at_ms),
                    receipt(stale, read_at_ms - 1_000),
                    receipt(saved_head(2, 20), read_at_ms),
                    receipt(expired, read_at_ms - 31_000),
                    receipt(future, read_at_ms + 60_000),
                    receipt(stale_unconfirmed, read_at_ms),
                ],
                ..Default::default()
            }),
            now,
        );
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot::default()),
            now + Duration::from_millis(1),
        );
        let project = |states: &RecoveryStates, now| {
            states
                .usage_limit_resume_count_at(now)
                .with_saved_interrupted_heads(
                    [stale, replaced],
                    false,
                    [unconfirmed, expired, future, stale_unconfirmed],
                )
        };
        assert_eq!(
            states.displaced_saved_interruptions[&stale].read_at_ms,
            read_at_ms
        );
        let count = project(&states, now + Duration::from_millis(1));
        assert_eq!(count.interrupted_count, 4);
        assert_eq!(
            count.saved_interrupted_heads[0].turn_id,
            replaced.turn_id.to_string()
        );
        assert_eq!(count.saved_interrupted_unconfirmed_count, 3);
        assert_eq!(
            count.bulk_recovery.ready_count + count.bulk_recovery.loadable_count,
            0
        );

        let expired_count = project(&states, now + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL);
        assert_eq!(expired_count.interrupted_count, 6);
        states.clear_native_usage_limit_snapshot();
        assert_eq!(project(&states, now).interrupted_count, 6);
    }

    #[test]
    fn interrupted_ready_and_dispatch_respect_prior_epoch_send_evidence() {
        let now = Instant::now();
        let head = UnreadyUsageLimitTurn {
            thread_id: "old-receipt-thread".into(),
            turn_id: "stopped-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                ready_interrupted_turns: vec![head.clone()],
                complete: true,
                ..Default::default()
            }),
            now,
        );
        let clicked = ready_interrupted_resume_heads(&states, now).pop().unwrap();
        for (status, base, blocker) in [
            (
                OwnerContinuationStatus::Submitted,
                "stopped-turn",
                "already_submitted",
            ),
            (
                OwnerContinuationStatus::Uncertain,
                "stopped-turn",
                "submission_uncertain",
            ),
            (
                OwnerContinuationStatus::Committing,
                "other-turn",
                "owner_busy",
            ),
        ] {
            states
                .get_mut(&head.thread_id)
                .unwrap()
                .continuations
                .insert(
                    "prior".into(),
                    ContinuationTransaction {
                        intent: ContinuationIntent::OwnerContinue,
                        operation_id: "prior".into(),
                        action_epoch: "prior-epoch".into(),
                        base_turn_id: base.into(),
                        status,
                        accepted_turn_id: None,
                        budget_reconciled: false,
                        superseded_auto_recovery_id: None,
                    },
                );
            let projection = states.usage_limit_resume_count_at(now);
            assert_eq!(projection.interrupted_count, 1);
            assert!(projection.interrupted_heads.is_empty());
            assert!(ready_interrupted_resume_heads(&states, now).is_empty());
            assert_eq!(
                interrupted_epoch(&states, &clicked, now).unwrap_err().1,
                blocker
            );
        }
        let prior = states
            .get_mut(&head.thread_id)
            .unwrap()
            .continuations
            .get_mut("prior")
            .unwrap();
        prior.base_turn_id = head.turn_id;
        prior.status = OwnerContinuationStatus::Refused;
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .interrupted_heads
                .len(),
            1
        );
        assert!(interrupted_epoch(&states, &clicked, now).is_ok());
    }

    #[test]
    fn attached_recovery_attempts_report_existing_outcomes_distinctly() {
        assert_eq!(
            attached_attempt(OwnerContinuationStatus::Submitted),
            (UsageLimitResumeOutcome::Skipped, "already_submitted")
        );
        assert_eq!(
            attached_attempt(OwnerContinuationStatus::Refused),
            (UsageLimitResumeOutcome::Skipped, "already_settled")
        );
    }

    #[test]
    fn interrupted_dispatch_snapshot_includes_every_current_ready_head() {
        let now = Instant::now();
        let ready = UnreadyUsageLimitTurn {
            thread_id: "dispatch-ready-thread".into(),
            turn_id: "dispatch-ready-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis() - 1000,
        };
        let passive = UnreadyUsageLimitTurn {
            thread_id: "dispatch-passive-thread".into(),
            turn_id: "dispatch-passive-turn".into(),
            model: None,
            read_at_ms: ready.read_at_ms,
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![
                    ready.clone(),
                    passive.clone(),
                    UnreadyUsageLimitTurn {
                        read_at_ms: ready.read_at_ms + 20,
                        ..ready.clone()
                    },
                ],
                ready_interrupted_turns: vec![ready.clone()],
                ..Default::default()
            }),
            now,
        );

        let heads = ready_interrupted_resume_heads(&states, now);
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].thread_id, ready.thread_id);
        assert_eq!(heads[0].turn_id, ready.turn_id);
        assert_eq!(heads[0].read_at_ms, ready.read_at_ms);
        let mut earlier_click = heads[0].clone();
        earlier_click.read_at_ms -= 1;
        states.get_mut(&ready.thread_id).unwrap().last_action_at_ms = earlier_click.read_at_ms;
        assert_eq!(
            interrupted_epoch(&states, &earlier_click, now).unwrap_err(),
            (UsageLimitResumeOutcome::Skipped, "turn_changed")
        );
        assert!(interrupted_epoch(&states, &heads[0], now).is_ok());
    }

    #[test]
    fn partial_current_heads_withdraw_only_contradicted_cached_recovery() {
        use crate::codex_desktop::NativeUsageLimitPeerHead;

        let now = Instant::now();
        let now_ms = 60_000;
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
        let usage_limit = |thread_id: &str, observed_at_ms| ObservedUsageLimitTurn {
            thread_id: thread_id.into(),
            turn_id: "old-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms,
        };
        let mut states = RecoveryStates::default();
        merge_native_usage_limit_candidates_at(
            &mut states.threads,
            NativeUsageLimitSnapshot {
                candidates: vec![
                    usage_limit("replaced", 59_000),
                    usage_limit("expired-head", 20_000),
                ],
                ready_interrupted_turns: vec![
                    receipt("blocked", "old-turn", 59_000),
                    receipt("unlisted", "old-turn", 59_000),
                ],
                loadable_usage_limit_turns: vec![
                    NativeLoadableRecoveryTurn::from_turn_for_test(receipt(
                        "cold-replaced",
                        "old-turn",
                        59_000,
                    )),
                    NativeLoadableRecoveryTurn::from_turn_for_test(receipt(
                        "matching", "old-turn", 59_000,
                    )),
                    NativeLoadableRecoveryTurn::from_turn_for_test(receipt(
                        "older-head",
                        "old-turn",
                        59_000,
                    )),
                ],
                ..Default::default()
            },
            now,
            now_ms,
        );
        let counts = states.usage_limit_resume_count_at(now).bulk_recovery;
        assert_eq!((counts.ready_count, counts.loadable_count), (4, 3));

        merge_native_usage_limit_candidates_at(
            &mut states.threads,
            NativeUsageLimitSnapshot {
                current_thread_heads: vec![
                    head("replaced", "new-turn", 59_100, false),
                    head("expired-head", "new-turn", 29_999, false),
                    head("blocked", "old-turn", 59_000, true),
                    head("cold-replaced", "new-turn", 59_100, false),
                    head("matching", "old-turn", 59_100, false),
                    head("older-head", "new-turn", 58_999, true),
                ],
                scan_in_progress: true,
                ..Default::default()
            },
            now,
            now_ms,
        );
        let counts = states.usage_limit_resume_count_at(now).bulk_recovery;
        assert_eq!((counts.ready_count, counts.loadable_count), (2, 2));
        let tickets = ribbon_recovery_tickets(&states, now);
        for thread in ["expired-head", "unlisted", "matching", "older-head"] {
            assert!(tickets[thread].eligible, "{thread}");
        }
    }

    #[test]
    fn partial_passive_scan_preserves_but_never_extends_verified_interrupted_head() {
        let now = Instant::now();
        let head = UnreadyUsageLimitTurn {
            thread_id: "stable-ready-thread".into(),
            turn_id: "stable-ready-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis() - 1000,
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![head.clone()],
                ready_interrupted_turns: vec![head.clone()],
                ..Default::default()
            }),
            now,
        );
        let passive = UnreadyUsageLimitTurn {
            read_at_ms: head.read_at_ms + 1,
            ..head.clone()
        };
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![passive.clone()],
                scan_in_progress: true,
                ..Default::default()
            }),
            now + Duration::from_millis(1),
        );

        let state = states.get(&head.thread_id).expect("head state");
        assert!(state.manual_recovery.as_ref().is_some_and(|manual| {
            manual.readiness == ManualRecoveryReadiness::Ready
                && manual.turn.turn_id == head.turn_id
        }));
        let heads = ready_interrupted_resume_heads(&states, now + Duration::from_millis(1));
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].turn_id, head.turn_id);
        assert_eq!(heads[0].read_at_ms, head.read_at_ms);
        assert_eq!(
            interrupted_epoch(
                &states,
                &heads[0],
                now + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL
            )
            .unwrap_err(),
            (UsageLimitResumeOutcome::Deferred, "observation_expired")
        );
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![passive.clone()],
                complete: true,
                ..Default::default()
            }),
            now,
        );
        assert_eq!(
            interrupted_epoch(&states, &heads[0], now).unwrap_err(),
            (UsageLimitResumeOutcome::Deferred, "thread_not_loaded")
        );
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                ready_interrupted_turns: vec![passive.clone()],
                complete: true,
                ..Default::default()
            }),
            now,
        );
        assert!(interrupted_epoch(&states, &heads[0], now).is_ok());
        let mut stale = heads[0].clone();
        stale.turn_id = "previous-turn".into();
        assert_eq!(
            interrupted_epoch(&states, &stale, now).unwrap_err(),
            (UsageLimitResumeOutcome::Skipped, "turn_changed")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ribbon_waits_for_all_pages_before_resolving_the_clicked_batch() {
        let states = std::cell::RefCell::new(RecoveryStates::default());
        let now = Instant::now();
        let read_at_ms = chrono::Utc::now().timestamp_millis() - 10;
        let mut pages = [2, 4, 6].into_iter();
        let mut clicked = HashMap::new();
        let started = tokio::time::Instant::now();
        refresh_ribbon_inventory(
            || {
                let count = pages.next().expect("no rescan after completion");
                let mut states = states.borrow_mut();
                states.apply_native_usage_limit_snapshot_at(
                    Some(NativeUsageLimitSnapshot {
                        ready_interrupted_turns: (0..count)
                            .map(|i| UnreadyUsageLimitTurn {
                                thread_id: format!("page-thread-{i}"),
                                turn_id: format!("page-turn-{i}"),
                                model: None,
                                read_at_ms,
                            })
                            .collect(),
                        scan_in_progress: count < 6,
                        complete: count == 6,
                        ..Default::default()
                    }),
                    now,
                );
                if count == 2 {
                    clicked = ribbon_recovery_tickets(&states, now);
                }
                std::future::ready(Ok(()))
            },
            || {
                states
                    .borrow()
                    .current_native_usage_limit_scan(now)
                    .map(|scan| scan.scan_in_progress)
            },
        )
        .await
        .unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert_eq!(clicked.len(), 2);
        refresh_ribbon_tickets(&mut clicked, &states.borrow(), now);
        assert_eq!(clicked.len(), 6);
        assert!(clicked
            .values()
            .all(|ticket| ticket.resolve(&states.borrow(), now).is_ok()));
    }

    #[tokio::test(start_paused = true)]
    async fn ribbon_scan_deadline_is_shared_and_distinct_from_desktop_loss() {
        use crate::codex_guardian::NativeUsageRefreshError::{ObserverUnavailable, ScanTimedOut};
        let mut reads = 0;
        let started = tokio::time::Instant::now();
        let error = refresh_ribbon_inventory(
            || {
                reads += 1;
                std::future::ready(Ok(()))
            },
            || Some(true),
        )
        .await
        .unwrap_err();
        assert_eq!(error, ScanTimedOut);
        assert_eq!(started.elapsed(), NATIVE_USAGE_LIMIT_CONFIRMATION_TTL);
        assert!(reads <= 61);
        let report = deferred_refresh("usage-limit", 6, error);
        assert_eq!(report.deferred, 6);
        assert_eq!(report.blockers["scan_in_progress"], 6);
        assert_eq!(report.desktop_unavailable + report.submitted, 0);
        assert_eq!(
            refresh_ribbon_inventory(|| std::future::ready(Ok(())), || None).await,
            Err(ObserverUnavailable)
        );
    }

    #[test]
    fn bulk_recovery_deduplicates_mixed_receipts_and_saved_threads() {
        let now = Instant::now();
        let read_at_ms = chrono::Utc::now().timestamp_millis() - 100;
        let head = |id| UnreadyUsageLimitTurn {
            thread_id: saved_head(id, id + 10).thread_id.to_string(),
            turn_id: saved_head(id, id + 10).turn_id.to_string(),
            model: None,
            read_at_ms,
        };
        let loaded_usage = head(1);
        let cold_usage = head(2);
        let loaded_interruption = head(3);
        let cold_interruption = head(4);
        let detected_interruption = head(5);
        let unrelated = head(6);
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                candidates: vec![ObservedUsageLimitTurn {
                    thread_id: loaded_usage.thread_id.clone(),
                    turn_id: loaded_usage.turn_id.clone(),
                    observed_at_ms: read_at_ms,
                    model: Some("gpt-test".into()),
                    model_provider: None,
                }],
                ready_interrupted_turns: vec![loaded_interruption.clone()],
                interrupted_turns: vec![cold_interruption.clone(), detected_interruption.clone()],
                loadable_interrupted_turns: [loaded_interruption.clone(), cold_interruption]
                    .into_iter()
                    .map(NativeLoadableRecoveryTurn::from_turn_for_test)
                    .collect(),
                loadable_usage_limit_turns: [loaded_usage.clone(), cold_usage.clone()]
                    .into_iter()
                    .map(NativeLoadableRecoveryTurn::from_turn_for_test)
                    .collect(),
                unloaded_failure_turns: vec![unrelated.clone()],
                complete: true,
                ..Default::default()
            }),
            now,
        );
        let counts = states
            .usage_limit_resume_count_at(now)
            .with_saved_interrupted_heads(
                [
                    saved_head(1, 21),
                    saved_head(2, 22),
                    saved_head(3, 23),
                    saved_head(7, 27),
                    saved_head(7, 27),
                ],
                false,
                [saved_head(1, 21), saved_head(2, 22)],
            );
        assert_eq!(counts.count, 1);
        assert_eq!(counts.saved_interrupted_unconfirmed_count, 0);
        let inventory = counts.inventory_summary();
        assert_eq!(
            (inventory.detected, inventory.ready, inventory.loadable),
            (6, 2, 2)
        );
        assert_eq!(
            serde_json::to_value(&counts).unwrap()["bulkRecovery"],
            serde_json::json!({ "detectedCount": 6, "loadableCount": 2, "readyCount": 2 })
        );
        let mut tickets = ribbon_recovery_tickets(&states, now);
        refresh_ribbon_tickets(&mut tickets, &states, now);
        assert_eq!(tickets.len(), 4);
        assert!(!tickets.contains_key(&unrelated.thread_id));
        assert!(matches!(
            tickets[&loaded_usage.thread_id].resolve(&states, now),
            Ok(RibbonRecoverySource::UsageLimit(_))
        ));
        assert!(matches!(
            tickets[&loaded_interruption.thread_id].resolve(&states, now),
            Ok(RibbonRecoverySource::Manual(manual))
                if manual.readiness == ManualRecoveryReadiness::Ready
        ));
        assert!(matches!(
            tickets[&cold_usage.thread_id].resolve(&states, now),
            Ok(RibbonRecoverySource::Manual(manual))
                if manual.kind == ManualRecoveryKind::UsageLimit
        ));
        assert!(!tickets.contains_key(&detected_interruption.thread_id));
    }

    #[test]
    fn bulk_recovery_preserves_clicked_turn_and_action_across_the_refreshed_sweep() {
        let now = Instant::now();
        let original = UnreadyUsageLimitTurn {
            thread_id: "bulk-replacement-thread".into(),
            turn_id: "bulk-original-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis() - 100,
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                loadable_usage_limit_turns: vec![NativeLoadableRecoveryTurn::from_turn_for_test(
                    original.clone(),
                )],
                ..Default::default()
            }),
            now,
        );
        let mut clicked = ribbon_recovery_tickets(&states, now);
        let replacement = UnreadyUsageLimitTurn {
            turn_id: "bulk-replacement-turn".into(),
            read_at_ms: original.read_at_ms + 1,
            ..original.clone()
        };
        let discovered = UnreadyUsageLimitTurn {
            thread_id: "bulk-discovered-thread".into(),
            ..replacement.clone()
        };
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                loadable_usage_limit_turns: [replacement, discovered.clone()]
                    .into_iter()
                    .map(NativeLoadableRecoveryTurn::from_turn_for_test)
                    .collect(),
                ..Default::default()
            }),
            now,
        );
        refresh_ribbon_tickets(&mut clicked, &states, now);
        assert_eq!(clicked.len(), 2);
        assert_eq!(
            clicked[&original.thread_id].resolve(&states, now).err(),
            Some((UsageLimitResumeOutcome::Skipped, "turn_changed"))
        );
        assert!(clicked[&discovered.thread_id].resolve(&states, now).is_ok());
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                conflicting_thread_ids: vec![discovered.thread_id.clone()],
                ..Default::default()
            }),
            now,
        );
        assert_eq!(
            clicked[&discovered.thread_id].resolve(&states, now).err(),
            Some((UsageLimitResumeOutcome::Skipped, "binding_changed"))
        );
        advance_action_epoch(states.get_mut(&discovered.thread_id).unwrap());
        assert_eq!(
            clicked[&discovered.thread_id].resolve(&states, now).err(),
            Some((UsageLimitResumeOutcome::Skipped, "turn_changed"))
        );
        let report = deferred_refresh(
            "bulk recovery",
            clicked.len(),
            crate::codex_guardian::NativeUsageRefreshError::DesktopNotLinked,
        );
        assert_eq!(report.candidate_count, 2);
        assert_eq!(report.deferred, report.candidate_count);
        assert_eq!(report.desktop_unavailable, report.candidate_count);
        assert_eq!(report.submitted + report.skipped + report.uncertain, 0);
    }

    #[test]
    fn bulk_recovery_adds_a_newly_ready_thread_only_for_its_original_head() {
        let now = Instant::now();
        let read_at_ms = chrono::Utc::now().timestamp_millis() - 100;
        let stopped = |thread_id: &str| UnreadyUsageLimitTurn {
            thread_id: thread_id.into(),
            turn_id: "stopped-turn".into(),
            model: None,
            read_at_ms,
        };
        let unchanged = stopped("unchanged");
        let replaced = stopped("replaced");
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![unchanged.clone(), replaced.clone()],
                ..Default::default()
            }),
            now,
        );
        let mut clicked = ribbon_recovery_tickets(&states, now);
        assert!(clicked.values().all(|ticket| !ticket.eligible));

        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                ready_interrupted_turns: vec![
                    unchanged.clone(),
                    UnreadyUsageLimitTurn {
                        turn_id: "new-interruption".into(),
                        read_at_ms: read_at_ms + 1,
                        ..replaced
                    },
                ],
                ..Default::default()
            }),
            now,
        );
        refresh_ribbon_tickets(&mut clicked, &states, now);
        assert_eq!(clicked.len(), 1);
        assert!(clicked[&unchanged.thread_id].resolve(&states, now).is_ok());
    }

    #[test]
    fn bulk_dispatch_uses_fresh_load_receipts_for_newly_eligible_heads() {
        let now = Instant::now();
        let head = UnreadyUsageLimitTurn {
            thread_id: "newly-loadable-thread".into(),
            turn_id: "stopped-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis() - 100,
        };
        let mut states = RecoveryStates::default();
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                interrupted_turns: vec![head.clone()],
                ..Default::default()
            }),
            now,
        );
        let mut clicked = ribbon_recovery_tickets(&states, now);
        let receipt = UnreadyUsageLimitTurn {
            read_at_ms: head.read_at_ms + 1,
            ..head.clone()
        };
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                loadable_interrupted_turns: vec![NativeLoadableRecoveryTurn::from_turn_for_test(
                    receipt.clone(),
                )],
                complete: true,
                ..Default::default()
            }),
            now,
        );
        refresh_ribbon_tickets(&mut clicked, &states, now);
        let ticket = &clicked[&head.thread_id];
        assert!(matches!(
            &ticket.binding,
            RibbonRecoveryBinding::Manual { head: original, .. } if original == &head
        ));
        assert!(matches!(
            ticket.dispatch_binding(&states, now),
            Ok(RibbonRecoveryBinding::Manual {
                head: verified, readiness: ManualRecoveryReadiness::Loadable, ..
            }) if verified == receipt
        ));

        let clicked_while_cold = ribbon_recovery_tickets(&states, now);
        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                ready_interrupted_turns: vec![UnreadyUsageLimitTurn {
                    read_at_ms: receipt.read_at_ms + 1,
                    ..receipt.clone()
                }],
                complete: true,
                ..Default::default()
            }),
            now,
        );
        assert!(matches!(
            clicked_while_cold[&head.thread_id].dispatch_binding(&states, now),
            Ok(RibbonRecoveryBinding::Manual {
                head: original, readiness: ManualRecoveryReadiness::Loadable, ..
            }) if original == receipt
        ));
    }

    #[test]
    fn loadable_batch_keeps_the_clicked_receipts_fresh_across_inventory_refreshes() {
        let now = Instant::now();
        let read_at_ms = 100_000;
        let receipts: Vec<_> = (0..11)
            .map(|index| UnreadyUsageLimitTurn {
                thread_id: format!("saved-thread-{index}"),
                turn_id: format!("stopped-turn-{index}"),
                model: None,
                read_at_ms,
            })
            .collect();
        let publish = |states: &mut RecoveryStates, elapsed_ms| {
            merge_native_usage_limit_candidates_at(
                states,
                NativeUsageLimitSnapshot {
                    loadable_interrupted_turns: receipts
                        .iter()
                        .cloned()
                        .map(|turn| NativeLoadableRecoveryTurn {
                            turn,
                            verified_at_ms: read_at_ms + elapsed_ms,
                        })
                        .collect(),
                    complete: true,
                    ..Default::default()
                },
                now + Duration::from_millis(elapsed_ms as u64),
                read_at_ms + elapsed_ms,
            );
        };
        let mut states = RecoveryStates::default();
        publish(&mut states, 0);
        let mut clicked = ribbon_recovery_tickets(&states, now);
        for elapsed_ms in [25_000, 50_000, 75_000] {
            publish(&mut states, elapsed_ms);
        }
        let dispatch_at = now + Duration::from_secs(76);
        refresh_ribbon_tickets(&mut clicked, &states, dispatch_at);

        assert_eq!(
            states
                .usage_limit_resume_count_at(dispatch_at)
                .bulk_recovery
                .loadable_count,
            11
        );
        assert_eq!(clicked.len(), 11);
        for receipt in &receipts {
            assert!(matches!(
                clicked[&receipt.thread_id].dispatch_binding(&states, dispatch_at),
                Ok(RibbonRecoveryBinding::Manual {
                    head, readiness: ManualRecoveryReadiness::Loadable, ..
                }) if head == *receipt
            ));
        }
        assert_eq!(
            states
                .usage_limit_resume_count_at(now + Duration::from_secs(106))
                .bulk_recovery
                .loadable_count,
            0
        );
    }

    #[test]
    fn unloaded_failure_receipts_are_passive_and_expire_during_partial_scans() {
        let now = Instant::now();
        let receipt = UnreadyUsageLimitTurn {
            thread_id: "unloaded-failure-thread".into(),
            turn_id: "unloaded-failure-turn".into(),
            model: None,
            read_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let observed = || NativeUsageLimitSnapshot {
            unloaded_failure_turns: vec![receipt.clone(), receipt.clone()],
            scan_in_progress: true,
            ..Default::default()
        };
        let mut states = RecoveryStates::default();
        assert!(!states.apply_native_usage_limit_snapshot_at(Some(observed()), now));
        let projection = states.usage_limit_resume_count_at(now);
        assert_eq!(projection.unloaded_failure_count, 1);
        assert_eq!(projection.interrupted_count, 0);
        assert_eq!(projection.count, 0);
        assert_eq!(projection.scan_state, "partial");
        assert!(eligible_usage_limit_candidate_at(&states[&receipt.thread_id], now).is_none());
        assert!(ledger_from_states(&states).turns.is_empty());

        states.apply_native_usage_limit_snapshot_at(
            Some(NativeUsageLimitSnapshot {
                scan_in_progress: true,
                ..Default::default()
            }),
            now + Duration::from_secs(1),
        );
        assert_eq!(
            states
                .usage_limit_resume_count_at(now + Duration::from_secs(1))
                .unloaded_failure_count,
            1
        );
        assert_eq!(
            states
                .usage_limit_resume_count_at(now + Duration::from_secs(31))
                .unloaded_failure_count,
            0
        );

        states.apply_native_usage_limit_snapshot_at(None, now);
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .unloaded_failure_count,
            0
        );
        states.apply_native_usage_limit_snapshot_at(Some(observed()), now);
        let state = states.get_mut(&receipt.thread_id).unwrap();
        advance_action_epoch(state);
        state.last_action_at_ms = receipt.read_at_ms;
        states.apply_native_usage_limit_snapshot_at(Some(observed()), now);
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .unloaded_failure_count,
            0
        );
        states.clear_native_usage_limit_snapshot();
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .unloaded_failure_count,
            0
        );
    }

    #[test]
    fn same_turn_loaded_failure_outranks_unloaded_guidance_and_silent_stop_outranks_both() {
        let now = Instant::now();
        let receipt = UnreadyUsageLimitTurn {
            thread_id: "overlap-thread".into(),
            turn_id: "overlap-turn".into(),
            model: None,
            read_at_ms: 1000,
        };
        let ready = ObservedUsageLimitTurn {
            thread_id: receipt.thread_id.clone(),
            turn_id: receipt.turn_id.clone(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 999,
        };
        let mut states = RecoveryStates::default();
        for (interrupted_turns, expected_runnable, expected_interrupted) in
            [(vec![], 1, 0), (vec![receipt.clone()], 0, 1)]
        {
            merge_native_usage_limit_candidates_at(
                &mut states,
                NativeUsageLimitSnapshot {
                    candidates: vec![ready.clone()],
                    unloaded_failure_turns: vec![receipt.clone()],
                    interrupted_turns,
                    ..Default::default()
                },
                now,
                1000,
            );
            let count = states.usage_limit_resume_count_at(now);
            assert_eq!(count.count, expected_runnable);
            assert_eq!(count.interrupted_count, expected_interrupted);
            assert_eq!(count.unloaded_failure_count, 0);
        }

        let mut states = RecoveryStates::default();
        for (snapshot, elapsed_ms, expected_runnable, expected_unloaded) in [
            (
                NativeUsageLimitSnapshot {
                    candidates: vec![ready],
                    ..Default::default()
                },
                0,
                1,
                0,
            ),
            (
                NativeUsageLimitSnapshot {
                    unloaded_failure_turns: vec![receipt.clone()],
                    ..Default::default()
                },
                0,
                1,
                0,
            ),
            (
                NativeUsageLimitSnapshot {
                    unloaded_failure_turns: vec![UnreadyUsageLimitTurn {
                        read_at_ms: receipt.read_at_ms + 1,
                        ..receipt
                    }],
                    ..Default::default()
                },
                1,
                0,
                1,
            ),
        ] {
            let at = now + Duration::from_millis(elapsed_ms);
            merge_native_usage_limit_candidates_at(
                &mut states,
                snapshot,
                at,
                1000 + elapsed_ms as i64,
            );
            let count = states.usage_limit_resume_count_at(at);
            assert_eq!(count.count, expected_runnable);
            assert_eq!(count.unloaded_failure_count, expected_unloaded);
        }
    }

    #[test]
    fn unloaded_failure_guidance_yields_to_a_fresh_head_or_conflicting_observation() {
        let now = Instant::now();
        let unloaded = UnreadyUsageLimitTurn {
            thread_id: "conflicting-unloaded-thread".into(),
            turn_id: "unloaded-head".into(),
            model: None,
            read_at_ms: 1000,
        };
        let ready = ObservedUsageLimitTurn {
            thread_id: unloaded.thread_id.clone(),
            turn_id: "new-head".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 1001,
        };
        let mut states = RecoveryStates::default();
        for conflicting in [
            NativeUsageLimitSnapshot {
                candidates: vec![ready.clone()],
                unloaded_failure_turns: vec![unloaded.clone()],
                ..Default::default()
            },
            NativeUsageLimitSnapshot {
                unloaded_failure_turns: vec![unloaded.clone()],
                unready_turns: vec![unloaded.clone()],
                ..Default::default()
            },
            NativeUsageLimitSnapshot {
                unloaded_failure_turns: vec![unloaded.clone()],
                conflicting_thread_ids: vec![unloaded.thread_id.clone()],
                ..Default::default()
            },
        ] {
            merge_native_usage_limit_candidates_at(&mut states, conflicting, now, 1001);
            let count = states.usage_limit_resume_count_at(now);
            assert_eq!(count.unloaded_failure_count, 0);
            assert_eq!(count.count, 0);
        }

        merge_native_usage_limit_candidates_at(
            &mut states,
            NativeUsageLimitSnapshot {
                unloaded_failure_turns: vec![unloaded.clone()],
                ..Default::default()
            },
            now,
            1001,
        );
        assert_eq!(
            states
                .usage_limit_resume_count_at(now)
                .unloaded_failure_count,
            1
        );
        merge_native_usage_limit_candidates_at(
            &mut states,
            NativeUsageLimitSnapshot {
                candidates: vec![ready],
                ..Default::default()
            },
            now,
            1001,
        );
        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.unloaded_failure_count, 0);
        assert_eq!(count.count, 1);
    }

    #[test]
    fn interrupted_receipt_expires_from_the_renderer_read_even_if_rescanned() {
        let mut states = RecoveryStates::default();
        let now = Instant::now();
        let read_at_ms = 1_000;
        let received_at_ms = read_at_ms + 29_000;
        let receipt = UnreadyUsageLimitTurn {
            thread_id: "delayed-interruption-thread".into(),
            turn_id: "delayed-interruption-turn".into(),
            model: None,
            read_at_ms,
        };
        let snapshot = || NativeUsageLimitSnapshot {
            interrupted_turns: vec![receipt.clone()],
            ..Default::default()
        };
        merge_native_usage_limit_candidates_at(&mut states, snapshot(), now, received_at_ms);
        assert_eq!(states.usage_limit_resume_count_at(now).interrupted_count, 1);

        let partial = now + Duration::from_millis(500);
        merge_native_usage_limit_candidates_at(
            &mut states,
            snapshot(),
            partial,
            received_at_ms + 500,
        );
        assert_eq!(
            states
                .usage_limit_resume_count_at(partial)
                .interrupted_count,
            1
        );

        let expired = now + Duration::from_millis(1_001);
        assert_eq!(
            states
                .usage_limit_resume_count_at(expired)
                .interrupted_count,
            0
        );
        merge_native_usage_limit_candidates_at(
            &mut states,
            snapshot(),
            expired,
            received_at_ms + 1_001,
        );
        assert!(!states.contains_key(&receipt.thread_id));
        assert_eq!(
            states
                .usage_limit_resume_count_at(expired)
                .interrupted_count,
            0
        );
    }

    #[test]
    fn incomplete_scan_withholds_exact_unready_turns_until_they_are_ready_again() {
        let native = ObservedUsageLimitTurn {
            thread_id: "native-unready-thread".into(),
            turn_id: "failed-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 200,
        };
        let proxy = ObservedUsageLimitTurn {
            thread_id: "proxy-unready-thread".into(),
            ..native.clone()
        };
        let unrelated = ObservedUsageLimitTurn {
            thread_id: "unrelated-thread".into(),
            ..native.clone()
        };
        let mut states = RecoveryStates::default();
        states
            .entry(proxy.thread_id.clone())
            .or_default()
            .usage_limit = Some(UsageLimitCandidate {
            turn: proxy.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        let seed = NativeUsageLimitSnapshot {
            candidates: vec![native.clone(), unrelated.clone()],
            main_chat_proxy_turns: vec![proxy.clone()],
            complete: true,
            ..Default::default()
        };
        states.apply_native_usage_limit_snapshot(Some(seed));
        assert_eq!(states.usage_limit_resume_count().count, 3);

        let unready = |turn: &ObservedUsageLimitTurn, read_at_ms| UnreadyUsageLimitTurn {
            thread_id: turn.thread_id.clone(),
            turn_id: turn.turn_id.clone(),
            model: None,
            read_at_ms,
        };
        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            unready_turns: vec![
                unready(&native, 199),
                UnreadyUsageLimitTurn {
                    turn_id: "older-turn".into(),
                    ..unready(&proxy, 201)
                },
            ],
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 3);

        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            // A positive peer cannot override a current same-turn blocker.
            candidates: vec![native.clone()],
            main_chat_proxy_turns: vec![proxy.clone()],
            unready_turns: vec![unready(&native, 201), unready(&proxy, 201)],
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert!(eligible_usage_limit_candidate(&states[&unrelated.thread_id]).is_some());
        assert!(!states.contains_key(&native.thread_id));
        assert!(eligible_usage_limit_candidate(&states[&proxy.thread_id]).is_none());
        assert_eq!(states.proxy_recovery_scan_turns().len(), 1);

        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            candidates: vec![native],
            main_chat_proxy_turns: vec![proxy],
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 3);
    }

    #[test]
    fn exact_proxy_peer_veto_is_temporary_and_ignores_other_ticket_epochs() {
        let failed = ObservedUsageLimitTurn {
            thread_id: "disputed-thread".into(),
            turn_id: "failed-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 200,
        };
        let unrelated = ObservedUsageLimitTurn {
            thread_id: "unrelated-thread".into(),
            ..failed.clone()
        };
        let mut states = RecoveryStates::default();
        for turn in [&failed, &unrelated] {
            states
                .entry(turn.thread_id.clone())
                .or_default()
                .usage_limit = Some(UsageLimitCandidate {
                turn: turn.clone(),
                proxy_observed_at: Some(Instant::now()),
                native_evidence: NativeUsageLimitEvidence::Absent,
            });
        }
        let exact = ProxyUsageLimitTurn {
            thread_id: failed.thread_id.clone(),
            turn_id: failed.turn_id.clone(),
            observed_at_ms: failed.observed_at_ms,
        };
        let confirm = |blocked_proxy_turns| NativeUsageLimitSnapshot {
            main_chat_proxy_turns: vec![failed.clone(), unrelated.clone()],
            blocked_proxy_turns,
            ..Default::default()
        };
        assert!(!states.apply_native_usage_limit_snapshot(Some(confirm(vec![
            ProxyUsageLimitTurn {
                observed_at_ms: exact.observed_at_ms - 1,
                ..exact.clone()
            },
            ProxyUsageLimitTurn {
                turn_id: "previous-turn".into(),
                ..exact.clone()
            },
        ]))));
        assert_eq!(states.usage_limit_resume_count().count, 2);

        assert!(!states.apply_native_usage_limit_snapshot(Some(confirm(vec![exact.clone()]))));
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert!(eligible_usage_limit_candidate(&states[&failed.thread_id]).is_none());
        assert!(eligible_usage_limit_candidate(&states[&unrelated.thread_id]).is_some());
        assert!(states
            .proxy_recovery_scan_turns()
            .iter()
            .any(|scan| scan.turn == exact));

        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot::default()));
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert!(!states.apply_native_usage_limit_snapshot(Some(confirm(vec![]))));
        assert_eq!(states.usage_limit_resume_count().count, 2);
    }

    #[test]
    fn delayed_blocker_cannot_veto_a_newer_same_turn_confirmation() {
        let mut states = RecoveryStates::default();
        let turn = ObservedUsageLimitTurn {
            thread_id: "reconfirmed-thread".into(),
            turn_id: "failed-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 200,
        };
        let reconfirmed = ObservedUsageLimitTurn {
            observed_at_ms: 300,
            ..turn.clone()
        };
        for confirmation in [turn.clone(), reconfirmed] {
            states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                candidates: vec![confirmation],
                ..Default::default()
            }));
        }
        let blocker = |read_at_ms| NativeUsageLimitSnapshot {
            unready_turns: vec![UnreadyUsageLimitTurn {
                thread_id: turn.thread_id.clone(),
                turn_id: turn.turn_id.clone(),
                model: None,
                read_at_ms,
            }],
            ..Default::default()
        };

        states.apply_native_usage_limit_snapshot(Some(blocker(250)));
        assert_eq!(states.usage_limit_resume_count().count, 1);

        states.apply_native_usage_limit_snapshot(Some(blocker(301)));
        assert_eq!(states.usage_limit_resume_count().count, 0);
    }

    #[test]
    fn native_usage_limit_merge_preserves_known_providers_and_blocks_disagreement() {
        let without_provider: ObservedUsageLimitTurn = serde_json::from_value(serde_json::json!({
            "threadId": "provider-merge-thread",
            "turnId": "failed-turn",
            "model": "gpt-test",
            "observedAtMs": 100
        }))
        .unwrap();
        let with_provider: ObservedUsageLimitTurn = serde_json::from_value(serde_json::json!({
            "threadId": "provider-merge-thread",
            "turnId": "failed-turn",
            "model": "gpt-test",
            "modelProvider": "openai",
            "observedAtMs": 200
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&with_provider).unwrap()["modelProvider"],
            "openai"
        );
        let other_provider = ObservedUsageLimitTurn {
            model_provider: Some("other-provider".into()),
            ..with_provider.clone()
        };
        for mut turns in [
            vec![without_provider.clone(), with_provider.clone()],
            vec![with_provider.clone(), without_provider.clone()],
        ] {
            let mut states = RecoveryStates::default();
            states.replace_native_usage_limit_snapshot(turns.clone(), Vec::new(), true);
            let merged = &eligible_usage_limit_candidate(&states[without_provider.thread_id()])
                .unwrap()
                .turn;
            assert_eq!(merged.model_provider.as_deref(), Some("openai"));
            assert_eq!(merged.observed_at_ms, 100);

            turns.push(other_provider.clone());
            turns.push(without_provider.clone());
            states.replace_native_usage_limit_snapshot(turns, Vec::new(), false);
            assert_eq!(states.usage_limit_resume_count().count, 0);
        }
    }

    #[test]
    fn native_usage_limit_merge_blocks_proxy_confirmations_from_different_providers() {
        let ticket = ObservedUsageLimitTurn {
            thread_id: "provider-proxy-merge-thread".into(),
            turn_id: "failed-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        let confirmed = ObservedUsageLimitTurn {
            model_provider: Some("openai".into()),
            ..ticket.clone()
        };
        let conflict = ObservedUsageLimitTurn {
            model_provider: Some("other-provider".into()),
            ..ticket.clone()
        };
        let publish = |states: &mut RecoveryStates, candidates, main_chat_proxy_turns| {
            states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                candidates,
                main_chat_proxy_turns,
                complete: false,
                ..Default::default()
            }));
        };
        let mut states = RecoveryStates::default();
        states
            .entry(ticket.thread_id.clone())
            .or_default()
            .usage_limit = Some(UsageLimitCandidate {
            turn: ticket.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        publish(
            &mut states,
            vec![confirmed.clone()],
            vec![ticket.clone(), confirmed.clone()],
        );
        assert_eq!(states.usage_limit_resume_count().count, 1);
        publish(&mut states, vec![confirmed.clone()], vec![conflict.clone()]);
        assert_eq!(states.usage_limit_resume_count().count, 0);
        publish(&mut states, Vec::new(), vec![confirmed.clone()]);
        assert_eq!(states.usage_limit_resume_count().count, 1);
        publish(&mut states, Vec::new(), vec![ticket, confirmed, conflict]);
        assert_eq!(states.usage_limit_resume_count().count, 0);
    }

    #[test]
    fn native_usage_limit_snapshots_accept_null_models_and_preserve_known_bindings() {
        let native: ObservedUsageLimitTurn = serde_json::from_value(serde_json::json!({
            "threadId": "native-null-model-thread",
            "turnId": "native-null-model-turn",
            "model": null,
            "observedAtMs": 100
        }))
        .unwrap();
        let known = ObservedUsageLimitTurn {
            model: Some("gpt-test".into()),
            observed_at_ms: 200,
            ..native.clone()
        };
        let mut states = RecoveryStates::default();
        let thread_id = native.thread_id.clone();
        states.replace_native_usage_limit_snapshot(
            vec![native.clone(), native.clone()],
            Vec::new(),
            true,
        );
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert_eq!(
            eligible_usage_limit_candidate(&states[&thread_id])
                .unwrap()
                .turn,
            native
        );

        for turns in [
            vec![native.clone(), known.clone()],
            vec![known.clone(), native.clone()],
        ] {
            states.replace_native_usage_limit_snapshot(turns, Vec::new(), true);
            assert_eq!(states.usage_limit_resume_count().count, 1);
            assert_eq!(
                eligible_usage_limit_candidate(&states[&thread_id])
                    .unwrap()
                    .turn,
                known
            );
            states.replace_native_usage_limit_snapshot(vec![native.clone()], Vec::new(), true);
            assert_eq!(
                eligible_usage_limit_candidate(&states[&thread_id])
                    .unwrap()
                    .turn,
                native
            );
        }

        let conflict = ObservedUsageLimitTurn {
            model: Some("other-model".into()),
            ..known.clone()
        };
        states.replace_native_usage_limit_snapshot(
            vec![known.clone(), native.clone(), conflict, native.clone()],
            Vec::new(),
            true,
        );
        assert_eq!(states.usage_limit_resume_count().count, 0);

        let observed_at = Instant::now();
        let now = observed_at + RECOVERY_STATE_TTL + Duration::from_secs(1);
        // The proxy binding keeps its model even when only the native source
        // can still confirm the failed turn.
        let state = states.entry(thread_id.clone()).or_default();
        state.updated_at = now;
        state.usage_limit = Some(UsageLimitCandidate {
            turn: known.clone(),
            proxy_observed_at: Some(observed_at),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        states.replace_native_usage_limit_snapshot_at(vec![native.clone()], Vec::new(), true, now);
        assert_eq!(states.usage_limit_resume_count_at(now).count, 1);
        let candidate = eligible_usage_limit_candidate_at(&states[&thread_id], now).unwrap();
        assert_eq!(candidate.turn, known);
        assert!(candidate.proxy_observed_at.is_some());
        assert_eq!(
            candidate.continuation_observation(),
            (native.observed_at_ms, CodexRibbonEvidence::NativeUsageLimit)
        );
        let pending = candidate.clone();

        let reobserved = ObservedUsageLimitTurn {
            observed_at_ms: native.observed_at_ms + 1,
            ..native
        };
        states.replace_native_usage_limit_snapshot_at(
            vec![reobserved.clone()],
            Vec::new(),
            true,
            now,
        );
        let state = &states[&thread_id];
        let candidate = eligible_usage_limit_candidate_at(state, now).unwrap();
        assert_eq!(
            candidate.continuation_observation(),
            (
                reobserved.observed_at_ms,
                CodexRibbonEvidence::NativeUsageLimit
            )
        );
        assert!(!usage_limit_candidate_is_current_at(state, &pending, now));
    }

    #[test]
    fn conflicting_native_models_block_proxy_resume_until_bindings_agree() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "proxy-native-conflict".into(),
            turn_id: "same-turn".into(),
            model: Some("proxy-model".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        let conflicting = ObservedUsageLimitTurn {
            model: Some("other-model".into()),
            observed_at_ms: 200,
            ..turn.clone()
        };
        let mut states = RecoveryStates::default();
        let proxy = UsageLimitCandidate {
            turn: turn.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        };
        states
            .entry(turn.thread_id.clone())
            .or_default()
            .usage_limit = Some(proxy.clone());
        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            main_chat_proxy_turns: vec![turn.clone()],
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert_eq!(
            proxy.continuation_observation(),
            (
                turn.observed_at_ms,
                CodexRibbonEvidence::ProxyWithNativeModel
            )
        );

        // A separate window may agree while another reports a conflicting
        // model. Neither a conflicting row nor conflicting windows can resume.
        for rows in [
            vec![conflicting.clone()],
            vec![turn.clone(), conflicting.clone()],
            vec![conflicting],
        ] {
            states.replace_native_usage_limit_snapshot(rows, Vec::new(), true);
            assert_eq!(states.usage_limit_resume_count().count, 0);
            assert!(!usage_limit_candidate_is_current(
                &states[&turn.thread_id],
                &proxy
            ));
        }

        states.replace_native_usage_limit_snapshot(vec![turn.clone()], Vec::new(), true);
        let candidate = eligible_usage_limit_candidate(&states[&turn.thread_id]).unwrap();
        assert_eq!(candidate.turn, turn);
        assert_eq!(
            candidate.continuation_observation(),
            (turn.observed_at_ms, CodexRibbonEvidence::NativeUsageLimit)
        );
    }

    #[test]
    fn usage_limit_count_preserves_completeness_when_candidates_change() {
        let mut states = RecoveryStates::default();
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount::default()
        );
        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), true);
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 0);
        assert!(count.complete);

        let turn = ObservedUsageLimitTurn {
            thread_id: "native-count-thread".into(),
            turn_id: "native-count-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 100,
        };
        states.replace_native_usage_limit_snapshot(
            vec![turn.clone(), turn.clone()],
            Vec::new(),
            true,
        );
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(count.complete);

        let thread_id = turn.thread_id.clone();
        let confirmed_candidate = eligible_usage_limit_candidate(&states[&thread_id]).unwrap();
        let confirmed_observation = confirmed_candidate.continuation_observation();
        let confirmed_evidence = confirmed_candidate.native_evidence.clone();

        // Temporary unavailability invalidates scan coverage, not exact turn evidence.
        states.apply_native_usage_limit_scan_failure(
            NativeUsageRefreshError::ObserverUnavailable,
            Instant::now(),
        );
        assert_eq!(
            serde_json::to_value(states.usage_limit_resume_count()).unwrap(),
            serde_json::json!({
                "count": 1,
                "bulkRecovery": {"detectedCount": 1, "loadableCount": 0, "readyCount": 1},
                "interruptedCount": 0,
                "unloadedFailureCount": 0,
                "proxyFailureCount": 0,
                "complete": false,
                "scanState": "unverified",
                "scanError": "observerUnavailable",
            })
        );
        assert_eq!(
            eligible_usage_limit_candidate(&states[&thread_id])
                .unwrap()
                .native_evidence,
            confirmed_evidence
        );

        states.replace_native_usage_limit_snapshot(vec![turn.clone()], Vec::new(), false);
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());
        assert_eq!(
            eligible_usage_limit_candidate(&states[&thread_id])
                .unwrap()
                .continuation_observation(),
            confirmed_observation
        );

        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), false);
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());
        assert!(states.threads.contains_key(&thread_id));
        assert_eq!(
            eligible_usage_limit_candidate(&states[&thread_id])
                .unwrap()
                .continuation_observation(),
            confirmed_observation
        );

        // A new action invalidates the last confirmed candidate between scans.
        states.replace_native_usage_limit_snapshot(vec![turn], Vec::new(), false);
        advance_action_epoch(states.get_mut(&thread_id).unwrap());
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 0);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());

        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), true);
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 0);
        assert!(count.complete);
    }

    #[test]
    fn usage_limit_count_serializes_current_scan_state_and_verification_time() {
        let mut states = RecoveryStates::default();
        let before_publish_ms = chrono::Utc::now().timestamp_millis();
        for (complete, scan_in_progress, scan_state) in [
            (true, false, "complete"),
            (false, true, "partial"),
            (false, false, "incomplete"),
        ] {
            states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                complete,
                scan_in_progress,
                ..Default::default()
            }));
            let count = states.usage_limit_resume_count();
            let verified_at_ms = count.scan_verified_at_ms.unwrap();
            assert!(verified_at_ms >= before_publish_ms);
            assert_eq!(
                serde_json::to_value(count).unwrap(),
                serde_json::json!({
                    "count": 0,
                    "bulkRecovery": {"detectedCount": 0, "loadableCount": 0, "readyCount": 0},
                    "interruptedCount": 0,
                    "unloadedFailureCount": 0,
                    "proxyFailureCount": 0,
                    "complete": complete,
                    "scanState": scan_state,
                    "scanVerifiedAtMs": verified_at_ms,
                })
            );

            let verified_at = states.native_usage_limit_scan.as_ref().unwrap().observed_at;
            assert_eq!(
                states
                    .usage_limit_resume_count_at(verified_at + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL)
                    .scan_state,
                scan_state
            );
            let expired_at =
                verified_at + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL + Duration::from_secs(1);
            assert_eq!(
                states.usage_limit_resume_count_at(expired_at),
                UsageLimitResumeCount::default()
            );
        }

        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), true);
        states.apply_native_usage_limit_snapshot(None);
        assert_eq!(
            serde_json::to_value(states.usage_limit_resume_count()).unwrap(),
            serde_json::json!({
                "count": 0,
                "bulkRecovery": {"detectedCount": 0, "loadableCount": 0, "readyCount": 0},
                "interruptedCount": 0,
                "unloadedFailureCount": 0,
                "proxyFailureCount": 0,
                "complete": false,
                "scanState": "unverified",
            })
        );
    }

    #[test]
    fn usage_limit_count_expires_a_connection_error_without_a_success_receipt() {
        let mut states = RecoveryStates::default();
        let now = Instant::now();
        let error = NativeUsageRefreshError::DesktopNotLinked;
        states.apply_native_usage_limit_scan_failure(error, now);

        let expires_at = now + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL;
        let current = states.usage_limit_resume_count_at(expires_at);
        assert_eq!(current.scan_error, Some(error));
        assert!(current.scan_verified_at_ms.is_none());
        assert!(states.current_native_usage_limit_scan(expires_at).is_none());
        assert_eq!(
            states.usage_limit_resume_count_at(expires_at + Duration::from_millis(1)),
            UsageLimitResumeCount::default(),
        );
    }

    #[test]
    fn usage_limit_count_distinguishes_active_incomplete_and_unverified_scans() {
        let mut states = RecoveryStates::default();
        // No verified snapshot has been published at all.
        assert_eq!(states.usage_limit_resume_count().scan_state, "unverified");

        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            scan_in_progress: true,
            ..Default::default()
        }));
        let partial = states.usage_limit_resume_count();
        assert_eq!(partial.scan_state, "partial");
        assert!(!partial.complete);
        assert!(partial.scan_verified_at_ms.is_some());

        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), false);
        let incomplete = states.usage_limit_resume_count();
        assert_eq!(incomplete.scan_state, "incomplete");
        assert!(!incomplete.complete);
        assert!(incomplete.scan_verified_at_ms.is_some());

        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), true);
        assert_eq!(states.usage_limit_resume_count().scan_state, "complete");

        // An observer that could not read the renderer withdraws its receipt
        // rather than claiming a scan is still running.
        states.apply_native_usage_limit_snapshot(None);
        let unverified = states.usage_limit_resume_count();
        assert_eq!(unverified.scan_state, "unverified");
        assert!(!unverified.complete);
        assert!(unverified.scan_verified_at_ms.is_none());

        // So does a receipt that outlived its confirmation window.
        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), true);
        let verified_at = states.native_usage_limit_scan.as_ref().unwrap().observed_at;
        let expired_at = verified_at + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL + Duration::from_secs(1);
        assert_eq!(
            states.usage_limit_resume_count_at(expired_at).scan_state,
            "unverified"
        );
    }

    #[test]
    fn a_model_less_proxy_ticket_requires_exact_main_chat_confirmation_and_keeps_its_identity() {
        let ticket = ObservedUsageLimitTurn {
            thread_id: "model-less-admission-thread".into(),
            turn_id: "model-less-admission-turn".into(),
            model: None,
            model_provider: None,
            observed_at_ms: 100,
        };
        let confirmed = ObservedUsageLimitTurn {
            model: Some("model-a".into()),
            ..ticket.clone()
        };
        let conflicting = ObservedUsageLimitTurn {
            model: Some("model-b".into()),
            ..ticket.clone()
        };
        let mut states = RecoveryStates::default();
        states
            .entry(ticket.thread_id.clone())
            .or_default()
            .usage_limit = Some(UsageLimitCandidate {
            turn: ticket.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        let publish = |states: &mut RecoveryStates, candidates, main_chat_proxy_turns| {
            states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                candidates,
                main_chat_proxy_turns,
                complete: true,
                ..Default::default()
            }));
        };
        for native in [ticket.clone(), confirmed.clone()] {
            publish(&mut states, vec![native], Vec::new());
            assert_eq!(states.usage_limit_resume_count().count, 0);
        }
        let newer_native = ObservedUsageLimitTurn {
            observed_at_ms: 101,
            ..confirmed.clone()
        };
        publish(&mut states, vec![newer_native], vec![confirmed.clone()]);
        let candidate = eligible_usage_limit_candidate(&states[&ticket.thread_id])
            .unwrap()
            .clone();
        assert_eq!(candidate.turn, ticket);
        assert_eq!(candidate.expected_model(), Some("model-a"));
        assert_eq!(
            candidate.continuation_observation(),
            (100, CodexRibbonEvidence::ProxyWithNativeModel)
        );
        assert!(usage_limit_candidate_is_current(
            &states[&ticket.thread_id],
            &candidate
        ));
        publish(&mut states, Vec::new(), vec![conflicting.clone()]);
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert!(!usage_limit_candidate_is_current(
            &states[&ticket.thread_id],
            &candidate
        ));
        publish(
            &mut states,
            Vec::new(),
            vec![confirmed.clone(), conflicting.clone()],
        );
        assert_eq!(states.usage_limit_resume_count().count, 0);
        publish(&mut states, vec![conflicting], vec![confirmed]);
        assert_eq!(states.usage_limit_resume_count().count, 0);
        assert_eq!(
            states[&ticket.thread_id].usage_limit.as_ref().unwrap().turn,
            ticket
        );
    }

    #[test]
    fn passive_proxy_displacement_is_durable_once() {
        let ticket = ObservedUsageLimitTurn {
            thread_id: "displaced-durable-thread".into(),
            turn_id: "displaced-durable-turn".into(),
            model: None,
            model_provider: None,
            observed_at_ms: 100,
        };
        let now = Instant::now();
        let mut states = RecoveryStates::default();
        let state = states.entry(ticket.thread_id.clone()).or_default();
        state.usage_limit = Some(UsageLimitCandidate {
            turn: ticket.clone(),
            proxy_observed_at: Some(now),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        mark_terminal_failure(state, now);
        let snapshot = || {
            Some(NativeUsageLimitSnapshot {
                stale_proxy_turns: vec![ProxyUsageLimitTurn {
                    thread_id: ticket.thread_id.clone(),
                    turn_id: ticket.turn_id.clone(),
                    observed_at_ms: ticket.observed_at_ms,
                }],
                ..Default::default()
            })
        };
        assert_eq!(
            ledger_from_states_at(&states.threads, now, 200).turns.len(),
            1
        );
        assert!(states.apply_native_usage_limit_snapshot(snapshot()));
        assert!(ledger_from_states_at(&states.threads, now, 200)
            .turns
            .is_empty());
        assert!(!states.apply_native_usage_limit_snapshot(snapshot()));
    }

    #[test]
    fn proxy_recovery_scan_serializes_only_a_safe_canonical_request_model() {
        let long_model = "x".repeat(257);
        for (model, request_model) in [
            (
                Some("~route/model:variant+1"),
                Some("~route/model:variant+1"),
            ),
            (None, None),
            (Some("UNKNOWN"), None),
            (Some("not a model id"), None),
            (Some("https://example.invalid"), None),
            (Some("~SK-redacted"), None),
            (Some(long_model.as_str()), None),
        ] {
            let mut states = RecoveryStates::default();
            states.entry("exact-thread".into()).or_default().usage_limit =
                Some(UsageLimitCandidate {
                    turn: ObservedUsageLimitTurn {
                        thread_id: "exact-thread".into(),
                        turn_id: "failed-turn".into(),
                        observed_at_ms: 100,
                        model: model.map(str::to_owned),
                        model_provider: None,
                    },
                    proxy_observed_at: Some(Instant::now()),
                    native_evidence: NativeUsageLimitEvidence::Absent,
                });
            let mut expected = serde_json::json!({
                "threadId": "exact-thread", "turnId": "failed-turn", "observedAtMs": 100,
            });
            if let Some(request_model) = request_model {
                expected["requestModel"] = serde_json::json!(request_model);
            }
            assert_eq!(
                serde_json::to_value(states.proxy_recovery_scan_turns()).unwrap(),
                serde_json::json!([expected]),
            );
            assert_eq!(states.usage_limit_resume_count().count, 0);
        }
    }

    #[test]
    fn proxy_usage_limit_requires_an_exact_current_main_chat_confirmation() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "proxy-count-thread".into(),
            turn_id: "proxy-count-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 200,
        };
        let observed_at = Instant::now();
        let mut states = RecoveryStates::default();
        let state = states.entry(turn.thread_id.clone()).or_default();
        state.usage_limit = Some(UsageLimitCandidate {
            turn: turn.clone(),
            proxy_observed_at: Some(observed_at),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount::default()
        );
        assert_eq!(states.proxy_recovery_scan_turns().len(), 1);

        let publish = |states: &mut RecoveryStates, confirmation, now| {
            states.apply_native_usage_limit_snapshot_at(
                Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![confirmation],
                    complete: true,
                    ..Default::default()
                }),
                now,
            );
        };
        for mismatched in [
            ObservedUsageLimitTurn {
                thread_id: "another-thread".into(),
                ..turn.clone()
            },
            ObservedUsageLimitTurn {
                turn_id: "another-turn".into(),
                ..turn.clone()
            },
            ObservedUsageLimitTurn {
                observed_at_ms: 199,
                ..turn.clone()
            },
            ObservedUsageLimitTurn {
                model: Some("another-model".into()),
                ..turn.clone()
            },
        ] {
            publish(&mut states, mismatched, observed_at);
            assert_eq!(states.usage_limit_resume_count().count, 0);
        }
        publish(&mut states, turn.clone(), observed_at);
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(count.complete);
        let candidate = eligible_usage_limit_candidate(&states[&turn.thread_id]).unwrap();
        assert_eq!(
            candidate.continuation_observation(),
            (
                turn.observed_at_ms,
                CodexRibbonEvidence::ProxyWithRequestModel
            )
        );

        states.apply_native_usage_limit_snapshot(None);
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount {
                count: 1,
                bulk_recovery: BulkRecoveryCount {
                    detected_count: 1,
                    ready_count: 1,
                    ..Default::default()
                },
                detected_thread_ids: HashSet::from([turn.thread_id.clone()]),
                ..Default::default()
            }
        );

        states.clear_native_usage_limit_snapshot();
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount::default()
        );
        assert_eq!(states.proxy_recovery_scan_turns().len(), 1);

        publish(&mut states, turn.clone(), observed_at);
        let state = states.get_mut(&turn.thread_id).unwrap();
        state.usage_limit.as_mut().unwrap().native_evidence =
            NativeUsageLimitEvidence::ConfirmedProxyMainChat {
                model: turn.model.clone().unwrap(),
                confirmed_at: observed_at,
            };
        let native_expired_at =
            observed_at + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL + Duration::from_secs(1);
        assert!(eligible_usage_limit_candidate_at(state, native_expired_at).is_none());
        assert_eq!(
            states.proxy_recovery_scan_turns_at(native_expired_at).len(),
            1
        );

        let proxy_expired_at = observed_at + RECOVERY_STATE_TTL + Duration::from_secs(1);
        states.get_mut(&turn.thread_id).unwrap().updated_at = proxy_expired_at;
        publish(&mut states, turn.clone(), proxy_expired_at);
        assert_eq!(
            states.usage_limit_resume_count_at(proxy_expired_at).count,
            0
        );
        assert!(states
            .proxy_recovery_scan_turns_at(proxy_expired_at)
            .is_empty());

        states.clear_native_usage_limit_snapshot();
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount::default()
        );
    }

    fn record_manual_proxy_failure_fixture(
        states: &mut RecoveryStates,
        thread_id: &str,
        observed_at_ms: i64,
        now: Instant,
    ) {
        let mut tracked = exact_usage_limit_context(thread_id, 0);
        tracked.observed_at_ms = observed_at_ms;
        let state = states.entry(thread_id.to_string()).or_default();
        state.phase = RecoveryPhase::ActiveRequest;
        state.last_action_at_ms = observed_at_ms;
        state.tracked = Some(tracked.clone());
        state.tracked_epoch = Some(state.action_epoch.clone());
        state.usage_limit = UsageLimitCandidate::from_active_proxy_turn(state, &tracked, now);
        assert!(state.usage_limit.is_some());
        mark_terminal_failure(state, now);
    }

    #[test]
    fn proxy_failure_handoff_ranks_current_canonical_chats_without_making_them_sendable() {
        let now = Instant::now();
        let older = "01932270-8f3a-71c0-8170-0f66f90ca499";
        let latest = "01932270-8f3a-71c0-8170-0f66f90ca400";
        let mut states = RecoveryStates::default();
        record_manual_proxy_failure_fixture(&mut states, older, 100, now);
        record_manual_proxy_failure_fixture(&mut states, latest, 200, now);
        record_manual_proxy_failure_fixture(&mut states, "not-a-uuid", 300, now);

        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.proxy_failure_count, 2);
        assert_eq!(count.count, 0);
        assert_eq!(serde_json::to_value(count).unwrap()["proxyFailureCount"], 2);
        assert_eq!(
            states.latest_manual_proxy_failure_url_at(now),
            Some(format!("codex://threads/{latest}"))
        );

        advance_action_epoch(states.get_mut(latest).unwrap());
        assert_eq!(
            states.usage_limit_resume_count_at(now).proxy_failure_count,
            1
        );
        assert_eq!(
            states.latest_manual_proxy_failure_url_at(now),
            Some(format!("codex://threads/{older}"))
        );
        let expired = now + RECOVERY_STATE_TTL + Duration::from_millis(1);
        assert_eq!(
            states
                .usage_limit_resume_count_at(expired)
                .proxy_failure_count,
            0
        );
        assert!(states.latest_manual_proxy_failure_url_at(expired).is_none());
    }

    #[test]
    fn proxy_failure_handoff_accepts_only_canonical_local_uuid_path_segments() {
        let canonical = "01932270-8f3a-71c0-8170-0f66f90ca499";
        assert!(canonical_local_uuid(canonical).is_some());
        for invalid in [
            "01932270-8F3A-71C0-8170-0F66F90CA499",
            "019322708f3a71c081700f66f90ca499",
            "00000000-0000-0000-0000-000000000000",
            "{01932270-8f3a-71c0-8170-0f66f90ca499}",
            "01932270-8f3a-71c0-8170-0f66f90ca499?prompt=x",
            "01932270-8f3a-71c0-8170-0f66f90ca499%2fnew",
            "01932270-8f3a-71c0-8170-0f66f90ca499#fragment",
            "../new",
            "codex://threads/new",
        ] {
            assert!(canonical_local_uuid(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn proxy_failure_handoff_yields_to_live_native_scan_and_independent_confirmation() {
        let now = Instant::now();
        let thread_id = "01932270-8f3a-71c0-8170-0f66f90ca499";
        let mut states = RecoveryStates::default();
        record_manual_proxy_failure_fixture(&mut states, thread_id, 100, now);
        states.replace_native_usage_limit_snapshot_at(Vec::new(), Vec::new(), false, now);
        assert_eq!(
            states.usage_limit_resume_count_at(now).proxy_failure_count,
            0
        );
        assert!(states.latest_manual_proxy_failure_url_at(now).is_none());

        let after_scan_expiry =
            now + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL + Duration::from_millis(1);
        assert_eq!(
            states
                .usage_limit_resume_count_at(after_scan_expiry)
                .proxy_failure_count,
            1
        );

        let turn = states[thread_id].usage_limit.as_ref().unwrap().turn.clone();
        states.replace_native_usage_limit_snapshot_at(vec![turn], Vec::new(), true, now);
        states.apply_native_usage_limit_snapshot_at(None, now);
        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.scan_state, "unverified");
        assert_eq!(count.count, 1);
        assert_eq!(count.proxy_failure_count, 0);
        assert!(states.latest_manual_proxy_failure_url_at(now).is_none());
    }

    #[test]
    fn proxy_failure_handoff_respects_action_and_submission_vetoes() {
        let now = Instant::now();
        let thread_id = "01932270-8f3a-71c0-8170-0f66f90ca499";
        let mut states = RecoveryStates::default();
        record_manual_proxy_failure_fixture(&mut states, thread_id, 100, now);
        let state = states.get_mut(thread_id).unwrap();
        // Tracking can advance the action clock after capturing the request.
        state.last_action_at_ms = 101;
        assert!(state.manual_proxy_failure_at(now).is_some());
        state.tracked_epoch = Some("previous-epoch".to_string());
        state.last_action_at_ms = 100;
        assert!(state.manual_proxy_failure_at(now).is_none());
        state.tracked_epoch = Some(state.action_epoch.clone());

        for phase in [
            RecoveryPhase::ActiveRequest,
            RecoveryPhase::ToolStepComplete,
            RecoveryPhase::ReservedRecovery,
            RecoveryPhase::CommittingRecovery,
            RecoveryPhase::AwaitingContinuation,
        ] {
            state.phase = phase;
            assert!(state.manual_proxy_failure_at(now).is_none(), "{phase:?}");
        }
        state.phase = RecoveryPhase::TerminalFailure;
        let candidate = state.usage_limit.as_mut().unwrap();
        let turn_id = candidate.turn.turn_id.clone();
        candidate.native_evidence = NativeUsageLimitEvidence::Conflicting;
        assert!(state.manual_proxy_failure_at(now).is_none());
        state.usage_limit.as_mut().unwrap().native_evidence = NativeUsageLimitEvidence::Displaced;
        assert!(state.manual_proxy_failure_at(now).is_none());
        state.usage_limit.as_mut().unwrap().native_evidence = NativeUsageLimitEvidence::Absent;

        for status in [
            OwnerContinuationStatus::Reserved,
            OwnerContinuationStatus::Committing,
            OwnerContinuationStatus::Submitted,
            OwnerContinuationStatus::Uncertain,
        ] {
            state.continuations.insert(
                "action".into(),
                ContinuationTransaction {
                    intent: ContinuationIntent::OwnerContinue,
                    operation_id: "action".into(),
                    action_epoch: "older-epoch".into(),
                    base_turn_id: turn_id.clone(),
                    status,
                    accepted_turn_id: None,
                    budget_reconciled: false,
                    superseded_auto_recovery_id: None,
                },
            );
            assert!(state.manual_proxy_failure_at(now).is_none(), "{status:?}");
        }
        state.continuations.get_mut("action").unwrap().status = OwnerContinuationStatus::Refused;
        assert!(state.manual_proxy_failure_at(now).is_some());
    }

    #[test]
    fn usage_limit_count_does_not_revive_vetoed_proxy_turn_on_quiet_scans() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "vetoed-proxy-thread".into(),
            turn_id: "failed-proxy-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 200,
        };
        let mut states = RecoveryStates::default();
        states
            .entry(turn.thread_id.clone())
            .or_default()
            .usage_limit = Some(UsageLimitCandidate {
            turn: turn.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        });
        states.replace_native_usage_limit_snapshot(vec![turn.clone()], Vec::new(), true);
        assert_eq!(states.usage_limit_resume_count().count, 1);
        let candidate = eligible_usage_limit_candidate(&states[&turn.thread_id])
            .unwrap()
            .clone();

        states.replace_native_usage_limit_snapshot(Vec::new(), vec![turn.thread_id.clone()], false);
        assert_eq!(states.usage_limit_resume_count().count, 0);

        states.replace_native_usage_limit_snapshot(Vec::new(), Vec::new(), true);
        assert_eq!(states.usage_limit_resume_count().count, 0);
        assert!(!usage_limit_candidate_is_current(
            &states[&turn.thread_id],
            &candidate
        ));

        states.clear_native_usage_limit_snapshot();
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount::default()
        );

        states.replace_native_usage_limit_snapshot(vec![turn.clone()], Vec::new(), true);
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert!(usage_limit_candidate_is_current(
            &states[&turn.thread_id],
            &candidate
        ));
    }

    #[test]
    fn usage_limit_count_vetoes_only_the_exact_proxy_observation() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "proxy-observation-thread".into(),
            turn_id: "proxy-observation-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 200,
        };
        let mut states = RecoveryStates::default();
        let proxy = UsageLimitCandidate {
            turn: turn.clone(),
            proxy_observed_at: Some(Instant::now()),
            native_evidence: NativeUsageLimitEvidence::Absent,
        };
        states
            .entry(turn.thread_id.clone())
            .or_default()
            .usage_limit = Some(proxy.clone());
        let mut unrelated = proxy.clone();
        unrelated.turn.thread_id = "unrelated-proxy-thread".into();
        let unrelated_turn = unrelated.turn.clone();
        let unrelated_state = states.entry(unrelated.turn.thread_id.clone()).or_default();
        unrelated_state.usage_limit = Some(unrelated);
        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            main_chat_proxy_turns: vec![turn.clone(), unrelated_turn.clone()],
            ..Default::default()
        }));
        let mut watched: Vec<_> = states
            .proxy_recovery_scan_turns()
            .into_iter()
            .map(|ticket| ticket.turn)
            .collect();
        watched.sort_by(|left, right| left.thread_id.cmp(&right.thread_id));
        assert_eq!(watched.len(), 2);
        let observed = watched.remove(0);
        assert_eq!(observed.thread_id, turn.thread_id);

        for stale in [
            ProxyUsageLimitTurn {
                turn_id: "older-turn".into(),
                ..observed.clone()
            },
            ProxyUsageLimitTurn {
                observed_at_ms: 100,
                ..observed.clone()
            },
        ] {
            states.apply_native_usage_limit_snapshot(Some(
                crate::codex_desktop::NativeUsageLimitSnapshot {
                    stale_proxy_turns: vec![stale],
                    ..Default::default()
                },
            ));
            assert_eq!(states.usage_limit_resume_count().count, 2);
        }

        states.apply_native_usage_limit_snapshot(Some(
            crate::codex_desktop::NativeUsageLimitSnapshot {
                candidates: vec![turn.clone()],
                main_chat_proxy_turns: vec![turn.clone(), unrelated_turn.clone()],
                stale_proxy_turns: vec![observed],
                complete: true,
                ..Default::default()
            },
        ));
        assert_eq!(states.usage_limit_resume_count().count, 1);
        assert!(!usage_limit_candidate_is_current(
            &states[&turn.thread_id],
            &proxy
        ));

        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            main_chat_proxy_turns: vec![unrelated_turn.clone()],
            complete: true,
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 1);
        for complete in [false, true] {
            // The window that disproved this failure can disappear while an
            // older renderer continues to report it.
            states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                candidates: vec![turn.clone()],
                main_chat_proxy_turns: vec![turn.clone(), unrelated_turn.clone()],
                complete,
                ..Default::default()
            }));
            assert_eq!(states.usage_limit_resume_count().count, 1);
            assert!(!usage_limit_candidate_is_current(
                &states[&turn.thread_id],
                &proxy
            ));
        }
        let replacement = ObservedUsageLimitTurn {
            turn_id: "replacement-failed-turn".into(),
            observed_at_ms: 300,
            ..turn
        };
        states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
            candidates: vec![replacement.clone()],
            main_chat_proxy_turns: vec![unrelated_turn],
            complete: true,
            ..Default::default()
        }));
        assert_eq!(states.usage_limit_resume_count().count, 2);
        assert_eq!(
            eligible_usage_limit_candidate(&states[&replacement.thread_id])
                .unwrap()
                .turn,
            replacement
        );
    }

    #[test]
    fn stale_native_confirmations_do_not_keep_the_count_actionable() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "native-stale-thread".into(),
            turn_id: "native-stale-turn".into(),
            model: None,
            model_provider: None,
            observed_at_ms: 300,
        };
        let mut states = RecoveryStates::default();
        states.replace_native_usage_limit_snapshot(vec![turn.clone()], Vec::new(), true);

        let stale_at = Instant::now();
        let now = stale_at + NATIVE_USAGE_LIMIT_CONFIRMATION_TTL + Duration::from_secs(1);
        states.native_usage_limit_scan.as_mut().unwrap().observed_at = stale_at;
        let candidate = states
            .get_mut(&turn.thread_id)
            .unwrap()
            .usage_limit
            .as_mut()
            .unwrap();
        candidate.native_evidence = NativeUsageLimitEvidence::Confirmed {
            observed_at_ms: turn.observed_at_ms,
            confirmed_at: stale_at,
        };
        let previous_confirmation = candidate.clone();

        assert_eq!(
            states.usage_limit_resume_count_at(now),
            UsageLimitResumeCount::default()
        );
        assert!(!usage_limit_candidate_is_current_at(
            &states[&turn.thread_id],
            &previous_confirmation,
            now
        ));

        states.replace_native_usage_limit_snapshot_at(Vec::new(), Vec::new(), false, now);
        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.count, 0);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());

        states.replace_native_usage_limit_snapshot_at(vec![turn.clone()], Vec::new(), false, now);
        let count = states.usage_limit_resume_count_at(now);
        assert_eq!(count.count, 1);
        assert!(!count.complete);
        assert!(count.scan_verified_at_ms.is_some());
        assert!(usage_limit_candidate_is_current_at(
            &states[&turn.thread_id],
            &previous_confirmation,
            now
        ));
    }

    #[test]
    fn clearing_native_usage_limit_snapshot_removes_native_only_rows() {
        let turn = ObservedUsageLimitTurn {
            thread_id: "native-clear-thread".into(),
            turn_id: "native-clear-turn".into(),
            model: Some("gpt-test".into()),
            model_provider: None,
            observed_at_ms: 300,
        };
        let mut states = RecoveryStates::default();
        states.replace_native_usage_limit_snapshot(vec![turn], Vec::new(), true);
        let count = states.usage_limit_resume_count();
        assert_eq!(count.count, 1);
        assert!(count.complete);

        states.clear_native_usage_limit_snapshot();
        assert_eq!(
            states.usage_limit_resume_count(),
            UsageLimitResumeCount::default()
        );
        assert!(states.threads.is_empty());
    }

    #[test]
    fn distinct_native_failure_can_resume_in_the_same_proxy_epoch() {
        for outcome in [
            OwnerContinuationOutcome::Submitted {
                turn_id: "next-turn".into(),
            },
            OwnerContinuationOutcome::Uncertain,
        ] {
            let (epoch, prior) = owner_test_operation("repeat-native-usage-limit");
            let candidate = UsageLimitCandidate {
                turn: ObservedUsageLimitTurn {
                    thread_id: epoch.thread_id.clone(),
                    turn_id: "next-turn".into(),
                    model: Some("gpt-test".into()),
                    model_provider: None,
                    observed_at_ms: 100,
                },
                proxy_observed_at: None,
                native_evidence: NativeUsageLimitEvidence::Confirmed {
                    observed_at_ms: 100,
                    confirmed_at: Instant::now(),
                },
            };
            let set_candidate = |candidate: &UsageLimitCandidate| {
                recovery_states()
                    .lock()
                    .unwrap()
                    .get_mut(&epoch.thread_id)
                    .unwrap()
                    .usage_limit = Some(candidate.clone());
            };
            let is_eligible = || {
                eligible_usage_limit_candidate(&recovery_states().lock().unwrap()[&epoch.thread_id])
                    .is_some()
            };
            set_candidate(&candidate);
            assert!(
                !is_eligible(),
                "an in-flight reservation blocks another send"
            );
            assert!(authorize_owner_continuation_commit(&prior));
            assert!(!is_eligible(), "an in-flight commit blocks another send");
            let prior_receipt = finish_owner_continuation(&prior, outcome);

            let mut same_turn = candidate.clone();
            same_turn.turn.turn_id = "base-turn".into();
            set_candidate(&same_turn);
            assert!(
                !is_eligible(),
                "the original failed turn cannot be replayed"
            );
            let OwnerContinuationReservation::AttachOnly(receipt) = reserve_continuation(
                &epoch,
                &same_turn.turn.turn_id,
                &same_turn.operation_id(),
                Some(&same_turn),
            )
            .unwrap() else {
                panic!("the original failed turn must keep its receipt");
            };
            assert_eq!(receipt.operation_id, prior_receipt.operation_id);

            set_candidate(&candidate);
            assert!(is_eligible(), "a different observed failed turn can resume");
            assert!(matches!(
                reserve_continuation(
                    &epoch,
                    &candidate.turn.turn_id,
                    &candidate.operation_id(),
                    Some(&candidate),
                ),
                Ok(OwnerContinuationReservation::Reserved(_))
            ));
            cleanup_owner_test(&epoch);
        }
    }

    #[test]
    fn exact_admission_successor_can_resume_after_a_settled_owner_attempt() {
        for outcome in [
            OwnerContinuationOutcome::Submitted {
                turn_id: "next-turn".into(),
            },
            OwnerContinuationOutcome::Uncertain,
        ] {
            let (epoch, prior) = owner_test_operation("repeat-admission-failure");
            assert!(authorize_owner_continuation_commit(&prior));
            let prior_receipt = finish_owner_continuation(&prior, outcome);
            let thread_id = &epoch.thread_id;
            let observed_at_ms = chrono::Utc::now().timestamp_millis();
            observe_final_request_admission_failure(thread_id, "next-turn", observed_at_ms);

            // Use only this thread's state to test the actual count projection.
            let mut states = RecoveryStates::default();
            let state = recovery_states().lock().unwrap().remove(thread_id).unwrap();
            assert_eq!(state.action_epoch, epoch.action_epoch);
            assert_eq!(state.phase, RecoveryPhase::TerminalFailure);
            assert!(state.tracked.is_none());
            states.insert(thread_id.clone(), state);
            assert_eq!(states.usage_limit_resume_count().count, 0);

            let confirmation = ObservedUsageLimitTurn {
                thread_id: thread_id.clone(),
                turn_id: "next-turn".into(),
                model: Some("gpt-test".into()),
                model_provider: None,
                observed_at_ms,
            };
            let publish = |states: &mut RecoveryStates, turn| {
                states.apply_native_usage_limit_snapshot(Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![turn],
                    ..Default::default()
                }));
            };
            publish(
                &mut states,
                ObservedUsageLimitTurn {
                    observed_at_ms: observed_at_ms - 1,
                    ..confirmation.clone()
                },
            );
            assert_eq!(states.usage_limit_resume_count().count, 0);
            publish(&mut states, confirmation);
            assert_eq!(states.usage_limit_resume_count().count, 1);

            let mut state = states.remove(thread_id).unwrap();
            let candidate = eligible_usage_limit_candidate(&state).unwrap().clone();
            assert_eq!(candidate.expected_model(), Some("gpt-test"));
            let mut same_turn = candidate.clone();
            same_turn.turn.turn_id = "base-turn".into();
            state.usage_limit = Some(same_turn);
            assert!(eligible_usage_limit_candidate(&state).is_none());
            assert_eq!(
                state.continuations[&prior_receipt.operation_id].status,
                prior_receipt.status
            );
            state.usage_limit = Some(candidate.clone());
            recovery_states()
                .lock()
                .unwrap()
                .insert(thread_id.clone(), state);
            let reservation = reserve_continuation(
                &epoch,
                &candidate.turn.turn_id,
                &candidate.operation_id(),
                Some(&candidate),
            );
            cleanup_owner_test(&epoch);
            assert!(matches!(
                reservation,
                Ok(OwnerContinuationReservation::Reserved(_))
            ));
        }
    }

    fn owner_test_operation(label: &str) -> (OwnerContinuationEpoch, OwnerContinuationOperation) {
        let thread_id = format!("owner-{label}-{}", uuid::Uuid::new_v4());
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        let operation_id = format!("owner-operation-{thread_id}");
        let reservation = reserve_owner_continuation(&epoch, "base-turn", &operation_id).unwrap();
        let OwnerContinuationReservation::Reserved(operation) = reservation else {
            panic!("first owner operation must reserve");
        };
        (epoch, operation)
    }

    fn cleanup_owner_test(epoch: &OwnerContinuationEpoch) {
        recovery_states().lock().unwrap().remove(&epoch.thread_id);
    }

    #[test]
    fn invalid_owner_view_epoch_reads_are_bounded_without_retiring_mutation_evidence() {
        let started = Instant::now();
        let boundary = started + IDLE_OWNER_EPOCH_TTL;
        let expired = boundary + Duration::from_secs(1);
        let mut states = HashMap::new();
        for index in 0..MAX_IDLE_OWNER_EPOCHS {
            states.insert(
                format!("invalid-thread-{index}"),
                RecoveryState {
                    updated_at: if index == 0 { started } else { boundary },
                    ..RecoveryState::default()
                },
            );
        }
        assert!(!owner_epoch_capacity_allows(
            &mut states,
            "one-more-invalid",
            boundary
        ));
        assert!(owner_epoch_capacity_allows(
            &mut states,
            "invalid-thread-0",
            boundary
        ));
        assert!(owner_epoch_capacity_allows(
            &mut states,
            "one-more-invalid",
            expired
        ));
        assert!(!states.contains_key("invalid-thread-0"));
        assert_eq!(states.len(), MAX_IDLE_OWNER_EPOCHS - 1);
        let (epoch, operation) = owner_test_operation("bounded-evidence");
        assert!(authorize_owner_continuation_commit(&operation));
        finish_owner_continuation(&operation, OwnerContinuationOutcome::Uncertain);
        let retained = recovery_states()
            .lock()
            .unwrap()
            .remove(&epoch.thread_id)
            .unwrap();
        let after_recovery_ttl = retained.updated_at + RECOVERY_STATE_TTL + Duration::from_secs(1);
        states.insert(epoch.thread_id.clone(), retained);
        assert!(owner_epoch_capacity_allows(
            &mut states,
            "one-more-invalid",
            after_recovery_ttl
        ));
        assert_eq!(
            states[&epoch.thread_id].continuations[&operation.operation_id].status,
            OwnerContinuationStatus::Uncertain
        );
    }

    #[test]
    fn owner_epoch_is_process_local_and_invalidated_by_every_unproven_user_action() {
        let (epoch, operation) = owner_test_operation("epoch");
        assert!(owner_continuation_epoch_is_current(&epoch));
        assert!(owner_continuation_is_reserved(&operation));
        begin_turn(&epoch.thread_id, true);
        assert!(!owner_continuation_epoch_is_current(&epoch));
        assert!(!authorize_owner_continuation_commit(&operation));
        let fresh = capture_owner_continuation_epoch(&epoch.thread_id).unwrap();
        assert!(owner_continuation_epoch_is_current(&fresh));
        let mut other_process = fresh.clone();
        other_process.process_epoch = "another-process".into();
        assert!(!owner_continuation_epoch_is_current(&other_process));
        assert_eq!(
            reserve_owner_continuation(&other_process, "base-turn", "other-operation").unwrap_err(),
            OwnerContinuationError::InvalidBinding
        );
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_supersedes_only_uncommitted_auto_and_old_generation_cannot_reclaim() {
        let thread_id = format!("owner-supersede-{}", uuid::Uuid::new_v4());
        let automatic = context(&thread_id, 2);
        assert_eq!(reserve_recovery(&automatic), Some(1));
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        let OwnerContinuationReservation::Reserved(owner) = reserve_owner_continuation(
            &epoch,
            "base-turn",
            &format!("owner-operation-{thread_id}"),
        )
        .unwrap() else {
            panic!("owner must replace queued automatic reservation");
        };
        assert!(!recovery_is_active(&automatic));
        assert!(!authorize_reserved_recovery(&automatic));
        assert_eq!(finish_reserved_recovery(&automatic, true), 0);
        assert!(owner_continuation_is_reserved(&owner));
        finish_owner_continuation(&owner, OwnerContinuationOutcome::Refused);
        assert_eq!(
            reserve_recovery(&automatic),
            None,
            "cancelled auto generation cannot reclaim after owner refusal"
        );
        cleanup_owner_test(&epoch);

        let thread_id = format!("owner-no-committing-supersede-{}", uuid::Uuid::new_v4());
        let automatic = context(&thread_id, 2);
        assert_eq!(reserve_recovery(&automatic), Some(1));
        assert!(authorize_reserved_recovery(&automatic));
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        assert_eq!(
            reserve_owner_continuation(
                &epoch,
                "base-turn",
                &format!("owner-operation-{thread_id}")
            )
            .unwrap_err(),
            OwnerContinuationError::Busy
        );
        assert_eq!(finish_reserved_recovery(&automatic, true), 1);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_supersession_retains_spent_auto_cap_through_refusal_ttl_exit_and_restore() {
        let mut automatic = context(&format!("owner-spent-cap-{}", uuid::Uuid::new_v4()), 3);
        assert_eq!(reserve_recovery(&automatic), Some(1));
        assert!(authorize_reserved_recovery(&automatic));
        assert_eq!(finish_reserved_recovery(&automatic, true), 1);
        let tracking = observe_next_continuation(&mut automatic);
        assert_eq!(reserve_recovery(&automatic), Some(2));
        let epoch = capture_owner_continuation_epoch(&automatic.desktop_thread_id).unwrap();
        let operation_id = format!("owner-spent-cap-operation-{}", uuid::Uuid::new_v4());
        let OwnerContinuationReservation::Reserved(operation) =
            reserve_owner_continuation(&epoch, "base-turn", &operation_id).unwrap()
        else {
            panic!("owner must supersede only the queued second attempt");
        };
        assert!(!authorize_reserved_recovery(&automatic));
        {
            let states = recovery_states().lock().unwrap();
            let state = &states[&automatic.desktop_thread_id];
            assert_eq!(state.submitted, 1);
            assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
            assert_eq!(
                state.tracked.as_ref().unwrap().recovery_id,
                automatic.recovery_id
            );
            let ledger = ledger_from_states(&states);
            let turn = ledger
                .turns
                .iter()
                .find(|turn| turn.thread_id() == Some(automatic.desktop_thread_id.as_str()))
                .unwrap();
            assert_eq!(
                turn.submitted, 1,
                "owner preparation must not erase a spent automatic cap from persistence"
            );
            assert_eq!(turn.phase, RecoveryPhase::AwaitingContinuation);
        }
        let receipt = finish_owner_continuation(&operation, OwnerContinuationOutcome::Refused);
        assert!(!receipt.mutation_attempted);
        let state = recovery_states()
            .lock()
            .unwrap()
            .remove(&automatic.desktop_thread_id)
            .unwrap();
        let expired_at = state.updated_at + RECOVERY_STATE_TTL + Duration::from_secs(1);
        let states = HashMap::from([(automatic.desktop_thread_id.clone(), state)]);
        let mut ledger =
            ledger_from_states_at(&states, expired_at, chrono::Utc::now().timestamp_millis());
        assert_eq!(ledger.turns.len(), 1, "the retained owner evidence must also retain its conservative old-chain cap beyond auto TTL");
        assert_eq!(ledger.turns[0].submitted, 1);
        ledger.saved_at -= RECOVERY_STATE_TTL.as_secs() as i64 + 1;
        import_startup_recovery_evidence(&ledger);
        {
            let mut states = recovery_states().lock().unwrap();
            let state = states.get_mut(&automatic.desktop_thread_id).unwrap();
            assert_eq!(state.submitted, 1);
            assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
            assert!(retire_automatic_scheduling_for_exit(state));
            assert_eq!(
                state.submitted, 1,
                "graceful exit retires scheduling, not an unaccepted owner reset"
            );
            assert!(state.tracked.is_some());
        }
        assert_eq!(
            reserve_recovery(&automatic),
            None,
            "the superseded old generation remains revoked after restore"
        );
        begin_turn(&automatic.desktop_thread_id, true);
        automatic.recovery_id.push_str("-actual-manual-request");
        automatic.observed_at_ms += 1;
        let newer_tracking = track_turn(&automatic);
        assert_eq!(
            reserve_recovery(&automatic),
            Some(2),
            "an unproven manual continue must not get a third fresh automatic budget"
        );
        drop(newer_tracking);
        drop(tracking);
        cleanup_owner_test(&epoch);
    }

    #[test]
    #[serial_test::serial]
    fn retained_owner_budget_does_not_disable_a_distinct_eligible_auto_crash_recovery() {
        let _home = crate::config::TestHomeGuard::new();
        let database = crate::database::Database::memory().unwrap();
        let provider = crate::provider::Provider::with_id(
            "owner-history-auto-provider".into(),
            "test".into(),
            serde_json::json!({"baseUrl":"https://example.test"}),
            None,
        );
        database.save_provider("codex", &provider).unwrap();
        let (epoch, operation) = owner_test_operation("eligible-auto-restore");
        finish_owner_continuation(&operation, OwnerContinuationOutcome::Refused);
        let mut automatic = context(&epoch.thread_id, 3);
        automatic.durable_provider_id = provider.id.clone();
        automatic.provider_fingerprint = provider_fingerprint(&provider);
        assert_eq!(reserve_recovery(&automatic), Some(1));
        assert!(authorize_reserved_recovery(&automatic));
        assert_eq!(finish_reserved_recovery(&automatic, true), 1);
        let tracking = observe_next_continuation(&mut automatic);
        let state = recovery_states()
            .lock()
            .unwrap()
            .remove(&epoch.thread_id)
            .unwrap();
        let ledger = ledger_from_states(&HashMap::from([(epoch.thread_id.clone(), state)]));
        assert_eq!(ledger.turns[0].phase, RecoveryPhase::ActiveRequest);
        import_startup_recovery_evidence(&ledger);
        assert_eq!(
            recovery_states().lock().unwrap()[&epoch.thread_id].phase,
            RecoveryPhase::AwaitingContinuation
        );
        restore_ledger(Some(ledger), 3, &database);
        assert!(recovery_reserved_for_test(&epoch.thread_id), "passive spent-cap import must not disable a different legitimate automatic crash-recovery generation");
        let states = recovery_states().lock().unwrap();
        assert_eq!(states[&epoch.thread_id].submitted, 1);
        assert_eq!(
            states[&epoch.thread_id]
                .tracked
                .as_ref()
                .unwrap()
                .recovery_id,
            automatic.recovery_id
        );
        drop(states);
        drop(tracking);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn real_ledger_persistence_atomically_replaces_and_synchronizes_isolated_file() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("ledger.json");
        persist_ledger_to_path(&path, b"first-evidence").unwrap();
        persist_ledger_to_path(&path, b"replacement-evidence").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement-evidence");
        let states = HashMap::new();
        persist_states_to_path(&states, &path).unwrap();
        let ledger: RecoveryLedger =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(ledger.version, RECOVERY_LEDGER_VERSION);
        assert!(ledger.turns.is_empty());
        assert!(ledger.continuations.is_empty());
    }

    #[test]
    fn real_ledger_persistence_rejects_size_write_and_rename_failures_without_erasing_target() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("ledger.json");
        std::fs::write(&path, b"existing-evidence").unwrap();
        let too_large = vec![b'x'; MAX_RECOVERY_LEDGER_BYTES + 1];
        assert_eq!(
            persist_ledger_to_path(&path, &too_large),
            Err(RecoveryPersistenceError::TooLarge)
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"existing-evidence");
        let blocked_parent = temporary.path().join("not-a-directory");
        std::fs::write(&blocked_parent, b"untouched-parent").unwrap();
        assert_eq!(
            persist_ledger_to_path(&blocked_parent.join("ledger.json"), b"evidence"),
            Err(RecoveryPersistenceError::AtomicWrite)
        );
        assert_eq!(std::fs::read(&blocked_parent).unwrap(), b"untouched-parent");
        let directory_target = temporary.path().join("existing-directory");
        std::fs::create_dir(&directory_target).unwrap();
        std::fs::write(directory_target.join("sentinel"), b"untouched-directory").unwrap();
        assert_eq!(
            persist_ledger_to_path(&directory_target, b"evidence"),
            Err(RecoveryPersistenceError::AtomicWrite)
        );
        assert_eq!(
            std::fs::read(directory_target.join("sentinel")).unwrap(),
            b"untouched-directory"
        );
    }

    #[test]
    fn real_post_replace_sync_failure_propagates_before_owner_precommit_can_send() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("isolated-ledger.json");
        let (epoch, operation) = owner_test_operation("real-sync-failure");
        let failure = std::cell::Cell::new(None);
        let authorized = authorize_owner_continuation_commit_with(&operation, |states| {
            let bytes = serde_json::to_vec(&ledger_from_states(states)).unwrap();
            let result = persist_ledger_to_path_with_sync(&path, &bytes, |written_path| {
                assert!(
                    written_path.is_file(),
                    "the real atomic replacement already completed"
                );
                // Simulate a filesystem race solely inside this temporary
                // directory, then exercise the real durability-stage IO error.
                // This is not a fake boolean persistence result.
                std::fs::remove_file(written_path).unwrap();
                synchronize_recovery_ledger(written_path)
            });
            failure.set(result.err());
            result.is_ok()
        });
        let mut sends = 0;
        if authorized {
            sends += 1;
        }
        assert_eq!(failure.get(), Some(RecoveryPersistenceError::FileSync));
        assert_eq!(
            sends, 0,
            "a real durable-write boundary failure must withhold mutation authorization"
        );
        assert!(
            !authorize_owner_continuation_commit(&operation),
            "failed intent cannot be authorized again"
        );
        let receipt = read_owner_continuation_receipt(&operation.operation_id).unwrap();
        assert_eq!(receipt.status, OwnerContinuationStatus::Committing);
        assert!(receipt.mutation_attempted);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_precommit_is_one_use_and_failed_durable_write_cannot_authorize_send() {
        let (epoch, operation) = owner_test_operation("persist-refusal");
        assert!(!authorize_owner_continuation_commit_with(
            &operation,
            |_| false
        ));
        assert!(!owner_continuation_is_reserved(&operation));
        assert!(!authorize_owner_continuation_commit(&operation));
        let OwnerContinuationReservation::AttachOnly(receipt) =
            reserve_owner_continuation(&epoch, "base-turn", "another-click").unwrap()
        else {
            panic!("uncertain durable intent is attach-only");
        };
        assert_eq!(receipt.status, OwnerContinuationStatus::Committing);
        assert!(receipt.mutation_attempted);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_unknown_outcome_survives_actions_ttl_and_auto_disabled_without_replay() {
        let (epoch, operation) = owner_test_operation("uncertain-retention");
        assert!(authorize_owner_continuation_commit(&operation));
        let receipt = finish_owner_continuation(&operation, OwnerContinuationOutcome::Uncertain);
        assert_eq!(receipt.status, OwnerContinuationStatus::Uncertain);
        assert!(!receipt.submitted);
        assert!(receipt.mutation_attempted);
        begin_turn(&epoch.thread_id, false);
        mark_turn_completed(&epoch.thread_id);
        // Advance time only for an isolated map so the sweep cannot affect other tests.
        let owner_state = recovery_states().lock().unwrap().remove(&epoch.thread_id);
        let owner_state = owner_state.unwrap();
        let updated_at = owner_state.updated_at;
        let boundary = updated_at + RECOVERY_STATE_TTL;
        let settled_thread = "settled-without-owner-evidence";
        let mut states = HashMap::from([
            (epoch.thread_id.clone(), owner_state),
            (
                settled_thread.to_owned(),
                RecoveryState {
                    updated_at,
                    ..RecoveryState::default()
                },
            ),
        ]);
        prune_stale_recovery_states(&mut states, boundary);
        assert!(states.contains_key(settled_thread));
        prune_stale_recovery_states(&mut states, boundary + Duration::from_secs(1));
        assert!(!states.contains_key(settled_thread));
        let owner_state = states.remove(&epoch.thread_id).unwrap();
        recovery_states()
            .lock()
            .unwrap()
            .insert(epoch.thread_id.clone(), owner_state);
        let unrelated = context(&format!("unrelated-{}", uuid::Uuid::new_v4()), 0);
        assert_eq!(reserve_recovery(&unrelated), None);
        let unrelated_enabled = context(&format!("retention-sweep-{}", uuid::Uuid::new_v4()), 1);
        assert_eq!(reserve_recovery(&unrelated_enabled), Some(1));
        mark_turn_completed(&unrelated_enabled.desktop_thread_id);
        let fresh = capture_owner_continuation_epoch(&epoch.thread_id).unwrap();
        let OwnerContinuationReservation::AttachOnly(receipt) =
            reserve_owner_continuation(&fresh, "base-turn", "new-click").unwrap()
        else {
            panic!("old exact-base uncertainty must not replay");
        };
        assert_eq!(receipt.operation_id, operation.operation_id);
        assert_eq!(receipt.status, OwnerContinuationStatus::Uncertain);
        let encoded =
            serde_json::to_value(ledger_from_states(&recovery_states().lock().unwrap())).unwrap();
        assert!(encoded["continuations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["threadId"] == epoch.thread_id));
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_operation_replay_is_attach_only_and_payload_reuse_conflicts() {
        let (epoch, operation) = owner_test_operation("idempotency");
        assert!(matches!(
            reserve_owner_continuation(&epoch, "base-turn", &operation.operation_id).unwrap(),
            OwnerContinuationReservation::AttachOnly(_)
        ));
        assert_eq!(
            reserve_owner_continuation(&epoch, "different-base", &operation.operation_id)
                .unwrap_err(),
            OwnerContinuationError::OperationConflict
        );
        let other_thread = format!("another-owner-thread-{}", uuid::Uuid::new_v4());
        let other_epoch = capture_owner_continuation_epoch(&other_thread).unwrap();
        assert_eq!(
            reserve_owner_continuation(&other_epoch, "base-turn", &operation.operation_id)
                .unwrap_err(),
            OwnerContinuationError::OperationConflict
        );
        cleanup_owner_test(&other_epoch);
        assert!(authorize_owner_continuation_commit(&operation));
        assert!(!authorize_owner_continuation_commit(&operation));
        let receipt = finish_owner_continuation(
            &operation,
            OwnerContinuationOutcome::Submitted {
                turn_id: "accepted-turn".into(),
            },
        );
        assert!(receipt.submitted);
        assert_eq!(receipt.status, OwnerContinuationStatus::Submitted);
        let serialized = serde_json::to_value(receipt).unwrap();
        assert_eq!(serialized.as_object().unwrap().len(), 5);
        assert_eq!(serialized["acknowledgedTurnId"], "accepted-turn");
        assert!(serialized.get("actionEpoch").is_none());
        assert!(serialized.get("baseTurnId").is_none());
        assert!(serialized.get("provider").is_none());
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_accepted_turn_reconciliation_never_uses_proxy_continue_as_provenance() {
        let (epoch, operation) = owner_test_operation("ack-reconciliation");
        recovery_states()
            .lock()
            .unwrap()
            .get_mut(&epoch.thread_id)
            .unwrap()
            .submitted = 2;
        assert!(authorize_owner_continuation_commit(&operation));
        // Any manual or injected request is unproven at the proxy boundary.
        begin_turn(&epoch.thread_id, true);
        assert_eq!(
            recovery_states().lock().unwrap()[&epoch.thread_id].submitted,
            2
        );
        let receipt = finish_owner_continuation(
            &operation,
            OwnerContinuationOutcome::Submitted {
                turn_id: "accepted-turn".into(),
            },
        );
        assert!(receipt.submitted);
        assert_eq!(
            recovery_states().lock().unwrap()[&epoch.thread_id].submitted,
            2
        );
        assert!(
            !reconcile_owner_accepted_turn(&epoch, "accepted-turn"),
            "stale native epoch cannot reset budget"
        );
        let fresh = capture_owner_continuation_epoch(&epoch.thread_id).unwrap();
        assert!(!reconcile_owner_accepted_turn(&fresh, "another-turn"));
        assert!(reconcile_owner_accepted_turn(&fresh, "accepted-turn"));
        assert_eq!(
            recovery_states().lock().unwrap()[&epoch.thread_id].submitted,
            0
        );
        assert!(
            !reconcile_owner_accepted_turn(&fresh, "accepted-turn"),
            "canonical acceptance reconciles once"
        );
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn delayed_owner_acceptance_reconciliation_never_refunds_a_new_auto_commit() {
        let (epoch, operation) = owner_test_operation("reconcile-auto-race");
        assert!(authorize_owner_continuation_commit(&operation));
        begin_turn(&epoch.thread_id, true);
        finish_owner_continuation(
            &operation,
            OwnerContinuationOutcome::Submitted {
                turn_id: "accepted-owner-turn".into(),
            },
        );
        let automatic = context(&epoch.thread_id, 3);
        let tracking = track_turn(&automatic);
        let read_epoch = capture_owner_continuation_epoch(&epoch.thread_id).unwrap();
        assert_eq!(reserve_recovery(&automatic), Some(1));
        assert!(authorize_reserved_recovery(&automatic));
        assert!(
            owner_continuation_epoch_is_current(&read_epoch),
            "reservation need not fake a user action to guard its charge"
        );
        assert!(!reconcile_owner_accepted_turn(
            &read_epoch,
            "accepted-owner-turn"
        ));
        assert_eq!(
            recovery_states().lock().unwrap()[&epoch.thread_id].submitted,
            1
        );
        assert_eq!(finish_reserved_recovery(&automatic, true), 1);
        assert!(
            !reconcile_owner_accepted_turn(&read_epoch, "accepted-owner-turn"),
            "a late view cannot refund an ambiguous completed auto commit either"
        );
        assert_eq!(
            recovery_states().lock().unwrap()[&epoch.thread_id].submitted,
            1
        );
        drop(tracking);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_late_finish_cannot_clear_a_newer_active_proxy_request() {
        let (epoch, operation) = owner_test_operation("late-finish");
        assert!(authorize_owner_continuation_commit(&operation));
        begin_turn(&epoch.thread_id, true);
        let newer = context(&epoch.thread_id, 2);
        let tracking = track_turn(&newer);
        finish_owner_continuation(&operation, OwnerContinuationOutcome::Uncertain);
        let states = recovery_states().lock().unwrap();
        let state = &states[&epoch.thread_id];
        assert_eq!(state.phase, RecoveryPhase::ActiveRequest);
        assert_eq!(
            state.tracked.as_ref().unwrap().recovery_id,
            newer.recovery_id
        );
        assert_eq!(
            state.continuations[&operation.operation_id].status,
            OwnerContinuationStatus::Uncertain
        );
        drop(states);
        drop(tracking);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn owner_reserved_startup_is_discarded_and_committing_startup_is_uncertain_never_replayed() {
        for commit in [false, true] {
            let (epoch, operation) = owner_test_operation(if commit {
                "restore-committing"
            } else {
                "restore-reserved"
            });
            if commit {
                assert!(authorize_owner_continuation_commit(&operation));
            }
            let mut states = recovery_states().lock().unwrap();
            let state = states.remove(&epoch.thread_id).unwrap();
            drop(states);
            let ledger = ledger_from_states(&HashMap::from([(epoch.thread_id.clone(), state)]));
            assert!(ledger.turns.is_empty());
            assert_eq!(ledger.continuations.len(), 1);
            import_startup_recovery_evidence(&ledger);
            assert!(!owner_continuation_epoch_is_current(&epoch));
            assert!(!authorize_owner_continuation_commit(&operation));
            let states = recovery_states().lock().unwrap();
            if commit {
                let restored = &states[&epoch.thread_id];
                assert_eq!(restored.phase, RecoveryPhase::Idle);
                assert_eq!(
                    restored.continuations[&operation.operation_id].status,
                    OwnerContinuationStatus::Uncertain
                );
                assert!(restored.tracked.is_none());
            } else {
                assert!(!states.contains_key(&epoch.thread_id));
            }
            drop(states);
            cleanup_owner_test(&epoch);
        }
    }

    #[test]
    fn imported_reserved_owner_operation_allows_fresh_native_observation() {
        let context = exact_usage_limit_context("restart-reserved-native", 0);
        let epoch = capture_owner_continuation_epoch(&context.desktop_thread_id).unwrap();
        let turn = ObservedUsageLimitTurn {
            thread_id: context.desktop_thread_id.clone(),
            turn_id: context.desktop_turn_id.clone().unwrap(),
            model: Some(context.desktop_model.clone()),
            model_provider: None,
            observed_at_ms: context.observed_at_ms,
        };
        let candidate = UsageLimitCandidate {
            turn: turn.clone(),
            proxy_observed_at: None,
            native_evidence: NativeUsageLimitEvidence::Confirmed {
                observed_at_ms: turn.observed_at_ms,
                confirmed_at: Instant::now(),
            },
        };
        let operation_id = candidate.operation_id();
        let reservation =
            reserve_continuation(&epoch, &candidate.turn.turn_id, &operation_id, None).unwrap();
        assert!(matches!(
            reservation,
            OwnerContinuationReservation::Reserved(_)
        ));

        let state = recovery_states()
            .lock()
            .unwrap()
            .remove(&epoch.thread_id)
            .unwrap();
        let ledger = ledger_from_states(&HashMap::from([(epoch.thread_id.clone(), state)]));
        import_startup_recovery_evidence(&ledger);
        assert!(!recovery_states()
            .lock()
            .unwrap()
            .contains_key(&epoch.thread_id));

        let mut states = recovery_states().lock().unwrap();
        // Report only this test's thread to the shared recovery state.
        states.replace_native_usage_limit_snapshot(vec![turn], Vec::new(), false);
        drop(states);
        let (fresh_epoch, fresh_candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(_, candidate)| candidate.turn.thread_id == context.desktop_thread_id)
            .expect("fresh native observation should remain eligible after restart");
        assert_eq!(fresh_candidate.operation_id(), operation_id);
        assert!(matches!(
            reserve_continuation(
                &fresh_epoch,
                &fresh_candidate.turn.turn_id,
                &fresh_candidate.operation_id(),
                Some(&fresh_candidate),
            ),
            Ok(OwnerContinuationReservation::Reserved(_))
        ));
        cleanup_owner_test(&epoch);
    }

    #[test]
    #[serial_test::serial]
    fn restore_skips_unsubmitted_reserved_only_turn_for_fresh_native_observation() {
        let _home = crate::config::TestHomeGuard::new();
        let database = crate::database::Database::memory().unwrap();
        let provider = crate::provider::Provider::with_id(
            "restore-reserved-only-provider".into(),
            "test".into(),
            serde_json::json!({"baseUrl":"https://example.test"}),
            None,
        );
        database.save_provider("codex", &provider).unwrap();

        let mut context = exact_usage_limit_context(
            &format!("restore-reserved-only-{}", uuid::Uuid::new_v4()),
            0,
        );
        context.durable_provider_id = provider.id.clone();
        context.provider_fingerprint = provider_fingerprint(&provider);
        let tracking = track_turn(&context);
        apply_recovery_decision(&context, RecoveryDecision::Manual);
        drop(tracking);
        confirm_proxy_main_chats(&[&context]);
        let epoch = capture_owner_continuation_epoch(&context.desktop_thread_id).unwrap();
        let (_, candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(_, candidate)| candidate.turn.thread_id == context.desktop_thread_id)
            .expect("the proxy failure should create a usage-limit candidate");
        let operation_id = candidate.operation_id();
        let OwnerContinuationReservation::Reserved(operation) = reserve_continuation(
            &epoch,
            &candidate.turn.turn_id,
            &operation_id,
            Some(&candidate),
        )
        .unwrap() else {
            panic!("the owner operation must begin as a reservation");
        };
        let state = recovery_states()
            .lock()
            .unwrap()
            .remove(&context.desktop_thread_id)
            .unwrap();
        let ledger =
            ledger_from_states(&HashMap::from([(context.desktop_thread_id.clone(), state)]));
        assert_eq!(ledger.turns.len(), 1);
        assert_eq!(ledger.turns[0].submitted, 0);
        assert_eq!(ledger.turns[0].phase, RecoveryPhase::TerminalFailure);
        assert!(should_skip_reserved_only_turn(
            ledger.turns.last().unwrap(),
            &ledger.continuations,
        ));
        let submitted_turn = PersistedTurn {
            context: Some(context.clone()),
            submitted: 1,
            phase: RecoveryPhase::AwaitingContinuation,
            commit_charged: false,
            terminal_failure: None,
        };
        assert!(!should_skip_reserved_only_turn(
            &submitted_turn,
            &ledger.continuations,
        ));
        let mut newer_turn = submitted_turn;
        newer_turn.submitted = 0;
        newer_turn.context.as_mut().unwrap().desktop_turn_id =
            Some("newer-turn-after-reservation".into());
        assert!(!should_skip_reserved_only_turn(
            &newer_turn,
            &ledger.continuations,
        ));
        import_startup_recovery_evidence(&ledger);
        restore_ledger(Some(ledger), 0, &database);

        let turn = ObservedUsageLimitTurn {
            thread_id: context.desktop_thread_id.clone(),
            turn_id: context.desktop_turn_id.clone().unwrap(),
            model: Some(context.desktop_model.clone()),
            model_provider: None,
            observed_at_ms: context.observed_at_ms,
        };
        recovery_states()
            .lock()
            .unwrap()
            .replace_native_usage_limit_snapshot(vec![turn], Vec::new(), false);
        let (_, candidate) = usage_limit_resume_snapshot()
            .unwrap()
            .into_iter()
            .find(|(_, candidate)| candidate.turn.thread_id == context.desktop_thread_id)
            .expect("fresh native observation should remain eligible after restore");
        assert_eq!(candidate.operation_id(), operation_id);
        drop(operation);
        cleanup_owner_test(&epoch);
    }

    #[test]
    fn literal_legacy_ledger_wire_names_migrate_without_disabling_mutation() {
        // Real older files used snake_case, not a freshly serialized v2 fixture.
        let legacy = br#"{"config_scope":"legacy-scope","saved_at":1,"turns":[]}"#;
        let ledger: RecoveryLedger = serde_json::from_slice(legacy).unwrap();
        assert_eq!(ledger.version, 1);
        assert!(ledger.continuations.is_empty());
        assert!(validate_ledger(&ledger, "legacy-scope"));
        let prior_camel_case = br#"{"configScope":"legacy-scope","savedAt":1,"turns":[]}"#;
        let ledger: RecoveryLedger = serde_json::from_slice(prior_camel_case).unwrap();
        assert!(validate_ledger(&ledger, "legacy-scope"));
        let duplicate_scope = br#"{"configScope":"a","config_scope":"b","savedAt":1,"turns":[]}"#;
        assert!(serde_json::from_slice::<RecoveryLedger>(duplicate_scope).is_err());
    }

    #[test]
    fn owner_ledger_validation_rejects_malformed_unknown_version_or_duplicate_evidence() {
        let (epoch, operation) = owner_test_operation("ledger-validation");
        assert!(authorize_owner_continuation_commit(&operation));
        let mut states = recovery_states().lock().unwrap();
        let state = states.remove(&epoch.thread_id).unwrap();
        drop(states);
        let mut ledger = ledger_from_states(&HashMap::from([(epoch.thread_id.clone(), state)]));
        assert!(validate_ledger(&ledger, &ledger.config_scope));
        assert!(!validate_ledger(&ledger, "another-configuration"));
        ledger.version = RECOVERY_LEDGER_VERSION + 1;
        assert!(!validate_ledger(&ledger, &ledger.config_scope));
        ledger.version = RECOVERY_LEDGER_VERSION;
        let json = serde_json::to_value(&ledger).unwrap();
        let mut malformed = json.clone();
        malformed["continuations"][0]["transaction"]["status"] = serde_json::json!("unknown-state");
        assert!(serde_json::from_value::<RecoveryLedger>(malformed).is_err());
        let mut duplicate = json;
        let entry = duplicate["continuations"][0].clone();
        duplicate["continuations"]
            .as_array_mut()
            .unwrap()
            .push(entry);
        let duplicate: RecoveryLedger = serde_json::from_value(duplicate).unwrap();
        assert!(!validate_ledger(&duplicate, &duplicate.config_scope));
    }

    #[test]
    fn arriving_unproven_continue_preserves_precharged_cap_across_crash_tracking_gap() {
        let automatic = context(&format!("auto-incoming-gap-{}", uuid::Uuid::new_v4()), 2);
        assert_eq!(reserve_recovery(&automatic), Some(1));
        assert!(authorize_reserved_recovery(&automatic));
        begin_turn(&automatic.desktop_thread_id, true);
        assert!(!recovery_is_active(&automatic));
        assert!(!authorize_reserved_recovery(&automatic));
        let mut states = recovery_states().lock().unwrap();
        let state = states.remove(&automatic.desktop_thread_id).unwrap();
        let ledger = ledger_from_states(&HashMap::from([(
            automatic.desktop_thread_id.clone(),
            state,
        )]));
        assert_eq!(ledger.turns.len(), 1);
        assert_eq!(ledger.turns[0].submitted, 1);
        assert_eq!(ledger.turns[0].phase, RecoveryPhase::AwaitingContinuation);
        let restored = RecoveryState {
            submitted: ledger.turns[0].submitted,
            phase: RecoveryPhase::AwaitingContinuation,
            tracked: Some(automatic.clone()),
            tracked_epoch: Some("previous-action-epoch".into()),
            ..RecoveryState::default()
        };
        states.insert(automatic.desktop_thread_id.clone(), restored);
        drop(states);
        let mut newer = automatic.clone();
        newer.recovery_id.push_str("-actual-new-request");
        newer.observed_at_ms -= 1;
        let tracking = track_turn(&newer);
        assert_eq!(
            recovery_states().lock().unwrap()[&newer.desktop_thread_id].phase,
            RecoveryPhase::ActiveRequest
        );
        assert_eq!(
            recovery_states().lock().unwrap()[&newer.desktop_thread_id].submitted,
            1
        );
        assert_eq!(reserve_recovery(&newer), Some(2));
        drop(tracking);
        mark_turn_completed(&newer.desktop_thread_id);
    }

    #[test]
    fn auto_precommit_charges_once_without_incoming_text_and_storage_failure_refuses() {
        let automatic = context(&format!("auto-precommit-{}", uuid::Uuid::new_v4()), 2);
        assert_eq!(reserve_recovery(&automatic), Some(1));
        assert!(authorize_reserved_recovery(&automatic));
        assert_eq!(
            recovery_states().lock().unwrap()[&automatic.desktop_thread_id].submitted,
            1
        );
        assert!(!authorize_reserved_recovery(&automatic));
        release_refused_recovery_commit(&automatic);
        assert_eq!(
            recovery_states().lock().unwrap()[&automatic.desktop_thread_id].submitted,
            0
        );
        assert!(!authorize_reserved_recovery_with(&automatic, |_| false));
        assert!(recovery_commit_started(&automatic), "failed durable intent remains non-replayable rather than granting another authorization");
        mark_turn_completed(&automatic.desktop_thread_id);
    }

    fn observe_next_continuation(context: &mut TurnRecoveryContext) -> TrackedTurn {
        begin_turn(&context.desktop_thread_id, true);
        context.recovery_id.push_str("-next");
        context.observed_at_ms += 1;
        track_turn(context)
    }

    #[test]
    fn disabled_continuation_is_reported_in_the_activity_feed() {
        crate::usage_events::take_test_stream_activities();
        let context = context("policy-disabled-activity", 0);
        schedule_turn_recovery(context, "response_failed");
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(
            events.len(),
            1,
            "Safe/Off must explain why no continue was attempted"
        );
        assert_eq!(events[0].stage, "desktop_continuation");
        assert_eq!(events[0].event, "continuation_disabled");
        assert_eq!(
            events[0].reason_class.as_deref(),
            Some("continuation_policy_disabled")
        );
    }

    #[test]
    fn continuation_deadline_blocker_reaches_activity_not_only_a_log() {
        crate::usage_events::take_test_stream_activities();
        let context = context("blocked-activity", 3);
        log_recovery_event_with_blocker(
            &context,
            "submit_failed",
            "desktop_ready_deadline",
            Some(1),
            Some("desktop_cdp_discovery_failed"),
        );
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_submit_failed");
        assert_eq!(
            events[0].reason_class.as_deref(),
            Some("desktop_cdp_discovery_failed")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_chat_continuation_waits_five_minutes_before_preparing() {
        let context = context("five-minute-continuation", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        let started = tokio::time::Instant::now();
        run_turn_recovery(
            context.clone(),
            "response_failed",
            1,
            |context, _| {
                assert_eq!(started.elapsed(), Duration::from_secs(300));
                assert!(authorize_reserved_recovery(&context));
                std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: true,
                    mutation_attempted: true,
                    usage_limit_deferred: false,
                    turn_id: None,
                    debug_port: Some(9229),
                    target_id: None,
                    message: String::new(),
                }))
            },
            |_, _| true,
        )
        .await;
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn logical_continuation_has_an_independent_bounded_exponential_wait() {
        assert_eq!(continuation_backoff(1), Duration::from_secs(300));
        assert_eq!(continuation_backoff(2), Duration::from_secs(600));
        assert_eq!(continuation_backoff(3), Duration::from_secs(1200));
        assert_eq!(continuation_backoff(u32::MAX), Duration::from_secs(1200));
        crate::usage_events::take_test_stream_activities();
        let context = context("scheduled-activity", 3);
        log_recovery_event(&context, "scheduled", "response_failed", Some(2));
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events[0].retry_after_seconds, Some(600));
        assert_eq!(events[0].event, "continuation_scheduled");
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn third_backoff_heartbeats_the_canonical_lease_before_unrelated_pruning() {
        let mut pending = context("third-backoff-lease", 3);
        for attempt in 1..=2 {
            assert_eq!(reserve_recovery(&pending), Some(attempt));
            assert!(authorize_reserved_recovery(&pending));
            assert_eq!(finish_reserved_recovery(&pending, true), attempt);
            observe_next_continuation(&mut pending).hand_off_to_stream();
        }
        assert_eq!(reserve_recovery(&pending), Some(3));
        RECOVERY_PERSIST_CALLS.with(|calls| calls.set(0));
        assert!(continuation_backoff(3) > RECOVERY_STATE_TTL);
        let previous = recovery_states().lock().unwrap()[&pending.desktop_thread_id].updated_at;
        let beat_at = previous + Duration::from_nanos(1);
        let binding_is_current = |_: &TurnRecoveryContext, _: u32| true;
        let mut wait = Box::pin(wait_for_continuation_backoff(
            recovery_states(),
            &pending,
            3,
            &binding_is_current,
            || beat_at,
        ));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        {
            let states = recovery_states().lock().unwrap();
            let state = states.get(&pending.desktop_thread_id).unwrap();
            assert_eq!(state.phase, RecoveryPhase::ReservedRecovery);
            assert_eq!(state.submitted, 2);
            assert_eq!(state.updated_at, beat_at);
        }
        assert_eq!(
            RECOVERY_PERSIST_CALLS.with(std::cell::Cell::get),
            0,
            "lease heartbeats must not persist the complete recovery ledger"
        );
        let unrelated = context("third-backoff-unrelated-reservation", 1);
        assert_eq!(reserve_recovery(&unrelated), Some(1));
        assert!(recovery_is_active(&pending));
        drop(wait);
        mark_turn_completed(&pending.desktop_thread_id);
        mark_turn_completed(&unrelated.desktop_thread_id);
    }

    #[test]
    fn long_recovery_leases_share_durable_checkpoints_inside_the_startup_ttl() {
        let started = Instant::now();
        let pending = context("checkpoint-reserved", 3);
        let streaming = context("checkpoint-streaming", 3);
        let mut states = RecoveryStates::default();
        for (context, phase) in [
            (&pending, RecoveryPhase::ReservedRecovery),
            (&streaming, RecoveryPhase::ActiveRequest),
        ] {
            states.insert(
                context.desktop_thread_id.clone(),
                RecoveryState {
                    tracked: Some(context.clone()),
                    phase,
                    updated_at: started,
                    ..RecoveryState::default()
                },
            );
        }

        RECOVERY_PERSIST_CALLS.with(|calls| calls.set(0));
        assert!(persist_states_at(&mut states, started));
        for second in (5..=continuation_backoff(3).as_secs()).step_by(5) {
            let now = started + Duration::from_secs(second);
            assert!(refresh_recovery_lease(
                &mut states,
                &pending,
                RecoveryPhase::ReservedRecovery,
                now,
            ));
            if second % 30 == 0 {
                assert!(refresh_recovery_lease(
                    &mut states,
                    &streaming,
                    RecoveryPhase::ActiveRequest,
                    now,
                ));
            }
            assert!(now.duration_since(states.last_persisted_at.unwrap()) < RECOVERY_STATE_TTL);
        }
        assert_eq!(RECOVERY_PERSIST_CALLS.with(std::cell::Cell::get), 3);
        assert_eq!(
            states.last_persisted_at,
            Some(started + continuation_backoff(3))
        );
        let ended = started + continuation_backoff(3);
        prune_stale_recovery_states(&mut states, ended);
        assert_eq!(
            ledger_from_states_at(&states, ended, chrono::Utc::now().timestamp_millis())
                .turns
                .len(),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn policy_change_during_backoff_cancels_without_preparing_a_message() {
        let context = context("backoff-policy-change", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        let started = tokio::time::Instant::now();
        let calls = std::sync::atomic::AtomicU32::new(0);
        run_turn_recovery(
            context.clone(),
            "response_failed",
            1,
            |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Err("must not run".into()))
            },
            |_, _| started.elapsed() < Duration::from_secs(10),
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!recovery_is_active(&context));
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn manual_turn_during_backoff_cancels_the_old_reservation() {
        crate::usage_events::take_test_stream_activities();
        let context = context("backoff-manual-turn", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        let calls = std::sync::atomic::AtomicU32::new(0);
        let wait = run_turn_recovery(
            context.clone(),
            "response_failed",
            1,
            |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Err("must not run".into()))
            },
            |_, _| true,
        );
        let cancel = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            begin_turn(&context.desktop_thread_id, false);
        };
        tokio::join!(wait, cancel);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!recovery_is_active(&context));
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_cancelled");
        assert_eq!(
            events[0].reason_class.as_deref(),
            Some("turn_activity_changed")
        );
    }

    #[test]
    fn reserves_exactly_the_configured_number_of_submissions() {
        let mut context = context("recovery-budget", 3);
        mark_turn_completed(&context.session_id);

        assert_eq!(reserve_recovery(&context), Some(1));
        assert_eq!(reserve_recovery(&context), None);
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 1);
        observe_next_continuation(&mut context).hand_off_to_stream();
        assert_eq!(reserve_recovery(&context), Some(2));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 2);
        observe_next_continuation(&mut context).hand_off_to_stream();
        assert_eq!(reserve_recovery(&context), Some(3));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 3);
        assert_eq!(reserve_recovery(&context), None);
        mark_turn_completed(&context.session_id);
    }

    #[test]
    fn failed_desktop_submission_does_not_consume_budget() {
        let context = context("recovery-failed-submit", 1);
        mark_turn_completed(&context.session_id);

        assert_eq!(reserve_recovery(&context), Some(1));
        assert_eq!(finish_reserved_recovery(&context, false), 0);
        assert_eq!(reserve_recovery(&context), Some(1));
        finish_reserved_recovery(&context, false);
        mark_turn_completed(&context.session_id);
    }

    #[test]
    #[serial_test::serial]
    fn acknowledged_continuation_budget_survives_crash_before_its_next_proxy_request() {
        // ledger_from_states reads the process configuration scope indirectly.
        // Hold the same home isolation as the explicit startup ledger tests.
        let _home = crate::config::TestHomeGuard::new();
        let db = crate::database::Database::memory().unwrap();
        let provider = crate::provider::Provider::with_id(
            "ack-gap-provider".into(),
            "test".into(),
            serde_json::json!({"baseUrl":"https://example.test"}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        for budget in [1, 3] {
            let mut context = context(&format!("recovery-ack-crash-gap-{budget}"), budget);
            context.durable_provider_id = provider.id.clone();
            context.provider_fingerprint = provider_fingerprint(&provider);
            assert_eq!(reserve_recovery(&context), Some(1));
            assert!(authorize_reserved_recovery(&context));
            assert_eq!(finish_reserved_recovery(&context, true), 1);
            let ledger = ledger_from_states(&recovery_states().lock().unwrap());
            assert!(
                ledger.turns.iter().any(|turn| {
                    turn.thread_id() == Some(context.desktop_thread_id.as_str())
                        && turn.submitted == 1
                }),
                "an acknowledged continuation must retain its consumed budget in the crash ledger"
            );
            mark_turn_completed(&context.desktop_thread_id);

            restore_ledger(Some(ledger), budget, &db);
            assert_eq!(
                recovery_states()
                    .lock()
                    .unwrap()
                    .get(&context.desktop_thread_id)
                    .map(|state| state.submitted),
                Some(1),
                "startup must restore the consumed budget before the next proxy request"
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "restoring a budget must not submit another continue to the old failed turn"
            );
            begin_turn(&context.desktop_thread_id, true);
            let mut next = context.clone();
            next.recovery_id = "next-proxy-request".into();
            next.observed_at_ms += 1;
            let tracked = track_turn(&next);
            let next_attempt = reserve_recovery(&next);
            assert_eq!(next_attempt, (budget > 1).then_some(2));
            if next_attempt.is_some() {
                finish_reserved_recovery(&next, false);
            }
            drop(tracked);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn acknowledged_generation_cannot_reserve_or_reclaim_another_attempt() {
        let mut context = context("recovery-ack-duplicate-generation", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 1);
        assert_eq!(reserve_recovery(&context), None);
        let stale_tracking = track_turn(&context);
        assert_eq!(reserve_recovery(&context), None);
        mark_observed_turn_completed(&context);
        mark_observed_tool_step_completed(&context);
        assert_eq!(reserve_recovery(&context), None);
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.submitted, 1);
        assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
        drop(states);
        drop(stale_tracking);

        let next = observe_next_continuation(&mut context);
        assert_eq!(reserve_recovery(&context), Some(2));
        drop(next);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    #[serial_test::serial]
    fn committing_continuation_restores_once_without_replaying_an_unknown_outcome() {
        // Ledger capture and restore must observe the same configuration scope.
        // Other serialized tests temporarily change the process-wide home.
        let _home = crate::config::TestHomeGuard::new();
        let db = crate::database::Database::memory().unwrap();
        let provider = crate::provider::Provider::with_id(
            "committing-recovery-provider".into(),
            "test".into(),
            serde_json::json!({"baseUrl":"https://example.test"}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        let mut context = context("recovery-committing-crash-gap", 3);
        context.durable_provider_id = provider.id.clone();
        context.provider_fingerprint = provider_fingerprint(&provider);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        assert!(
            !authorize_reserved_recovery(&context),
            "precommit authorization is a one-use CAS"
        );
        let ledger = ledger_from_states(&recovery_states().lock().unwrap());
        mark_turn_completed(&context.desktop_thread_id);

        restore_ledger(Some(ledger), 3, &db);
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        let restored_ledger = {
            let states = recovery_states().lock().unwrap();
            let state = states.get(&context.desktop_thread_id).unwrap();
            assert_eq!(state.submitted, 1);
            assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
            ledger_from_states(&states)
        };
        mark_turn_completed(&context.desktop_thread_id);
        restore_ledger(Some(restored_ledger), 3, &db);
        assert_eq!(
            recovery_states()
                .lock()
                .unwrap()
                .get(&context.desktop_thread_id)
                .unwrap()
                .submitted,
            1,
            "a second restart must not charge the same ambiguous commit twice"
        );
        let next = observe_next_continuation(&mut context);
        assert_eq!(reserve_recovery(&context), Some(2));
        drop(next);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    #[serial_test::serial]
    fn startup_with_recovery_disabled_preserves_spent_budget_without_queuing_a_turn() {
        let _home = crate::config::TestHomeGuard::new();
        let db = crate::database::Database::memory().unwrap();
        let provider = crate::provider::Provider::with_id(
            "dormant-budget-provider".into(),
            "test".into(),
            serde_json::json!({"baseUrl":"https://example.test"}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        for phase in [
            RecoveryPhase::ActiveRequest,
            RecoveryPhase::AwaitingContinuation,
        ] {
            let mut context = context(&format!("recovery-disabled-startup-{phase:?}"), 3);
            context.durable_provider_id = provider.id.clone();
            context.provider_fingerprint = provider_fingerprint(&provider);
            let ledger = RecoveryLedger {
                version: RECOVERY_LEDGER_VERSION,
                continuations: Vec::new(),
                config_scope: crate::process_identity::config_scope_fingerprint(),
                saved_at: chrono::Utc::now().timestamp(),
                turns: vec![PersistedTurn {
                    commit_charged: false,
                    terminal_failure: None,
                    context: Some(context.clone()),
                    submitted: 1,
                    phase,
                }],
            };
            restore_ledger(Some(ledger), 0, &db);
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            let states = recovery_states().lock().unwrap();
            let state = states.get(&context.desktop_thread_id).unwrap();
            assert_eq!(state.submitted, 1);
            assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
            assert_eq!(state.tracked.as_ref().unwrap().max_recoveries, 3);
            drop(states);
            let next = observe_next_continuation(&mut context);
            assert_eq!(reserve_recovery(&context), Some(2));
            drop(next);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn explicit_json_terminals_use_the_same_recovery_and_cancellation_policy_as_streams() {
        for (id, payload, recoverable) in [
            (
                "json-overload",
                serde_json::json!({"status":"failed","error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}),
                true,
            ),
            (
                "json-overload-wrapper",
                serde_json::json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error"}}}),
                true,
            ),
            (
                "json-incomplete",
                serde_json::json!({"status":"incomplete","incomplete_details":{"reason":"upstream_timeout"}}),
                true,
            ),
            (
                "json-top-error",
                serde_json::json!({"error":{"code":"server_error"}}),
                true,
            ),
            (
                "json-auth",
                serde_json::json!({"error":{"code":"invalid_api_key"}}),
                false,
            ),
            (
                "json-quota",
                serde_json::json!({"status":"failed","error":{"code":"insufficient_quota"}}),
                false,
            ),
            (
                "json-cancelled",
                serde_json::json!({"status":"cancelled"}),
                false,
            ),
            (
                "json-unknown",
                serde_json::json!({"message":"not an explicit Responses terminal"}),
                false,
            ),
        ] {
            let context = context(id, 3);
            let tracked = track_turn(&context);
            observe_responses_turn_json(&payload, &context);
            assert_eq!(
                recovery_reserved_for_test(&context.desktop_thread_id),
                recoverable,
                "{id}"
            );
            drop(tracked);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn transformed_chat_error_envelope_retains_response_failed_boundary() {
        let parsed = parse_event(
            "data: {\"error\":{\"message\":\"response failed as text\",\"type\":\"upstream_error\"}}",
        )
        .expect("transformed Chat error envelope should parse");

        assert_eq!(parsed.0, "response.failed");
        assert_eq!(parsed.1["error"]["message"], "response failed as text");
    }

    #[test]
    fn completed_json_tool_step_preserves_the_existing_continuation_budget() {
        let mut context = context("recovery-json-tool-step", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 1);
        let tracked = observe_next_continuation(&mut context);
        observe_responses_turn_json(
            &serde_json::json!({
                "status":"completed",
                "output":[{"type":"function_call","id":"item-1","call_id":"call-1","name":"shell","arguments":"{}"}]
            }),
            &context,
        );
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.submitted, 1);
        assert!(state.tracked.is_some());
        drop(states);
        drop(tracked);
        assert_eq!(reserve_recovery(&context), Some(2));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn non_desktop_requests_are_never_reserved() {
        let mut context = context("recovery-cli", 3);
        context.desktop_eligible = false;
        assert_eq!(reserve_recovery(&context), None);
    }

    #[test]
    fn cancelled_request_drop_clears_crash_evidence() {
        let context = context("recovery-cancel-drop", 3);
        mark_turn_completed(&context.desktop_thread_id);
        let tracked = track_turn(&context);
        assert_eq!(
            recovery_states()
                .lock()
                .unwrap()
                .get(&context.desktop_thread_id)
                .unwrap()
                .phase,
            RecoveryPhase::ActiveRequest
        );
        drop(tracked);
        assert!(!recovery_states()
            .lock()
            .unwrap()
            .contains_key(&context.desktop_thread_id));
    }

    #[test]
    fn scheduled_recovery_survives_stream_drop_and_new_user_turn_supersedes_it() {
        let context = context("recovery-scheduled-drop", 3);
        let tracked = track_turn(&context);
        assert_eq!(reserve_recovery(&context), Some(1));
        drop(tracked);
        assert!(recovery_is_active(&context));
        begin_turn(&context.desktop_thread_id, false);
        assert!(!recovery_is_active(&context));

        let mut newer = context.clone();
        newer.recovery_id = "newer-observed-request".to_string();
        assert_eq!(reserve_recovery(&newer), Some(1));
        assert!(!recovery_is_active(&context));
        assert!(recovery_is_active(&newer));
        assert_eq!(finish_reserved_recovery(&context, true), 0);
        assert!(recovery_is_active(&newer));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn equal_timestamp_different_generation_cannot_reclaim_tracked_request() {
        let older = context("recovery-equal-observation", 3);
        let mut newer = older.clone();
        newer.recovery_id = "already-tracked-newer".to_string();
        let newer_guard = track_turn(&newer);
        let older_guard = track_turn(&older);
        assert!(!older_guard.armed);
        assert_eq!(
            recovery_states()
                .lock()
                .unwrap()
                .get(&newer.desktop_thread_id)
                .unwrap()
                .tracked
                .as_ref()
                .unwrap()
                .recovery_id,
            newer.recovery_id
        );
        drop(older_guard);
        drop(newer_guard);
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_desktop_submission_has_a_bounded_acknowledgement_and_consumes_attempt() {
        let context = context("recovery-total-ready-deadline", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let started = tokio::time::Instant::now();
        run_turn_recovery(
            context.clone(),
            "test_hanging_desktop",
            1,
            |context, _| {
                assert!(authorize_reserved_recovery(&context));
                futures::future::pending::<
                    Result<crate::codex_desktop::CodexContinuationResult, String>,
                >()
            },
            |_, _| true,
        )
        .await;
        assert_eq!(
            started.elapsed(),
            continuation_backoff(1)
                + DESKTOP_READY_TIMEOUT
                + crate::codex_desktop::CODEX_CONTINUATION_ACK_TIMEOUT
        );
        assert!(!recovery_is_active(&context));
        assert_eq!(reserve_recovery(&context), None);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn late_desktop_commit_keeps_its_acknowledgement_window() {
        let commit_started = AtomicBool::new(false);
        let readiness_deadline = tokio::time::Instant::now() + DESKTOP_READY_TIMEOUT;
        let result = await_desktop_continuation(
            async {
                tokio::time::sleep_until(readiness_deadline - Duration::from_secs(1)).await;
                commit_started.store(true, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_secs(2)).await;
                "new-turn-id"
            },
            readiness_deadline,
            || commit_started.load(Ordering::Relaxed),
        )
        .await;
        assert_eq!(result, Some("new-turn-id"));
    }

    #[tokio::test(start_paused = true)]
    async fn manual_turn_during_readiness_reports_cancellation_and_preserves_the_newer_turn() {
        crate::usage_events::take_test_stream_activities();
        let context = context("readiness-manual-turn", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        let mut newer = context.clone();
        newer.recovery_id = "readiness-newer-user-turn".into();
        newer.observed_at_ms += 1;
        let calls = std::sync::atomic::AtomicU32::new(0);
        let prepare = run_turn_recovery_with_deadline_reporter(
            context.clone(),
            "response_failed",
            1,
            |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: false,
                    mutation_attempted: false,
                    usage_limit_deferred: false,
                    turn_id: None,
                    debug_port: None,
                    target_id: None,
                    message: "Codex Desktop request client was not found".into(),
                }))
            },
            |_, _| true,
            |_, _, _, _| panic!("a newer user turn is a cancellation, not a readiness deadline"),
        );
        let manual_turn = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            begin_turn(&newer.desktop_thread_id, false);
            track_turn(&newer).hand_off_to_stream();
        };
        tokio::join!(prepare, manual_turn);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!recovery_is_active(&context));
        {
            let states = recovery_states().lock().unwrap();
            let state = states.get(&newer.desktop_thread_id).unwrap();
            assert_eq!(state.phase, RecoveryPhase::ActiveRequest);
            assert_eq!(state.submitted, 0);
            assert_eq!(
                state.tracked.as_ref().unwrap().recovery_id,
                newer.recovery_id
            );
        }
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_cancelled");
        assert_eq!(events[0].attempt, 1);
        assert_eq!(
            events[0].reason_class.as_deref(),
            Some("turn_activity_changed")
        );
        mark_turn_completed(&newer.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_deadline_preserves_last_redacted_blocker_without_spending_attempt() {
        let context = context("recovery-readiness-blocker", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let calls = std::sync::atomic::AtomicU32::new(0);
        let mut diagnostics = Vec::new();
        run_turn_recovery_with_deadline_reporter(
            context.clone(),
            "test_readiness_blocker",
            1,
            |_, _| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if call == 0 {
                        Ok(crate::codex_desktop::CodexContinuationResult {
                            submitted: false,
                            mutation_attempted: false,
                            usage_limit_deferred: false,
                            turn_id: None,
                            debug_port: None,
                            target_id: None,
                            message: "Codex Desktop request client was not found".into(),
                        })
                    } else {
                        futures::future::pending().await
                    }
                }
            },
            |_, _| true,
            |_, attempt, commit_started, blocker| {
                diagnostics.push((attempt, commit_started, blocker));
            },
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            diagnostics,
            vec![(1, false, "desktop_request_client_unavailable")]
        );
        assert!(!recovery_is_active(&context));
        assert_eq!(reserve_recovery(&context), Some(1));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn readiness_diagnostics_are_static_and_do_not_serialize_arbitrary_errors() {
        for (message, expected) in [
            (
                "Codex compatibility layer is not ready",
                "compatibility_runtime_unavailable",
            ),
            (
                "The interrupted Codex thread is still active",
                "thread_active",
            ),
            ("The Codex turn is still active", "latest_turn_active"),
            (
                "The usage-limited Codex turn is still active",
                "latest_turn_active",
            ),
            (
                "The latest Codex turn is inprogress",
                "latest_turn_not_recoverable",
            ),
            (
                "The latest Codex turn is completed",
                "latest_turn_not_recoverable",
            ),
            (
                "The latest Codex turn is no longer a verified blocking failure",
                "latest_turn_not_recoverable",
            ),
            (
                "The latest Codex turn is REDACTED arbitrary status text",
                "latest_turn_not_recoverable",
            ),
            (
                "REDACTED arbitrary error containing still active",
                "desktop_readiness_unknown",
            ),
            (
                "The latest Codex turn was interrupted without a recoverable error",
                "interrupted_error_unrecognized",
            ),
            (
                "The latest Codex turn needs a user action",
                "permanent_thread_error",
            ),
            (
                "The user changed or stopped the Codex thread before continuation",
                "thread_changed_or_cancelled",
            ),
            (
                "Codex returned a different thread",
                "thread_identity_changed",
            ),
            (
                "The interrupted Codex thread changed model",
                "thread_model_changed",
            ),
            (
                "failed to connect CDP websocket: REDACTED transport details",
                "desktop_connection_unavailable",
            ),
            (
                "No Codex Desktop page target was found on CDP port REDACTED",
                "desktop_target_unavailable",
            ),
            (
                "REDACTED arbitrary renderer details",
                "desktop_readiness_unknown",
            ),
        ] {
            assert_eq!(desktop_readiness_blocker(message), expected);
            assert!(!desktop_readiness_blocker(message).contains("REDACTED"));
        }
    }

    #[test]
    fn interrupted_resume_defers_when_readiness_races_a_new_active_thread() {
        let active = Ok(crate::codex_desktop::CodexContinuationResult {
            submitted: false,
            mutation_attempted: false,
            usage_limit_deferred: false,
            turn_id: None,
            debug_port: None,
            target_id: None,
            message: "The interrupted Codex thread is still active".into(),
        });
        let (epoch, operation) = owner_test_operation("interrupted-active");
        assert_eq!(
            finish_ribbon_attempt(&operation, None, Some(active.clone())),
            (UsageLimitResumeOutcome::Deferred, "thread_active")
        );
        assert!(read_owner_continuation_receipt(&operation.operation_id).is_none());
        let OwnerContinuationReservation::Reserved(retry) =
            reserve_owner_continuation(&epoch, &operation.base_turn_id, "interrupted-retry")
                .unwrap()
        else {
            panic!("a positive no-send must not block the next explicit click");
        };

        let terminal = Ok(crate::codex_desktop::CodexContinuationResult {
            message: "The latest Codex turn is completed".into(),
            ..active.unwrap()
        });
        assert_eq!(
            finish_ribbon_attempt(&retry, None, Some(terminal)),
            (UsageLimitResumeOutcome::Skipped, "turn_changed")
        );
        cleanup_owner_test(&epoch);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_distinguishes_active_thread_from_unrecoverable_latest_turn() {
        for (name, message, expected) in [
            (
                "recovery-active-thread-diagnostic",
                "The interrupted Codex thread is still active",
                "thread_active",
            ),
            (
                "recovery-latest-turn-diagnostic",
                "The latest Codex turn is completed",
                "latest_turn_not_recoverable",
            ),
        ] {
            let context = exact_usage_limit_context(name, 1);
            assert_eq!(reserve_recovery(&context), Some(1));
            let started = tokio::time::Instant::now();
            let mut diagnostics = Vec::new();
            run_turn_recovery_with_deadline_reporter(
                context.clone(),
                "test_desktop_state_diagnostic",
                1,
                |_, _| {
                    std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                        submitted: false,
                        mutation_attempted: false,
                        usage_limit_deferred: false,
                        turn_id: None,
                        debug_port: None,
                        target_id: None,
                        message: message.into(),
                    }))
                },
                |_, _| true,
                |_, attempt, commit_started, blocker| {
                    diagnostics.push((attempt, commit_started, blocker));
                },
            )
            .await;
            assert_eq!(started.elapsed(), DESKTOP_READY_TIMEOUT);
            assert_eq!(diagnostics, vec![(1, false, expected)]);
            assert_eq!(reserve_recovery(&context), Some(1));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn checks_the_exact_active_turn_once_after_the_readiness_deadline() {
        for (name, settles) in [
            ("recovery-exact-active-late-idle", true),
            ("recovery-exact-active-still-busy", false),
        ] {
            let context = exact_usage_limit_context(name, 1);
            assert_eq!(reserve_recovery(&context), Some(1));
            let started = tokio::time::Instant::now();
            let recheck_at = DESKTOP_READY_TIMEOUT + DESKTOP_LATE_IDLE_DELAY;
            let mut late_checks = 0;
            let mut diagnostics = Vec::new();
            run_turn_recovery_with_deadline_reporter(
                context.clone(),
                "response_failed",
                1,
                |candidate, attempt| {
                    assert_eq!(candidate.recovery_id, context.recovery_id);
                    assert_eq!(candidate.desktop_turn_id, context.desktop_turn_id);
                    assert_eq!(attempt, 1);
                    let elapsed = started.elapsed();
                    let late = elapsed >= DESKTOP_READY_TIMEOUT;
                    if late {
                        assert_eq!(elapsed, recheck_at);
                        late_checks += 1;
                    }
                    let submitted = late && settles;
                    if submitted {
                        assert!(authorize_reserved_recovery(&candidate));
                    }
                    std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                        submitted,
                        mutation_attempted: submitted,
                        usage_limit_deferred: false,
                        turn_id: submitted.then(|| "continued-turn".to_string()),
                        debug_port: None,
                        target_id: None,
                        message: if submitted {
                            "Continuation submitted to the interrupted Codex thread"
                        } else {
                            DESKTOP_EXACT_TURN_ACTIVE
                        }
                        .into(),
                    }))
                },
                |_, _| true,
                |_, attempt, commit_started, blocker| {
                    diagnostics.push((attempt, commit_started, blocker));
                },
            )
            .await;
            assert_eq!(started.elapsed(), recheck_at);
            assert_eq!(late_checks, 1);
            assert!(!recovery_is_active(&context));
            if settles {
                assert!(diagnostics.is_empty());
                assert_eq!(reserve_recovery(&context), None);
            } else {
                assert_eq!(diagnostics, vec![(1, false, "thread_active")]);
                assert_eq!(reserve_recovery(&context), Some(1));
            }
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refuses_a_replaced_base_turn_without_polling_or_charging() {
        let context = exact_usage_limit_context("recovery-replaced-base-turn", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let mut checks = 0;
        run_turn_recovery_with_deadline_reporter(
            context.clone(),
            "response_failed",
            1,
            |_, _| {
                checks += 1;
                std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: false,
                    mutation_attempted: false,
                    usage_limit_deferred: false,
                    turn_id: None,
                    debug_port: None,
                    target_id: None,
                    message: DESKTOP_HEAD_CHANGED.into(),
                }))
            },
            |_, _| true,
            |_, _, _, _| panic!("a replaced base turn is a cancellation"),
        )
        .await;
        assert_eq!(checks, 1);
        assert!(!recovery_is_active(&context));
        assert_eq!(reserve_recovery(&context), Some(1));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_reports_real_cdp_command_timeout_without_consuming_attempt() {
        let context = context("recovery-cdp-command-timeout-diagnostic", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let mut diagnostics = Vec::new();
        run_turn_recovery_with_deadline_reporter(
            context.clone(),
            "test_cdp_command_timeout_diagnostic",
            1,
            |_, _| {
                std::future::ready(Err(
                    "timed out waiting for CDP command Runtime.enable".into()
                ))
            },
            |_, _| true,
            |_, attempt, commit_started, blocker| {
                diagnostics.push((attempt, commit_started, blocker))
            },
        )
        .await;
        assert_eq!(diagnostics, vec![(1, false, "desktop_command_timeout")]);
        assert_eq!(reserve_recovery(&context), Some(1));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn readiness_diagnostics_classify_actual_cdp_producer_templates() {
        for (message, expected) in [
            ("port 9229: failed to list CDP targets: REDACTED", "desktop_target_unavailable"),
            ("timed out waiting for CDP command Runtime.enable", "desktop_command_timeout"),
            ("failed to send CDP command Runtime.evaluate: REDACTED", "desktop_connection_unavailable"),
            ("CDP websocket closed before Runtime.evaluate response", "desktop_connection_unavailable"),
            ("failed to read CDP message: REDACTED", "desktop_connection_unavailable"),
            ("failed to parse CDP message: REDACTED", "desktop_protocol_error"),
            ("CDP command Runtime.evaluate failed: REDACTED", "desktop_protocol_error"),
            ("target REDACTED: CDP evaluation failed: REDACTED", "desktop_evaluation_failed"),
            ("target REDACTED: CDP continuation commit failed: REDACTED", "desktop_evaluation_failed"),
            ("target REDACTED: continuation is still pending; no second submission was attempted", "desktop_preparation_unresponsive"),
            ("No Codex Desktop CDP target was found", "desktop_target_unavailable"),
            ("Codex did not confirm loading the recoverable chat", "thread_load_unconfirmed"),
            ("target REDACTED: This Codex renderer does not have a current loadable chat", "observation_unavailable"),
            ("The Codex thread could not be confirmed", "observation_unavailable"),
            ("The Codex thread is not ready for continuation", "observation_unavailable"),
            ("REDACTED arbitrary renderer details", "desktop_readiness_unknown"),
        ] {
            assert_eq!(desktop_readiness_blocker(message), expected, "{message}");
            assert!(!desktop_readiness_blocker(message).contains("REDACTED"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn read_only_desktop_preparation_timeout_does_not_consume_an_attempt() {
        let context = context("recovery-read-only-deadline", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let started = tokio::time::Instant::now();
        run_turn_recovery(
            context.clone(),
            "test_hanging_read_only_preparation",
            1,
            |_, _| {
                futures::future::pending::<
                    Result<crate::codex_desktop::CodexContinuationResult, String>,
                >()
            },
            |_, _| true,
        )
        .await;
        assert_eq!(
            started.elapsed(),
            continuation_backoff(1) + DESKTOP_READY_TIMEOUT
        );
        assert!(!recovery_is_active(&context));
        assert_eq!(reserve_recovery(&context), Some(1));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn definite_renderer_refusal_returns_to_preparation_without_spending_budget() {
        let context = context("recovery-definite-renderer-refusal", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let calls = std::sync::atomic::AtomicU32::new(0);
        run_turn_recovery(
            context.clone(),
            "test_definite_renderer_refusal",
            1,
            |context, _| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 0 {
                    assert!(authorize_reserved_recovery(&context));
                } else {
                    let phase = recovery_states()
                        .lock()
                        .unwrap()
                        .get(&context.desktop_thread_id)
                        .unwrap()
                        .phase;
                    assert_eq!(
                        phase,
                        RecoveryPhase::ReservedRecovery,
                        "a positive no-mutation result must release the committing phase"
                    );
                    begin_turn(&context.desktop_thread_id, true);
                    assert_eq!(
                        recovery_states()
                            .lock()
                            .unwrap()
                            .get(&context.desktop_thread_id)
                            .unwrap()
                            .submitted,
                        0
                    );
                    cancel_reserved_recovery(&context);
                }
                std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: false,
                    mutation_attempted: false,
                    usage_limit_deferred: false,
                    turn_id: None,
                    debug_port: None,
                    target_id: None,
                    message: "renderer positively refused before mutation".into(),
                }))
            },
            |_, _| true,
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(reserve_recovery(&context), Some(1));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_commit_acknowledgement_consumes_once_without_retrying_submission() {
        let context = context("recovery-commit-ack-disconnect", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let calls = std::sync::atomic::AtomicU32::new(0);
        run_turn_recovery(
            context.clone(),
            "test_commit_ack_disconnect",
            1,
            |context, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(authorize_reserved_recovery(&context));
                std::future::ready(Err("simulated commit acknowledgement disconnect".into()))
            },
            |_, _| true,
        )
        .await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a potentially accepted mutation must not be submitted again"
        );
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.submitted, 1);
        assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
        drop(states);
        assert_eq!(reserve_recovery(&context), None);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn precommit_connection_error_retries_preparation_without_spending_an_attempt() {
        let context = context("recovery-precommit-connection-error", 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        let calls = std::sync::atomic::AtomicU32::new(0);
        run_turn_recovery(
            context.clone(),
            "test_precommit_connection_error",
            1,
            |context, _| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 0 {
                    return std::future::ready(Err("simulated precommit connection error".into()));
                }
                assert_eq!(
                    recovery_states()
                        .lock()
                        .unwrap()
                        .get(&context.desktop_thread_id)
                        .unwrap()
                        .submitted,
                    0
                );
                assert!(authorize_reserved_recovery(&context));
                std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: true,
                    mutation_attempted: true,
                    usage_limit_deferred: false,
                    turn_id: None,
                    debug_port: None,
                    target_id: None,
                    message: "simulated successful continuation".into(),
                }))
            },
            |_, _| true,
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.submitted, 1);
        assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
        drop(states);
        assert_eq!(reserve_recovery(&context), None);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn reduced_live_budget_cancels_a_reserved_attempt_before_submission() {
        let mut context = context("recovery-live-budget-before-submit", 3);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 1);
        observe_next_continuation(&mut context).hand_off_to_stream();
        assert_eq!(reserve_recovery(&context), Some(2));
        let calls = std::sync::atomic::AtomicU32::new(0);
        run_turn_recovery(
            context.clone(),
            "test_reduced_live_budget",
            2,
            |_, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                    submitted: true,
                    mutation_attempted: true,
                    usage_limit_deferred: false,
                    turn_id: None,
                    debug_port: None,
                    target_id: None,
                    message: "simulated submission".into(),
                }))
            },
            |context, attempt| recovery_policy_allows_attempt(context, attempt, 1),
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        {
            let states = recovery_states().lock().unwrap();
            let retained = states.get(&context.desktop_thread_id).unwrap();
            assert_eq!(retained.submitted, 1);
            assert_eq!(retained.phase, RecoveryPhase::AwaitingContinuation);
        }
        begin_turn(&context.desktop_thread_id, true);
        let mut next = context.clone();
        next.recovery_id = "manual-continue-after-policy-cancellation".into();
        next.observed_at_ms += 1;
        next.max_recoveries = 1;
        let tracked = track_turn(&next);
        assert_eq!(
            reserve_recovery(&next),
            None,
            "cancelling an over-budget queued attempt must not reset the already-spent budget"
        );
        drop(tracked);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_recovery_rechecks_reduced_or_disabled_policy_before_another_submission() {
        for next_budget in [1, 0] {
            let mut context = context(&format!("recovery-live-policy-pending-{next_budget}"), 3);
            assert_eq!(reserve_recovery(&context), Some(1));
            assert!(authorize_reserved_recovery(&context));
            assert_eq!(finish_reserved_recovery(&context, true), 1);
            observe_next_continuation(&mut context).hand_off_to_stream();
            assert_eq!(reserve_recovery(&context), Some(2));
            let current_budget = std::sync::atomic::AtomicU32::new(3);
            let calls = std::sync::atomic::AtomicU32::new(0);
            run_turn_recovery(
                context.clone(),
                "test_live_policy_changed_while_pending",
                2,
                |_, _| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    current_budget.store(next_budget, std::sync::atomic::Ordering::SeqCst);
                    std::future::ready(Ok(crate::codex_desktop::CodexContinuationResult {
                        submitted: false,
                        mutation_attempted: false,
                        usage_limit_deferred: false,
                        turn_id: None,
                        debug_port: None,
                        target_id: None,
                        message: "simulated Desktop readiness wait".into(),
                    }))
                },
                |context, attempt| {
                    recovery_policy_allows_attempt(
                        context,
                        attempt,
                        current_budget.load(std::sync::atomic::Ordering::SeqCst),
                    )
                },
            )
            .await;
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let states = recovery_states().lock().unwrap();
            let retained = states.get(&context.desktop_thread_id).unwrap();
            assert_eq!(retained.submitted, 1);
            assert_eq!(retained.phase, RecoveryPhase::AwaitingContinuation);
            drop(states);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn policy_cancellation_cannot_erase_a_newer_generation() {
        let old = context("recovery-policy-cancel-generation", 3);
        assert_eq!(reserve_recovery(&old), Some(1));
        let mut newer = old.clone();
        newer.recovery_id = "newer-live-generation".into();
        newer.observed_at_ms += 1;
        let tracked = track_turn(&newer);
        cancel_reserved_recovery(&old);
        let states = recovery_states().lock().unwrap();
        let state = states.get(&newer.desktop_thread_id).unwrap();
        assert_eq!(state.phase, RecoveryPhase::ActiveRequest);
        assert_eq!(
            state.tracked.as_ref().unwrap().recovery_id,
            newer.recovery_id
        );
        drop(states);
        drop(tracked);
    }

    #[test]
    fn old_crash_ledgers_without_a_phase_keep_their_interrupted_request_semantics() {
        let context = context("recovery-old-ledger-phase", 3);
        let value = serde_json::json!({
            "configScope":"test-scope", "savedAt":1,
            "turns":[{"context":context,"submitted":1}]
        });
        let ledger: RecoveryLedger = serde_json::from_value(value).unwrap();
        assert_eq!(ledger.turns[0].phase, RecoveryPhase::Idle);
        assert_eq!(ledger.turns[0].submitted, 1);
    }

    #[test]
    fn crash_ledger_is_scoped_recent_and_preserves_budget_without_request_body() {
        let context = context("recovery-ledger", 2);
        let mut states = HashMap::new();
        states.insert(
            context.desktop_thread_id.clone(),
            RecoveryState {
                submitted: 1,
                phase: RecoveryPhase::ActiveRequest,
                tracked: Some(context),
                ..RecoveryState::default()
            },
        );
        let mut ledger = ledger_from_states(&states);
        ledger.config_scope = "scope-a".to_string();
        ledger.saved_at = 1_000;
        let encoded = serde_json::to_string(&ledger).unwrap();
        let decoded: RecoveryLedger = serde_json::from_str(&encoded).unwrap();
        assert!(ledger_is_current(&decoded, "scope-a", 1_100));
        assert!(!ledger_is_current(&decoded, "scope-b", 1_100));
        assert!(!ledger_is_current(&decoded, "scope-a", 999));
        assert!(!ledger_is_current(&decoded, "scope-a", 1_901));
        assert_eq!(decoded.turns[0].submitted, 1);
        assert_eq!(decoded.turns[0].thread_id(), Some("recovery-ledger"));
        assert!(!encoded.contains("input"));
        assert!(!encoded.contains("headers"));
    }

    #[test]
    fn routed_provider_diagnostics_do_not_replace_durable_configuration_binding() {
        let root = crate::provider::Provider::with_id(
            "router-root".to_string(),
            "router".to_string(),
            serde_json::json!({"routes":[{"id":"route-a","url":"https://example.test"}]}),
            None,
        );
        let mut context = context("recovery-router-binding", 3);
        context.durable_provider_id = root.id.clone();
        context.provider_id = "router-root::route::route-a".to_string();
        context.provider_fingerprint = provider_fingerprint(&root);
        assert!(durable_provider_matches(&context, &root));
        let mut changed = root.clone();
        changed.settings_config["routes"][0]["url"] = serde_json::json!("https://changed.test");
        assert!(!durable_provider_matches(&context, &changed));
        changed.id = "another-root".to_string();
        assert!(!durable_provider_matches(&context, &changed));
    }

    #[test]
    fn recovery_polling_reuses_provider_digest_until_sqlite_revision_changes() {
        for model_count in [1, 4096] {
            let db = Arc::new(Database::memory().unwrap());
            let models = (0..model_count)
                .map(|index| serde_json::json!({"model": format!("model-{index}")}))
                .collect::<Vec<_>>();
            let provider = crate::provider::Provider::with_id(
                "recovery-provider".to_string(),
                "Recovery provider".to_string(),
                serde_json::json!({"modelCatalog": {"models": models}}),
                None,
            );
            db.save_provider("codex", &provider).unwrap();
            let provider = db
                .get_provider_by_id(&provider.id, "codex")
                .unwrap()
                .unwrap();
            let mut context = context("recovery-polling-revision", 3);
            context.durable_provider_id = provider.id.clone();
            context.provider_fingerprint = provider_fingerprint(&provider);
            PROVIDER_FINGERPRINT_CALLS.with(|calls| calls.set(0));
            RECOVERY_PROVIDER_ROW_LOOKUPS.with(|calls| calls.set(0));
            let binding = Arc::new(RecoveryProviderBinding::new(Arc::downgrade(&db)));
            let submit_binding = Arc::clone(&binding);

            for _ in 0..=240 {
                assert!(binding.is_current(&context, 3, Some(3)));
            }
            assert!(submit_binding.is_current(&context, 3, Some(3)));
            assert!(!binding.is_current(&context, 3, Some(2)));
            assert!(!binding.is_current(&context, 3, None));
            db.set_setting("test-recovery-unrelated", "changed")
                .unwrap();
            assert!(binding.is_current(&context, 3, Some(3)));
            assert_eq!(RECOVERY_PROVIDER_ROW_LOOKUPS.with(|calls| calls.get()), 1);
            assert_eq!(PROVIDER_FINGERPRINT_CALLS.with(|calls| calls.get()), 1);

            let mut edited = provider.clone();
            edited.settings_config["modelCatalog"]["models"][0]["model"] =
                serde_json::json!("replacement-model");
            db.save_provider("codex", &edited).unwrap();
            assert!(!submit_binding.is_current(&context, 3, Some(3)));
            assert_eq!(PROVIDER_FINGERPRINT_CALLS.with(|calls| calls.get()), 2);

            db.save_provider("codex", &provider).unwrap();
            assert!(binding.is_current(&context, 3, Some(3)));
            assert_eq!(PROVIDER_FINGERPRINT_CALLS.with(|calls| calls.get()), 3);
            db.delete_provider("codex", &provider.id).unwrap();
            assert!(!submit_binding.is_current(&context, 3, Some(3)));
            assert_eq!(RECOVERY_PROVIDER_ROW_LOOKUPS.with(|calls| calls.get()), 4);
            assert_eq!(PROVIDER_FINGERPRINT_CALLS.with(|calls| calls.get()), 3);
        }
    }

    #[test]
    #[serial_test::serial]
    fn startup_restores_valid_router_budget_and_preserves_new_live_requests() {
        let _home = crate::config::TestHomeGuard::new();
        let db = crate::database::Database::memory().unwrap();
        let root = crate::provider::Provider::with_id(
            "restore-router-root".into(),
            "router".into(),
            serde_json::json!({"routes":[{"id":"route-a"}]}),
            None,
        );
        db.save_provider("codex", &root).unwrap();
        let mut valid = context("restore-router-valid", 3);
        valid.provider_id = "restore-router-root::route::route-a".into();
        valid.durable_provider_id = root.id.clone();
        valid.provider_fingerprint = provider_fingerprint(&root);
        let mut changed = valid.clone();
        changed.desktop_thread_id = "restore-router-changed".into();
        changed.provider_fingerprint = "old-configuration".into();
        let mut newer = valid.clone();
        newer.desktop_thread_id = "restore-router-new-live".into();
        newer.recovery_id = "new-live-generation".into();
        let tracked = track_turn(&newer);
        let mut old = newer.clone();
        old.recovery_id = "previous-process-generation".into();
        let ledger = RecoveryLedger {
            version: RECOVERY_LEDGER_VERSION,
            continuations: Vec::new(),
            config_scope: crate::process_identity::config_scope_fingerprint(),
            saved_at: chrono::Utc::now().timestamp(),
            turns: vec![
                PersistedTurn {
                    commit_charged: false,
                    terminal_failure: None,
                    context: Some(valid.clone()),
                    submitted: 1,
                    phase: RecoveryPhase::Idle,
                },
                PersistedTurn {
                    commit_charged: false,
                    terminal_failure: None,
                    context: Some(changed.clone()),
                    submitted: 0,
                    phase: RecoveryPhase::Idle,
                },
                PersistedTurn {
                    commit_charged: false,
                    terminal_failure: None,
                    context: Some(old),
                    submitted: 0,
                    phase: RecoveryPhase::Idle,
                },
            ],
        };
        restore_ledger(Some(ledger), 2, &db);
        assert!(recovery_reserved_for_test(&valid.desktop_thread_id));
        assert!(!recovery_reserved_for_test(&changed.desktop_thread_id));
        let states = recovery_states().lock().unwrap();
        let restored = states.get(&valid.desktop_thread_id).unwrap();
        assert_eq!(restored.submitted, 1);
        assert_eq!(restored.tracked.as_ref().unwrap().max_recoveries, 2);
        assert_eq!(
            states
                .get(&newer.desktop_thread_id)
                .unwrap()
                .tracked
                .as_ref()
                .unwrap()
                .recovery_id,
            newer.recovery_id
        );
        drop(states);
        assert!(authorize_reserved_recovery(&valid));
        finish_reserved_recovery(&valid, true);
        assert_eq!(
            reserve_recovery(&TurnRecoveryContext {
                max_recoveries: 2,
                ..valid.clone()
            }),
            None
        );
        mark_turn_completed(&valid.desktop_thread_id);
        drop(tracked);
    }

    #[tokio::test]
    async fn late_old_stream_terminal_cannot_clear_or_reserve_newer_request() {
        for terminal in [
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"old done\"}]}]}}\n\n",
            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_error\"}}}\n\n",
        ] {
            let mut old = context("recovery-old-late-terminal", 3);
            old.observed_at_ms = 100;
            let old_stream = observe_responses_turn_stream(futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(terminal))]), old.clone());
            let mut newer = old.clone();
            newer.recovery_id = "new-request-generation".to_string();
            newer.observed_at_ms = 200;
            let tracked = track_turn(&newer);
            old_stream.collect::<Vec<_>>().await;
            let states = recovery_states().lock().unwrap();
            let state = states.get(&newer.desktop_thread_id).unwrap();
            assert_eq!(
                state.tracked.as_ref().unwrap().recovery_id,
                newer.recovery_id
            );
            assert_eq!(state.phase, RecoveryPhase::ActiveRequest);
            drop(states);
            drop(tracked);
        }
    }

    #[tokio::test]
    async fn completed_terminal_followed_by_transport_teardown_does_not_resume() {
        let context = context("recovery-completed-teardown", 3);
        let completed = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}]}}\n\n";
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from(completed)),
            Err(std::io::Error::other("connection teardown")),
        ]);
        let output = observe_responses_turn_stream(stream, context.clone())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(output.len(), 2);
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        assert!(!recovery_states()
            .lock()
            .unwrap()
            .contains_key(&context.desktop_thread_id));
    }

    #[test]
    fn final_mixed_line_ending_stream_failure_is_not_lost_to_a_later_frame() {
        let wire = concat!(
            "event:response.created\r\n",
            "data:{\"type\":\"response.created\"}\r\n\n",
            "event:response.failed\n",
            "data:{\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_api_key\"}}}\n\r\n",
            "event:response.completed\n",
            "data:{\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        for size in [1, 7, wire.len()] {
            let mut inspection = RecoverySseInspection::default();
            let decision = wire
                .as_bytes()
                .chunks(size)
                .find_map(|chunk| inspection.inspect_chunk(chunk).unwrap());
            // Authentication is blocking but cannot trigger automatic replay.
            assert_eq!(
                decision,
                Some(RecoveryDecision::Manual),
                "chunk size {size}"
            );
        }
    }

    #[tokio::test]
    async fn oversized_sse_event_passes_through_but_cannot_authorize_recovery() {
        let mut context = context("recovery-oversized-sse", 2);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_recovery_commit_for_test(&context));
        begin_turn(&context.desktop_thread_id, true);
        context.observed_at_ms += 1;
        context.recovery_id.push_str("-continued");

        // The frame remains unterminated. Its uninspected tail could have
        // carried a permanent terminal error; EOF must not queue continue.
        let frames = [
            Bytes::from_static(b"event: response.failed\ndata: {\"padding\":\""),
            Bytes::from(vec![b'x'; MAX_RECOVERY_SSE_FRAME_BYTES / 2]),
            Bytes::from(vec![b'x'; MAX_RECOVERY_SSE_FRAME_BYTES / 2]),
        ];
        let output = observe_responses_turn_stream(
            futures::stream::iter(frames.clone().map(Ok)),
            context.clone(),
        )
        .collect::<Vec<_>>()
        .await;

        assert_eq!(
            output.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
            frames
        );
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.phase, RecoveryPhase::AwaitingContinuation);
        assert_eq!(state.submitted, 1);
        drop(states);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn sse_inspection_budget_is_per_frame_and_supports_split_crlf() {
        let context = context("recovery-bounded-sse-frames", 3);
        let prefix = Bytes::from(": heartbeat\n\n".repeat(MAX_RECOVERY_SSE_FRAME_BYTES / 10));
        assert!(prefix.len() > MAX_RECOVERY_SSE_FRAME_BYTES);
        let frames = [
            prefix,
            Bytes::from_static(b"event: response.failed\r\n"),
            Bytes::from_static(b"data: {\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"overloaded_error\"}}}\r\n\r"),
            Bytes::from_static(b"\n"),
        ];
        let output = observe_responses_turn_stream(
            futures::stream::iter(frames.clone().map(Ok)),
            context.clone(),
        )
        .collect::<Vec<_>>()
        .await;
        assert_eq!(
            output.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
            frames
        );
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn overload_after_tool_output_and_eof_after_text_reserve_continuations() {
        let tool_overload = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"item-1\",\"call_id\":\"call-1\",\"name\":\"shell\",\"arguments\":\"{}\"}}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"type\":\"overloaded_error\"}}}\n\n",
        );
        let text_eof = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial result\"}\n\n";
        for (session, bytes) in [
            ("recovery-tool-overload", tool_overload),
            ("recovery-text-eof", text_eof),
        ] {
            let context = context(session, 3);
            let stream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(bytes))]);
            let output = observe_responses_turn_stream(stream, context.clone())
                .collect::<Vec<_>>()
                .await;
            assert_eq!(output.len(), 1);
            assert!(recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn successful_tool_step_preserves_budget_and_crash_evidence_for_the_tool_loop() {
        let mut context = context("recovery-tool-budget", 2);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        finish_reserved_recovery(&context, true);
        let tracked = observe_next_continuation(&mut context);
        mark_observed_tool_step_completed(&context);
        drop(tracked);
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.submitted, 1);
        assert!(state.tracked.is_some());
        assert_eq!(state.phase, RecoveryPhase::ToolStepComplete);
        drop(states);
        observe_next_continuation(&mut context).hand_off_to_stream();
        assert_eq!(reserve_recovery(&context), Some(2));
        assert!(authorize_reserved_recovery(&context));
        finish_reserved_recovery(&context, true);
        begin_turn(&context.desktop_thread_id, true);
        assert_eq!(reserve_recovery(&context), None);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn late_old_failure_cannot_replace_newer_inactive_tool_step_evidence() {
        let mut old = context("recovery-inactive-newer-tool-step", 3);
        old.observed_at_ms = 100;
        let mut newer = old.clone();
        newer.recovery_id = "newer-tool-step".into();
        newer.observed_at_ms = 200;
        let tracked = track_turn(&newer);
        mark_observed_tool_step_completed(&newer);
        assert_eq!(reserve_recovery(&old), None);
        let states = recovery_states().lock().unwrap();
        let state = states.get(&newer.desktop_thread_id).unwrap();
        assert_eq!(
            state.tracked.as_ref().unwrap().recovery_id,
            newer.recovery_id
        );
        assert_eq!(state.phase, RecoveryPhase::ToolStepComplete);
        drop(states);
        drop(tracked);
        mark_turn_completed(&newer.desktop_thread_id);
    }

    #[test]
    fn request_failure_recovery_accepts_transport_capacity_and_server_errors_only() {
        use super::super::error::ProxyError;
        for error in [
            ProxyError::ForwardFailed("reset".into()),
            ProxyError::Timeout("first byte".into()),
            ProxyError::UpstreamError {
                status: 429,
                body: Some(r#"{"error":{"type":"rate_limit_exceeded"}}"#.into()),
            },
            ProxyError::UpstreamError {
                status: 503,
                body: Some(r#"{"error":{"type":"overloaded_error"}}"#.into()),
            },
            ProxyError::UpstreamError {
                status: 503,
                body: Some("Our servers are currently overloaded. Please try again later.".into()),
            },
            ProxyError::UpstreamError {
                status: 502,
                body: Some(String::new()),
            },
        ] {
            assert!(forward_error_is_recoverable(&error));
        }
        for error in [
            ProxyError::ResponsePending("unknown running result".into()),
            ProxyError::RequestHealthBlocked("review".into()),
            ProxyError::AuthError("expired".into()),
            ProxyError::UpstreamError {
                status: 429,
                body: Some(r#"{"error":{"type":"insufficient_quota"}}"#.into()),
            },
            ProxyError::UpstreamError {
                status: 429,
                body: Some("Daily quota exhausted. Our servers are currently overloaded.".into()),
            },
            ProxyError::UpstreamError {
                status: 503,
                body: Some("Daily usage limit reached.".into()),
            },
            ProxyError::UpstreamError {
                status: 500,
                body: Some(r#"{"error":{"code":"invalid_api_key"}}"#.into()),
            },
            ProxyError::UpstreamError {
                status: 400,
                body: None,
            },
        ] {
            assert!(!forward_error_is_recoverable(&error));
        }
    }

    #[tokio::test]
    async fn terminal_period_usage_limits_are_deferred_for_manual_continuation() {
        use super::super::error::ProxyError;

        let raw_http = exact_usage_limit_context("deferred-raw-daily-limit", 3);
        let billing_http = exact_usage_limit_context("deferred-billing-daily-limit", 3);
        let normalized_http = exact_usage_limit_context("deferred-normalized-daily-limit", 3);
        let sse = exact_usage_limit_context("deferred-weekly-limit-sse", 3);
        let json = exact_usage_limit_context("deferred-monthly-limit-json", 3);
        let daily = serde_json::json!({
            "type": "usage_limit_reached",
            "code": "usage_limit_reached",
            "message": "Daily usage limit exceeded. The upstream provider's daily Codex allowance is exhausted.",
            "param": null,
            "upstream_reason": "DAILY_LIMIT_EXCEEDED"
        });
        for (context, status, body) in [
            (&raw_http, 403, "daily usage limit exceeded".to_owned()),
            (
                &billing_http,
                403,
                r#"{"error":{"message":"daily usage limit exceeded","type":"billing_error"}}"#
                    .to_owned(),
            ),
            (
                &normalized_http,
                429,
                serde_json::json!({"error": daily}).to_string(),
            ),
        ] {
            let error = ProxyError::UpstreamError {
                status,
                body: Some(body),
            };
            assert!(!forward_error_is_recoverable(&error));
            let tracking = track_turn(context);
            handle_recovery_forward_error(context.clone(), &error, "upstream_request_failed");
            drop(tracking);
        }

        let weekly = serde_json::json!({
            "type": "response.failed",
            "response": {"status": "failed", "error": {"code": "WEEKLY_LIMIT_EXCEEDED"}}
        });
        let frame = Bytes::from(format!("event: response.failed\ndata: {weekly}\n\n"));
        let stream = futures::stream::iter([Ok::<_, std::io::Error>(frame.clone())]);
        let output = observe_responses_turn_stream(stream, sse.clone())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(output[0].as_ref().unwrap(), &frame);

        let tracking = track_turn(&json);
        observe_responses_turn_json(
            &serde_json::json!({
                "status": "failed",
                "error": {"message": "Monthly usage limit reached."}
            }),
            &json,
        );
        drop(tracking);

        confirm_proxy_main_chats(&[&raw_http, &billing_http, &normalized_http, &sse, &json]);
        let candidates = usage_limit_resume_snapshot().unwrap();
        for context in [&raw_http, &billing_http, &normalized_http, &sse, &json] {
            let candidate = candidates
                .iter()
                .find(|(epoch, _)| epoch.thread_id == context.desktop_thread_id)
                .map(|(_, candidate)| candidate)
                .unwrap_or_else(|| panic!("missing candidate for {}", context.desktop_thread_id));
            assert_eq!(
                Some(&candidate.turn.turn_id),
                context.desktop_turn_id.as_ref()
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn chat_error_envelope_preserves_hard_usage_limit_for_manual_continuation() {
        let context = exact_usage_limit_context("deferred-chat-error-envelope", 3);
        let upstream = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
            b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"USAGE_LIMIT_EXCEEDED\",\"type\":\"upstream_error\",\"message\":\"Daily usage limit exceeded. The upstream provider's daily Codex allowance is exhausted.\"}}}\n\n",
        ))]);
        let converted =
            super::super::providers::openai_compat::create_chat_sse_stream_from_codex_responses(
                upstream,
                "gpt-test".to_string(),
            );

        let output = observe_responses_turn_stream(converted, context.clone())
            .collect::<Vec<_>>()
            .await;
        assert!(
            String::from_utf8_lossy(output[0].as_ref().unwrap()).contains("USAGE_LIMIT_EXCEEDED")
        );
        assert_eq!(
            output[1].as_ref().unwrap(),
            &Bytes::from_static(b"data: [DONE]\n\n")
        );

        confirm_proxy_main_chats(&[&context]);
        let candidates = usage_limit_resume_snapshot().unwrap();
        let candidate = candidates
            .iter()
            .find(|(epoch, _)| epoch.thread_id == context.desktop_thread_id)
            .map(|(_, candidate)| candidate)
            .expect("chat error envelope should create a usage-limit candidate");
        assert_eq!(
            candidate.turn.turn_id,
            context.desktop_turn_id.clone().unwrap()
        );
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn deferred_period_limits_require_the_current_exact_desktop_request() {
        use super::super::error::ProxyError;

        let unbound = context("deferred-unbound-limit", 3);
        let mut external = exact_usage_limit_context("deferred-external-limit", 3);
        external.desktop_eligible = false;
        let cancelled = exact_usage_limit_context("deferred-cancelled-request", 3);
        let superseded = exact_usage_limit_context("deferred-superseded-request", 3);
        let mut latest = superseded.clone();
        latest.desktop_turn_id = Some("newer-turn".into());
        latest.recovery_id = "newer-recovery".into();
        latest.observed_at_ms += 1;

        let error = ProxyError::UpstreamError {
            status: 403,
            body: Some("Daily usage limit exceeded.".into()),
        };
        let unbound_tracking = track_turn(&unbound);
        drop(track_turn(&cancelled));
        let superseded_tracking = track_turn(&superseded);
        let latest_tracking = track_turn(&latest);
        for context in [&unbound, &external, &cancelled, &superseded] {
            handle_recovery_forward_error(context.clone(), &error, "upstream_request_failed");
            assert!(usage_limit_resume_snapshot()
                .unwrap()
                .iter()
                .all(|(epoch, _)| epoch.thread_id != context.desktop_thread_id));
        }
        {
            let states = recovery_states().lock().unwrap();
            let current = states.get(&latest.desktop_thread_id).unwrap();
            assert_eq!(current.phase, RecoveryPhase::ActiveRequest);
            assert_eq!(
                current
                    .tracked
                    .as_ref()
                    .map(|tracked| tracked.recovery_id.as_str()),
                Some(latest.recovery_id.as_str())
            );
        }
        drop((unbound_tracking, superseded_tracking, latest_tracking));
    }

    #[test]
    fn request_failure_recovery_includes_retryable_http_timeouts_and_early_rejections() {
        use super::super::error::ProxyError;
        for status in [408, 425] {
            assert_eq!(
                forward_recovery_decision(
                    &ProxyError::UpstreamError { status, body: None },
                    "test",
                ),
                RecoveryDecision::Ignore,
                "HTTP {status} alone must not allow recovery when the body was unreadable"
            );
            for body in [
                Some(String::new()),
                Some("Temporary request timeout; try again later".into()),
            ] {
                assert!(
                    forward_error_is_recoverable(&ProxyError::UpstreamError { status, body }),
                    "HTTP {status} must retain the reconnect layer's transient classification"
                );
            }
            for body in [
                "Daily quota exhausted",
                "The user cancelled the request",
                "Response pending",
            ] {
                assert!(
                    !forward_error_is_recoverable(&ProxyError::UpstreamError {
                        status,
                        body: Some(body.into()),
                    }),
                    "HTTP {status} must not override permanent error precedence"
                );
            }
        }
    }

    #[test]
    fn new_user_turn_resets_budget_but_continuation_keeps_it() {
        let mut context = context("recovery-new-turn", 2);
        mark_turn_completed(&context.session_id);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 1);

        observe_next_continuation(&mut context).hand_off_to_stream();
        assert_eq!(reserve_recovery(&context), Some(2));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 2);

        begin_turn(&context.session_id, false);
        assert_eq!(reserve_recovery(&context), Some(1));
        finish_reserved_recovery(&context, false);
        mark_turn_completed(&context.session_id);
    }

    #[test]
    fn arriving_continuation_consumes_an_in_flight_reservation_once() {
        let mut context = context("recovery-arrival-race", 2);
        mark_turn_completed(&context.session_id);
        assert_eq!(reserve_recovery(&context), Some(1));

        assert!(authorize_reserved_recovery(&context));
        begin_turn(&context.session_id, true);
        assert_eq!(finish_reserved_recovery(&context, true), 1);
        observe_next_continuation(&mut context).hand_off_to_stream();
        assert_eq!(reserve_recovery(&context), Some(2));

        finish_reserved_recovery(&context, false);
        mark_turn_completed(&context.session_id);
    }

    #[test]
    fn manually_arriving_continuation_during_preparation_does_not_spend_automatic_budget() {
        let mut context = context("recovery-manual-during-preparation", 2);
        assert_eq!(reserve_recovery(&context), Some(1));
        let next = observe_next_continuation(&mut context);
        assert_eq!(
            recovery_states()
                .lock()
                .unwrap()
                .get(&context.desktop_thread_id)
                .unwrap()
                .submitted,
            0
        );
        assert_eq!(reserve_recovery(&context), Some(1));
        drop(next);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn response_pending_terminal_cannot_start_another_automatic_turn() {
        for payload in [
            serde_json::json!({"response":{"status":"failed","error":{"code":"response_pending","message":"The upstream operation may still be running"}}}),
            serde_json::json!({"error":{"code":"response_pending"}}),
        ] {
            assert_eq!(
                recovery_decision(
                    NativeResponsesTerminalDisposition::Failed,
                    "response.failed",
                    &payload,
                    NativeResponsesEvidence::default(),
                ),
                RecoveryDecision::Ignore,
                "an unknown still-running operation must not produce a second turn"
            );
        }
    }

    #[test]
    fn temporary_usage_limits_remain_recoverable_after_semantic_output() {
        use super::super::error::ProxyError;

        let error = serde_json::json!({
            "type": "usage_limit_reached",
            "message": "You've hit your usage limit. Please try again later."
        });
        let payload = serde_json::json!({"response": {"status": "failed", "error": error}});
        let evidence = NativeResponsesEvidence {
            has_final_message: true,
            valid_tool_calls: 1,
            ..NativeResponsesEvidence::default()
        };
        assert!(terminal_is_recoverable("response.failed", &payload));
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Failed,
                "response.failed",
                &payload,
                evidence,
            ),
            RecoveryDecision::Recover("response_failed")
        );
        assert!(forward_error_is_recoverable(&ProxyError::UpstreamError {
            status: 429,
            body: Some(serde_json::json!({"error": error}).to_string()),
        }));

        for (message, expected) in [
            (
                "Daily usage limit reached. Please try again later.",
                RecoveryDecision::DeferredUsageLimit,
            ),
            (
                "Weekly usage limit reached. Please retry later.",
                RecoveryDecision::DeferredUsageLimit,
            ),
            (
                "Monthly usage limit reached. Wait for the reset.",
                RecoveryDecision::DeferredUsageLimit,
            ),
            (
                "Usage limit reached; quota exhausted. Retry later.",
                RecoveryDecision::Ignore,
            ),
            (
                "Daily usage limit reached; billing payment required. Retry later.",
                RecoveryDecision::Ignore,
            ),
            (
                "Daily usage limit reached; insufficient credit balance. Retry later.",
                RecoveryDecision::Ignore,
            ),
            (
                "Daily usage limit reached. Permission denied; retry later.",
                RecoveryDecision::Manual,
            ),
            (
                "Daily usage limit reached. Token expired; retry later.",
                RecoveryDecision::Manual,
            ),
            (
                "Daily usage limit reached. User cancelled the turn; retry later.",
                RecoveryDecision::Ignore,
            ),
            (
                "Daily usage limit reached. Do not retry.",
                RecoveryDecision::Manual,
            ),
        ] {
            let error = serde_json::json!({"type": "usage_limit_reached", "message": message});
            let payload = serde_json::json!({"response": {"status": "failed", "error": error}});
            assert_eq!(
                recovery_decision(
                    NativeResponsesTerminalDisposition::Failed,
                    "response.failed",
                    &payload,
                    evidence,
                ),
                expected,
                "{message}"
            );
            assert!(
                !forward_error_is_recoverable(&ProxyError::UpstreamError {
                    status: 429,
                    body: Some(serde_json::json!({"error": error}).to_string()),
                }),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn explicit_retry_denials_never_reserve_a_continuation() {
        use super::super::error::ProxyError;

        for (index, error) in [
            serde_json::json!({"code":"server_error","message":"Temporary overload; retry later.","retryable":false}),
            serde_json::json!({"code":"overloaded_error","message":"The upstream provider is overloaded; automatic capacity retry is disabled.","retryable":false}),
            serde_json::json!({"code":"server_error","message":"Temporary overload. Do not retry this request; retry another request."}),
            serde_json::json!({"code":"not_retryable","message":"Temporary overload"}),
            serde_json::json!({"type":"usage_limit_reached","message":"Usage limit reached. Please retry later.","retryable":false}),
        ].into_iter().enumerate() {
            let context = context(&format!("explicit-no-retry-{index}"), 3);
            let terminal = format!(
                "event: response.failed\ndata: {}\n\n",
                serde_json::json!({"type":"response.failed","response":{"status":"failed","error":error}}),
            );
            let output = observe_responses_turn_stream(
                futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(terminal.clone()))]),
                context.clone(),
            ).collect::<Vec<_>>().await;
            assert_eq!(output.len(), 1);
            assert_eq!(output[0].as_ref().unwrap(), &Bytes::from(terminal));
            assert!(
                !recovery_states().lock().unwrap().contains_key(&context.desktop_thread_id),
                "an explicit retry denial must clear tracking without queuing a continuation: {error}"
            );
            assert!(!forward_error_is_recoverable(&ProxyError::UpstreamError {
                status: 503,
                body: Some(serde_json::json!({"error":error}).to_string()),
            }));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn replay_disabled_capacity_failure_keeps_independent_continuation_policy() {
        let context = context("capacity-replay-disabled-continuation", 3);
        let terminal = concat!(
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"overloaded_error\",\"message\":\"The upstream provider is overloaded; automatic capacity retry is disabled.\"}}}\n\n"
        );
        let output = observe_responses_turn_stream(
            futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(terminal))]),
            context.clone(),
        )
        .collect::<Vec<_>>()
        .await;
        assert_eq!(output.len(), 1);
        assert_eq!(
            recovery_states().lock().unwrap().get(&context.desktop_thread_id).unwrap().phase,
            RecoveryPhase::ReservedRecovery,
            "the provider capacity setting stops same-request replays, not separately enabled Aggressive continuation"
        );
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn permanent_terminal_failures_are_not_recoverable() {
        for payload in [
            serde_json::json!({"response":{"error":{"code":"invalid_api_key"}}}),
            serde_json::json!({"response":{"error":{"type":"authentication_error"}}}),
            serde_json::json!({"response":{"error":{"message":"Permission denied"}}}),
            serde_json::json!({"response":{"error":{"code":"unsupported_model"}}}),
            serde_json::json!({"response":{"error":{"code":"invalid_request_error"}}}),
            serde_json::json!({"response":{"error":{"code":"policy_violation"}}}),
            serde_json::json!({"response":{"error":{"code":"token_expired"}}}),
            serde_json::json!({"response":{"error":{"code":"insufficient_quota"}}}),
            serde_json::json!({"response":{"error":{"code":"turn_cancelled"}}}),
            serde_json::json!({"response":{"error":{"code":"response_pending","message":"The upstream operation may still be running"}}}),
        ] {
            assert!(!terminal_is_recoverable("response.failed", &payload));
        }
        for reason in [
            "content_filter",
            "policy_violation",
            "context_length_exceeded",
        ] {
            assert!(!terminal_is_recoverable(
                "response.incomplete",
                &serde_json::json!({"response":{"incomplete_details":{"reason": reason}}}),
            ));
        }
        assert!(!terminal_is_recoverable(
            "response.cancelled",
            &serde_json::json!({"response":{"status":"cancelled"}}),
        ));
        assert!(terminal_is_recoverable(
            "response.failed",
            &serde_json::json!({"response":{"error":{"code":"server_error"}}}),
        ));
        assert!(terminal_is_recoverable(
            "response.failed",
            &serde_json::json!({"response":{"error":{"code":"rate_limit_exceeded"}}}),
        ));
    }

    #[test]
    fn terminal_recovery_decisions_enforce_failure_boundaries() {
        let empty = NativeResponsesEvidence::default();
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Failed,
                "response.failed",
                &serde_json::json!({"response":{"error":{"code":"server_error"}}}),
                empty,
            ),
            RecoveryDecision::Recover("response_failed")
        );
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Incomplete,
                "response.incomplete",
                &serde_json::json!({"response":{"incomplete_details":{"reason":"upstream_timeout"}}}),
                empty,
            ),
            RecoveryDecision::Recover("response_incomplete")
        );
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Failed,
                "response.cancelled",
                &serde_json::json!({"response":{"status":"cancelled"}}),
                empty,
            ),
            RecoveryDecision::Ignore
        );
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Incomplete,
                "response.incomplete",
                &serde_json::json!({"response":{"incomplete_details":{"reason":"context_length_exceeded"}}}),
                empty,
            ),
            RecoveryDecision::Manual
        );

        let tool_call = NativeResponsesEvidence {
            valid_tool_calls: 1,
            ..NativeResponsesEvidence::default()
        };
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Failed,
                "response.failed",
                &serde_json::json!({"response":{"error":{"code":"server_error"}}}),
                tool_call,
            ),
            RecoveryDecision::Recover("response_failed")
        );
    }

    #[test]
    fn output_embedded_period_limits_defer_completed_and_failed_turns() {
        let completed = serde_json::json!({
            "response": {
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{
                        "type": "output_text",
                        "text": "Daily usage limit reached. Please try again later."
                    }]
                }]
            }
        });
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Completed,
                "response.completed",
                &completed,
                NativeResponsesEvidence::default(),
            ),
            RecoveryDecision::DeferredUsageLimit
        );

        let failed = serde_json::json!({
            "response": {
                "status": "failed",
                "output": [{
                    "type": "message",
                    "content": [{
                        "type": "output_text",
                        "text": "Weekly usage limit reached. Please try again later."
                    }]
                }]
            }
        });
        assert_eq!(
            recovery_decision(
                NativeResponsesTerminalDisposition::Failed,
                "response.failed",
                &failed,
                NativeResponsesEvidence::default(),
            ),
            RecoveryDecision::DeferredUsageLimit
        );
    }

    #[tokio::test]
    async fn completed_turn_clears_the_existing_recovery_budget() {
        let mut context = context("recovery-completed", 1);
        mark_turn_completed(&context.session_id);
        assert_eq!(reserve_recovery(&context), Some(1));
        assert!(authorize_reserved_recovery(&context));
        assert_eq!(finish_reserved_recovery(&context, true), 1);
        observe_next_continuation(&mut context).hand_off_to_stream();

        let sse = concat!(
            "event: response.output_text.done\n",
            "data: {\"type\":\"response.output_text.done\",\"text\":\"done\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        );
        let stream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(sse))]);
        let output = observe_responses_turn_stream(stream, context.clone())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(output.len(), 1);
        assert_eq!(reserve_recovery(&context), Some(1));
        finish_reserved_recovery(&context, false);
        mark_turn_completed(&context.session_id);
    }

    #[test]
    fn definitive_terminal_failure_is_distinct_and_never_auto_replayed() {
        let context = exact_usage_limit_context("terminal-failure-persisted", 0);
        let tracked = track_turn(&context);
        observe_final_blocking_failure(&context, None);
        let states = recovery_states().lock().unwrap();
        let state = states.get(&context.desktop_thread_id).unwrap();
        assert_eq!(state.phase, RecoveryPhase::TerminalFailure);
        assert_eq!(state.submitted, 0);
        assert!(state.usage_limit.is_some());
        let ledger = ledger_from_states(&states.threads);
        let turn = ledger
            .turns
            .iter()
            .find(|turn| turn.thread_id() == Some(context.desktop_thread_id.as_str()))
            .unwrap();
        assert_eq!(turn.phase, RecoveryPhase::TerminalFailure);
        assert!(turn.terminal_failure.is_some());
        drop(states);
        drop(tracked);
    }

    #[test]
    fn passive_terminal_evidence_survives_exit_and_restart_without_renewing_expiry() {
        let observed_at = Instant::now();
        let now = observed_at + Duration::from_secs(7);
        let wall_now_ms = 2_000_000;
        let mut context = exact_usage_limit_context("terminal-restart-exact", 2);
        // Corroboration is timestamped with the request's ownership epoch,
        // but the recovery TTL starts at its final error (a long turn here).
        context.observed_at_ms = wall_now_ms - 1_000_000;
        let mut state = RecoveryState::default();
        state.phase = RecoveryPhase::ActiveRequest;
        state.tracked = Some(context.clone());
        state.tracked_epoch = Some(state.action_epoch.clone());
        state.submitted = 1;
        state.usage_limit =
            UsageLimitCandidate::from_active_proxy_turn(&state, &context, observed_at);
        let candidate = state.usage_limit.as_mut().unwrap();
        candidate.native_evidence = NativeUsageLimitEvidence::Confirmed {
            observed_at_ms: wall_now_ms,
            confirmed_at: now,
        };
        mark_terminal_failure(&mut state, now);
        assert!(eligible_usage_limit_candidate(&state).is_some());
        assert!(retire_automatic_scheduling_for_exit(&mut state));
        assert!(eligible_usage_limit_candidate(&state).is_none());
        let states = HashMap::from([(context.desktop_thread_id.clone(), state)]);
        let ledger = ledger_from_states_at(&states, now, wall_now_ms);
        let bytes = serde_json::to_vec(&ledger).unwrap();
        let ledger: RecoveryLedger = serde_json::from_slice(&bytes).unwrap();
        assert!(validate_ledger(&ledger, &ledger.config_scope));
        let turn = &ledger.turns[0];
        let failure = turn.terminal_failure.as_ref().unwrap();
        assert_eq!(failure.failed_at_ms, wall_now_ms - 7000);
        assert_eq!(failure.turn.observed_at_ms, context.observed_at_ms);
        let restart_delay = Duration::from_secs(30);
        let restart_now = now + restart_delay;
        let restart_wall_ms = wall_now_ms + restart_delay.as_millis() as i64;
        let mut restarted = HashMap::new();
        assert!(import_terminal_failure(
            &mut restarted,
            turn,
            restart_now,
            restart_wall_ms
        ));
        let restored = restarted.get_mut(&context.desktop_thread_id).unwrap();
        assert_eq!(restored.phase, RecoveryPhase::TerminalFailure);
        assert_eq!(restored.submitted, 1);
        assert!(eligible_usage_limit_candidate(restored).is_none());
        assert_eq!(
            reserve_recovery_state(restored, &context, restart_now),
            None
        );
        let checkpoint = ledger_from_states_at(&restarted, restart_now, restart_wall_ms);
        assert_eq!(
            checkpoint.turns[0]
                .terminal_failure
                .as_ref()
                .unwrap()
                .failed_at_ms,
            failure.failed_at_ms
        );
        restarted.clear();
        // A recent checkpoint doesn't renew an expired ticket. A future
        // timestamp also cannot turn into a fresh observation on import.
        assert!(!import_terminal_failure(
            &mut restarted,
            &checkpoint.turns[0],
            now + RECOVERY_STATE_TTL,
            wall_now_ms + RECOVERY_STATE_TTL.as_millis() as i64,
        ));
        assert!(!import_terminal_failure(
            &mut restarted,
            turn,
            now,
            failure.failed_at_ms - 1
        ));
        assert!(restarted.is_empty());
    }

    #[test]
    fn admission_ticket_is_passive_deduplicated_and_cannot_supersede_active_retry() {
        let context = exact_usage_limit_context("admission-ledger-exact", 2);
        let thread = &context.desktop_thread_id;
        let turn = context.desktop_turn_id.as_deref().unwrap();
        let tracked = track_turn(&context);
        observe_final_request_admission_failure(thread, turn, context.observed_at_ms);
        {
            let states = recovery_states().lock().unwrap();
            assert_eq!(states[thread].phase, RecoveryPhase::ActiveRequest);
            assert!(states[thread].usage_limit.is_none());
        }
        drop(tracked);
        observe_final_request_admission_failure(thread, turn, context.observed_at_ms);
        let first = recovery_states().lock().unwrap()[thread]
            .usage_limit
            .clone()
            .unwrap();
        observe_final_request_admission_failure(thread, turn, context.observed_at_ms + 1);
        let state = recovery_states().lock().unwrap().remove(thread).unwrap();
        assert_eq!(state.phase, RecoveryPhase::TerminalFailure);
        assert!(state.tracked.is_none());
        assert_eq!(state.usage_limit.as_ref(), Some(&first));
        assert!(eligible_usage_limit_candidate(&state).is_none());
        let ledger = ledger_from_states(&HashMap::from([(thread.clone(), state)]));
        assert!(validate_ledger(&ledger, &ledger.config_scope));
        let mut restored = HashMap::new();
        assert!(import_terminal_failure(
            &mut restored,
            &ledger.turns[0],
            Instant::now(),
            chrono::Utc::now().timestamp_millis()
        ));
        assert!(restored[thread].tracked.is_none());
        assert!(eligible_usage_limit_candidate(&restored[thread]).is_none());
    }

    #[test]
    fn stale_settled_states_are_pruned_but_live_and_owner_states_are_retained() {
        let mut states = HashMap::new();
        let updated_at = Instant::now();
        let boundary = updated_at + RECOVERY_STATE_TTL;
        let stale = context("prune-stale-settled", 1);
        let mut stale_state = RecoveryState::default();
        stale_state.updated_at = updated_at;
        states.insert(stale.desktop_thread_id.clone(), stale_state);

        let active = context("prune-active", 1);
        let mut active_state = RecoveryState::default();
        active_state.phase = RecoveryPhase::ActiveRequest;
        active_state.updated_at = updated_at;
        states.insert(active.desktop_thread_id.clone(), active_state);

        let owner = context("prune-owner", 1);
        let mut owner_state = RecoveryState::default();
        owner_state.updated_at = updated_at;
        owner_state.continuations.insert(
            "owner-receipt-prune".to_string(),
            ContinuationTransaction {
                intent: ContinuationIntent::OwnerContinue,
                operation_id: "owner-receipt-prune".to_string(),
                action_epoch: owner_state.action_epoch.clone(),
                base_turn_id: "base-prune".to_string(),
                status: OwnerContinuationStatus::Uncertain,
                accepted_turn_id: None,
                budget_reconciled: false,
                superseded_auto_recovery_id: None,
            },
        );
        states.insert(owner.desktop_thread_id.clone(), owner_state);

        prune_stale_recovery_states(&mut states, boundary);
        assert!(states.contains_key(&stale.desktop_thread_id));
        prune_stale_recovery_states(&mut states, boundary + Duration::from_secs(1));
        assert!(!states.contains_key(&stale.desktop_thread_id));
        assert!(states.contains_key(&active.desktop_thread_id));
        assert!(states.contains_key(&owner.desktop_thread_id));
    }
}
