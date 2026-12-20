import { useEffect, useId, useRef, useState } from "react";
import {
  CheckCircle2,
  ChevronDown,
  CircleAlert,
  Loader2,
  RadioTower,
  RefreshCw,
  Settings2,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import { toast } from "sonner";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";
import { Switch } from "@/components/ui/switch";
import { Button } from "@/components/ui/button";
import { useSettingsQuery } from "@/lib/query";
import type { CodexBulkRecoveryCounts } from "@/types/proxy";
import { cn } from "@/lib/utils";
import {
  clampStreamRetryMaxAttempts,
  persistStreamRetryPatch,
  resolveStreamRetryMode,
  streamRetryModePatch,
  type StreamRetrySettingsPatch,
} from "@/lib/streamRetryPolicy";

interface StreamRetryHeaderToggleProps {
  className?: string;
  onOpenActivity?: () => void;
}

const modes = ["off", "safe", "aggressive"] as const;
type Mode = (typeof modes)[number];

interface CodexInterruptedChat {
  threadId: string;
  turnId: string;
}

interface CodexInterruptedHead extends CodexInterruptedChat {
  readAtMs: number;
}

interface CodexSessionRecoveryCount {
  bulkRecovery?: CodexBulkRecoveryCounts;
  count: number;
  interruptedCount?: number;
  interruptedHeads?: CodexInterruptedHead[];
  openInterruptedHeads?: CodexInterruptedChat[];
  savedInterruptedHeads?: CodexInterruptedChat[];
  savedInterruptedUnconfirmedCount?: number;
  savedInterruptedScanInProgress?: boolean;
  savedInterruptedUnavailable?: boolean;
  unloadedFailureCount?: number;
  proxyFailureCount?: number;
  complete: boolean;
  /**
   * `partial` indicates active enumeration. `incomplete` indicates a scan
   * that finished with gaps. `unverified` indicates no current scan receipt.
   */
  scanState?: "complete" | "partial" | "incomplete" | "unverified";
  scanError?: RecoveryScanError;
  scanVerifiedAtMs?: number;
}

interface CodexSessionRecoveryResult {
  candidateCount: number;
  submitted: number;
  deferred: number;
  skipped: number;
  uncertain: number;
  desktopUnavailable?: number;
  blockers?: Record<string, number>;
}

function getEligibleCount(recovery?: CodexBulkRecoveryCounts): number | null {
  return recovery ? recovery.readyCount + recovery.loadableCount : null;
}

const blockerGroupByCode = new Map([
  ["thread_active", "active"],
  ["thread_not_loaded", "notLoaded"],
  ["thread_load_unconfirmed", "loadUnconfirmed"],
  ["thread_pending_work", "pendingWork"],
  ["observation_expired", "observation"],
  ["observation_unavailable", "observation"],
  ["turn_changed", "changed"],
  ["binding_changed", "changed"],
  ["already_submitted", "alreadyHandled"],
  ["already_settled", "alreadyHandled"],
  ["storage_unavailable", "storage"],
  ["owner_busy", "busy"],
  ["scan_in_progress", "scan"],
  ["renderer_unavailable", "desktop"],
  ["desktop_readiness_unknown", "desktop"],
  ["submission_uncertain", "uncertain"],
]);

const canonicalUuidPattern =
  /^(?!00000000-0000-0000-0000-000000000000$)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function isOpenableInterruptedChat(chat: CodexInterruptedChat): boolean {
  return (
    canonicalUuidPattern.test(chat.threadId) &&
    canonicalUuidPattern.test(chat.turnId)
  );
}

interface CodexSessionRecoveryButtonProps {
  className?: string;
  visible?: boolean;
}

const codexSessionRecoveryCountKey = ["codexUsageLimitResumeCount"] as const;
const codexSessionRecoveryCountFilter = {
  queryKey: codexSessionRecoveryCountKey,
  exact: true,
};
const refreshCodexRecoveryCommand = "refresh_codex_usage_limit_resume_count";
const recoveryEvidenceStorageError =
  "Codex continuation evidence storage is unavailable";
const bulkResumeCommand = "resume_codex_recoverable_turns";
const bulkResumeVersionMismatchErrors = new Set([
  `Command ${bulkResumeCommand} not found`,
  `Command "${bulkResumeCommand}" not found`,
  `Command '${bulkResumeCommand}' not found`,
  `unknown command ${bulkResumeCommand}`,
  `unknown command "${bulkResumeCommand}"`,
  `unknown command '${bulkResumeCommand}'`,
]);

type RecoveryScanError =
  | "observerUnavailable"
  | "desktopConnecting"
  | "desktopNotLinked"
  | "desktopNotRunning";

type RecoveryRefreshFailure =
  | RecoveryScanError
  | "scanTimedOut"
  | "observerStopped"
  | "refreshUnsupported"
  | "failed";

function isRecoveryScanError(value: unknown): value is RecoveryScanError {
  return (
    value === "observerUnavailable" ||
    value === "desktopConnecting" ||
    value === "desktopNotLinked" ||
    value === "desktopNotRunning"
  );
}

function recoveryErrorMessage(error: unknown): string | undefined {
  return typeof error === "string"
    ? error
    : error instanceof Error
      ? error.message
      : undefined;
}

function isBulkResumeVersionMismatch(error: unknown): boolean {
  const message = recoveryErrorMessage(error);
  return message !== undefined && bulkResumeVersionMismatchErrors.has(message);
}

function getRecoveryRefreshFailure(error: unknown): RecoveryRefreshFailure {
  switch (recoveryErrorMessage(error)) {
    case "scanTimedOut":
    case "Timed out waiting for the Codex recovery scan":
      return "scanTimedOut";
    case "observerStopped":
    case "Codex recovery observer stopped":
      return "observerStopped";
    case "observerUnavailable":
    case "Codex recovery observer is unavailable":
      return "observerUnavailable";
    case "desktopConnecting":
      return "desktopConnecting";
    case "desktopNotLinked":
      return "desktopNotLinked";
    case "desktopNotRunning":
      return "desktopNotRunning";
    case `Command ${refreshCodexRecoveryCommand} not found`:
      return "refreshUnsupported";
    default:
      return "failed";
  }
}

export function CodexSessionRecoveryButton({
  className,
  visible = true,
}: CodexSessionRecoveryButtonProps) {
  const { t } = useTranslation();
  const manualGuidanceId = useId();
  const proxyFailureHelpId = useId();
  const detailsTitleId = useId();
  const queryClient = useQueryClient();
  const activeAction = useRef<
    "resume" | "refresh" | "openProxyFailure" | "openInterruptedChat" | null
  >(null);
  const [manualRefresh, setManualRefresh] = useState<
    "idle" | "pending" | { reason: RecoveryRefreshFailure; failedAtMs: number }
  >("idle");
  const [manualScanSupported, setManualScanSupported] = useState(true);
  const isManuallyRefreshing = manualRefresh === "pending";
  // Manual actions refresh the backend projection once they finish. Avoid
  // redundant reads in the meantime, and retain the submitted count.
  const [pendingCount, setPendingCount] =
    useState<CodexSessionRecoveryCount | null>(null);
  const [isSending, setIsSending] = useState(false);
  const [isOpeningProxyFailure, setIsOpeningProxyFailure] = useState(false);
  const [openingInterruptedChat, setOpeningInterruptedChat] =
    useState<CodexInterruptedChat | null>(null);
  const isOpeningChat =
    isOpeningProxyFailure || openingInterruptedChat !== null;
  const canPoll =
    !isManuallyRefreshing && pendingCount === null && !isOpeningChat;
  const countQuery = useQuery({
    queryKey: codexSessionRecoveryCountKey,
    queryFn: () =>
      invoke<CodexSessionRecoveryCount>("get_codex_usage_limit_resume_count"),
    enabled: visible,
    // Local IPC is available offline. The next poll can retry a failed read.
    networkMode: "always",
    retry: false,
    refetchInterval: ({ state }) => {
      if (!canPoll) return false;
      return state.status === "success" &&
        state.data?.savedInterruptedScanInProgress
        ? 1_000
        : 5_000;
    },
    refetchIntervalInBackground: true,
    refetchOnMount: "always",
    refetchOnWindowFocus: canPoll,
    refetchOnReconnect: canPoll,
  });
  const [lastSubmission, setLastSubmission] = useState<
    CodexSessionRecoveryResult | "failed" | "versionMismatch" | null
  >(null);
  const refreshFailure =
    typeof manualRefresh === "object" ? manualRefresh : null;
  const scanVerifiedAtMs = countQuery.data?.scanVerifiedAtMs;
  const scanError = countQuery.data?.scanError;
  const polledScanError =
    countQuery.isSuccess &&
    countQuery.data.scanState === "unverified" &&
    isRecoveryScanError(scanError)
      ? scanError
      : null;
  const supersededRefreshFailure =
    refreshFailure !== null &&
    countQuery.isSuccess &&
    ((typeof scanVerifiedAtMs === "number" &&
      scanVerifiedAtMs > refreshFailure.failedAtMs) ||
      (polledScanError !== null &&
        isRecoveryScanError(refreshFailure.reason) &&
        countQuery.dataUpdatedAt > refreshFailure.failedAtMs));
  useEffect(() => {
    if (supersededRefreshFailure) {
      setManualRefresh((current) =>
        current === refreshFailure ? "idle" : current,
      );
    }
  }, [supersededRefreshFailure, refreshFailure]);

  if (!visible) return null;

  const manualFailure = supersededRefreshFailure
    ? null
    : (refreshFailure?.reason ?? null);
  const countFailure = countQuery.isError
    ? recoveryErrorMessage(countQuery.error) === recoveryEvidenceStorageError
      ? "evidenceStorageUnavailable"
      : "countReadFailed"
    : null;
  const recoveryFailure = countFailure ?? manualFailure ?? polledScanError;
  const isChecking =
    isManuallyRefreshing ||
    (countQuery.isFetching && !countQuery.data && !manualFailure);
  // A failed scan does not revoke tickets verified independently by the
  // backend. Ask the current projection, not the cache from before the error.
  const hasFreshChatsAfterRefreshFailure =
    refreshFailure !== null &&
    countQuery.isSuccess &&
    countQuery.dataUpdatedAt > refreshFailure.failedAtMs &&
    ((countQuery.data.bulkRecovery?.detectedCount ?? 0) > 0 ||
      countQuery.data.count > 0 ||
      (countQuery.data.interruptedCount ?? 0) > 0 ||
      (countQuery.data.interruptedHeads?.length ?? 0) > 0 ||
      (countQuery.data.openInterruptedHeads?.length ?? 0) > 0 ||
      (countQuery.data.savedInterruptedHeads?.length ?? 0) > 0 ||
      (countQuery.data.savedInterruptedUnconfirmedCount ?? 0) > 0 ||
      countQuery.data.savedInterruptedUnavailable === true ||
      (countQuery.data.unloadedFailureCount ?? 0) > 0);
  const availableCount =
    isChecking ||
    !countQuery.isSuccess ||
    (manualFailure && !hasFreshChatsAfterRefreshFailure)
      ? null
      : countQuery.data;
  const hasReadyChats = availableCount !== null && availableCount.count > 0;
  const displayedCount = pendingCount ?? availableCount;
  const bulkRecovery = displayedCount?.bulkRecovery;
  const availableEligibleCount = getEligibleCount(availableCount?.bulkRecovery);
  const eligibleCount = pendingCount
    ? getEligibleCount(pendingCount.bulkRecovery)
    : availableEligibleCount;
  const hasRecoverableChats = (availableEligibleCount ?? 0) > 0;
  const canResume = hasRecoverableChats && !countQuery.isFetching;
  const interruptedHeads = displayedCount?.interruptedHeads ?? [];
  const openInterruptedHeads = displayedCount?.openInterruptedHeads ?? [];
  const savedInterruptedHeads = displayedCount?.savedInterruptedHeads ?? [];
  const interruptedChats = Array.from(
    [...interruptedHeads, ...openInterruptedHeads, ...savedInterruptedHeads]
      .reduce((byThread, chat) => {
        if (!byThread.has(chat.threadId)) byThread.set(chat.threadId, chat);
        return byThread;
      }, new Map<string, CodexInterruptedChat>())
      .values(),
  );
  const hasInterruptedRows = interruptedChats.length > 0;
  const savedInterruptedUnconfirmedCount =
    displayedCount?.savedInterruptedUnconfirmedCount ?? 0;
  // Current backends include unconfirmed saved records in the interruption
  // total. They are counted separately and have no verified chat to open.
  const reportedInterruptedCount = Math.max(
    (displayedCount?.interruptedCount ?? 0) - savedInterruptedUnconfirmedCount,
    interruptedChats.length,
  );
  const savedInterruptedUnavailable =
    displayedCount?.savedInterruptedUnavailable === true;
  const savedScanInProgress =
    displayedCount?.savedInterruptedScanInProgress === true;
  const allScansComplete =
    displayedCount?.complete && !savedInterruptedUnavailable;
  const interruptedCount =
    reportedInterruptedCount > 0 ||
    (allScansComplete &&
      !savedScanInProgress &&
      displayedCount.interruptedCount !== undefined)
      ? reportedInterruptedCount
      : null;
  const hasInterruptedChats = interruptedCount !== null && interruptedCount > 0;
  const unloadedFailureCount = displayedCount?.unloadedFailureCount ?? 0;
  const hasUnloadedFailures = unloadedFailureCount > 0;
  const readyInterruptedHeadKeys = new Set(
    interruptedHeads.map((head) => `${head.threadId}:${head.turnId}`),
  );
  const hasUnreadyOpenInterruptedHeads = openInterruptedHeads.some(
    (head) => !readyInterruptedHeadKeys.has(`${head.threadId}:${head.turnId}`),
  );
  const hasUnlistedInterruptions =
    openInterruptedHeads.length === 0 &&
    savedInterruptedHeads.length === 0 &&
    reportedInterruptedCount > interruptedHeads.length;
  const hasDetectedChatsOutsideBatch =
    !bulkRecovery || bulkRecovery.detectedCount > (eligibleCount ?? 0);
  const nativePlayHelp =
    hasDetectedChatsOutsideBatch &&
    (hasUnreadyOpenInterruptedHeads || hasUnlistedInterruptions)
      ? t("streamRetry.usageLimitResume.nativePlayHelp")
      : undefined;
  const savedOnlyInterruptions =
    interruptedHeads.length === 0 &&
    openInterruptedHeads.length === 0 &&
    savedInterruptedHeads.length > 0;
  const interruptedStatusText = t(
    savedOnlyInterruptions
      ? "streamRetry.usageLimitResume.savedInterruptedStatus"
      : "streamRetry.usageLimitResume.interruptedStatus",
    { count: reportedInterruptedCount },
  );
  const interruptedLabelText = t(
    savedOnlyInterruptions
      ? "streamRetry.usageLimitResume.savedInterruptedLabel"
      : "streamRetry.usageLimitResume.interruptedLabel",
  );
  const openChatHelp =
    hasUnloadedFailures && hasDetectedChatsOutsideBatch
      ? t("streamRetry.usageLimitResume.openChatHelp")
      : undefined;
  const hasManualGuidance = nativePlayHelp !== undefined || hasUnloadedFailures;
  const proxyFailureCount =
    (pendingCount ?? (countQuery.isSuccess ? countQuery.data : null))
      ?.proxyFailureCount ?? 0;
  const hasProxyFailures = proxyFailureCount > 0;
  const proxyFailureIsPrimary =
    hasProxyFailures &&
    !hasRecoverableChats &&
    !hasReadyChats &&
    !hasInterruptedChats &&
    !hasManualGuidance &&
    !isChecking;
  const proxyFailureHelp = hasProxyFailures
    ? t("streamRetry.usageLimitResume.proxyFailureHelp")
    : undefined;
  const detectedCount = bulkRecovery?.detectedCount ?? displayedCount?.count;
  const observerUnverified =
    displayedCount?.complete === false &&
    displayedCount.scanState === "unverified";
  const scanInProgress = displayedCount?.scanState === "partial";
  const scanIncomplete = displayedCount?.scanState === "incomplete";
  // Saved-history pagination is passive discovery. A complete native scan
  // already has the authoritative eligible count, so it must not make the
  // primary action look as if recovery is still waiting for detection.
  const scanIsRunning = scanInProgress;
  const hasBulkScanState =
    bulkRecovery !== undefined && displayedCount?.scanState !== undefined;
  const scanHasGaps =
    (scanIncomplete || (hasBulkScanState && savedInterruptedUnavailable)) &&
    !(hasBulkScanState && scanIsRunning);
  const isIncompleteEmpty =
    detectedCount === 0 &&
    (hasBulkScanState
      ? observerUnverified || scanIsRunning
      : displayedCount?.complete === false);
  const scanNeedsRecheck =
    hasBulkScanState &&
    !scanIsRunning &&
    (observerUnverified || scanIncomplete || savedInterruptedUnavailable);
  const busy = pendingCount !== null || isChecking;
  const lastResult = typeof lastSubmission === "object" ? lastSubmission : null;
  const desktopUnavailable = lastResult?.desktopUnavailable ?? 0;
  const blockerSummary = (blockers?: Record<string, number>) => {
    const counts = new Map<string, number>();
    for (const [code, value] of Object.entries(blockers ?? {})) {
      if (!Number.isSafeInteger(value) || value <= 0) continue;
      const group = blockerGroupByCode.get(code) ?? "unknown";
      counts.set(group, (counts.get(group) ?? 0) + value);
    }
    const details = Array.from(counts, ([group, count]) =>
      t(`streamRetry.usageLimitResume.blockers.${group}`, { count }),
    ).join(" · ");
    return details
      ? t("streamRetry.usageLimitResume.blockerSummary", { details })
      : undefined;
  };
  const blockerDetails = blockerSummary(lastResult?.blockers);
  const submissionSummary = (result: CodexSessionRecoveryResult) =>
    t("streamRetry.usageLimitResume.result", {
      candidateCount: result.candidateCount,
      submitted: result.submitted,
      deferred: result.deferred,
      skipped: result.skipped,
      uncertain: result.uncertain,
      desktopUnavailable: result.desktopUnavailable,
    });
  const desktopUnavailableDetails = (count: number) =>
    t("streamRetry.usageLimitResume.desktopUnavailableDetails", { count });

  let label: string;
  let description: string;
  let status: string;
  if (isChecking) {
    label = t("streamRetry.usageLimitResume.checking");
    description = t("streamRetry.usageLimitResume.description");
    status = t(
      isManuallyRefreshing && manualScanSupported
        ? "streamRetry.usageLimitResume.refreshing"
        : "streamRetry.usageLimitResume.checkingStatus",
    );
  } else if (recoveryFailure) {
    label = hasRecoverableChats
      ? t("streamRetry.usageLimitResume.action")
      : t("streamRetry.usageLimitResume.unavailable");
    if (recoveryFailure === "failed") {
      description = t("streamRetry.usageLimitResume.unavailableDescription");
      status = t("streamRetry.usageLimitResume.unavailableStatus");
    } else {
      description = t(
        `streamRetry.usageLimitResume.errors.${recoveryFailure}.description`,
      );
      status = t(
        `streamRetry.usageLimitResume.errors.${recoveryFailure}.status`,
      );
    }
  } else if (!hasRecoverableChats && scanNeedsRecheck) {
    label = t("streamRetry.usageLimitResume.unavailable");
    description = t(
      observerUnverified
        ? "streamRetry.usageLimitResume.observerWaitingDetails"
        : scanIncomplete
          ? "streamRetry.usageLimitResume.incompleteZeroDetails"
          : "streamRetry.usageLimitResume.savedInterruptedUnavailable",
    );
    status = t(
      observerUnverified
        ? "streamRetry.usageLimitResume.observerWaitingStatus"
        : "streamRetry.usageLimitResume.scanIncomplete",
    );
  } else if (
    bulkRecovery &&
    bulkRecovery.detectedCount > 0 &&
    bulkRecovery.readyCount === 0
  ) {
    label = t(
      hasRecoverableChats
        ? "streamRetry.usageLimitResume.action"
        : "streamRetry.usageLimitResume.emptyAction",
    );
    description = t("streamRetry.usageLimitResume.description");
    status = t(
      allScansComplete
        ? "streamRetry.usageLimitResume.scanComplete"
        : observerUnverified
          ? "streamRetry.usageLimitResume.observerWaitingStatus"
          : scanIncomplete
            ? "streamRetry.usageLimitResume.scanIncomplete"
            : "streamRetry.usageLimitResume.scanPartial",
    );
  } else if (
    displayedCount &&
    (bulkRecovery?.readyCount ?? displayedCount.count) > 0
  ) {
    label = t("streamRetry.usageLimitResume.action");
    description = t(
      displayedCount.complete || observerUnverified || scanInProgress
        ? "streamRetry.usageLimitResume.description"
        : "streamRetry.usageLimitResume.partialDescription",
    );
    const statusKey = displayedCount.complete
      ? "readyStatus"
      : observerUnverified
        ? "observerWaitingReadyStatus"
        : scanInProgress
          ? "scanningReadyStatus"
          : "partialStatus";
    status = t(`streamRetry.usageLimitResume.${statusKey}`, {
      count: bulkRecovery?.readyCount ?? displayedCount.count,
    });
  } else if (displayedCount?.complete && !(hasBulkScanState && scanIsRunning)) {
    label = t("streamRetry.usageLimitResume.emptyAction");
    description = t("streamRetry.usageLimitResume.emptyDescription");
    status = t("streamRetry.usageLimitResume.emptyStatus");
  } else if (observerUnverified) {
    // No verified snapshot at all: say the observer is reconnecting rather
    // than claiming a scan is running and sessions will "appear" soon.
    label = t("streamRetry.usageLimitResume.observerWaitingAction");
    description = t("streamRetry.usageLimitResume.observerWaitingDescription");
    status = t("streamRetry.usageLimitResume.observerWaitingStatus");
  } else if (scanIncomplete) {
    label = t("streamRetry.usageLimitResume.emptyAction");
    description = t("streamRetry.usageLimitResume.incompleteZeroDetails");
    status = t("streamRetry.usageLimitResume.partialStatus", { count: 0 });
  } else {
    label = t("streamRetry.usageLimitResume.partialEmptyAction");
    description = t(
      scanIsRunning
        ? "streamRetry.usageLimitResume.partialZeroDetails"
        : "streamRetry.usageLimitResume.partialDescription",
    );
    status = t("streamRetry.usageLimitResume.partialEmptyStatus");
  }

  const resume = async () => {
    if (activeAction.current || busy || !canResume) return;

    activeAction.current = "resume";
    setPendingCount(availableCount);
    setIsSending(true);
    try {
      const result =
        await invoke<CodexSessionRecoveryResult>(bulkResumeCommand);
      setLastSubmission(result);
      const summary = submissionSummary(result);
      const unavailableCount = result.desktopUnavailable ?? 0;
      const details = [
        unavailableCount > 0 && desktopUnavailableDetails(unavailableCount),
        blockerSummary(result.blockers),
      ]
        .filter(Boolean)
        .join(" · ");
      if (details) {
        toast.info(summary, {
          description: details,
        });
      } else {
        toast.info(summary);
      }
    } catch (error) {
      const versionMismatch = isBulkResumeVersionMismatch(error);
      setLastSubmission(versionMismatch ? "versionMismatch" : "failed");
      if (versionMismatch) {
        toast.error(
          t("streamRetry.usageLimitResume.errors.bulkResumeUnsupported.status"),
          {
            description: t(
              "streamRetry.usageLimitResume.errors.bulkResumeUnsupported.description",
            ),
          },
        );
      } else {
        toast.error(t("streamRetry.usageLimitResume.failed"));
      }
    } finally {
      setIsSending(false);
      try {
        await countQuery.refetch();
      } finally {
        activeAction.current = null;
        setPendingCount(null);
      }
    }
  };

  const refresh = async () => {
    if (activeAction.current) return;

    activeAction.current = "refresh";
    setManualRefresh("pending");
    try {
      if (manualScanSupported) {
        await invoke<void>(refreshCodexRecoveryCommand).catch((error) => {
          if (getRecoveryRefreshFailure(error) !== "refreshUnsupported") {
            throw error;
          }
          setManualScanSupported(false);
        });
      }
      // A read that started before the scan could still be in flight.
      await queryClient.cancelQueries(codexSessionRecoveryCountFilter);
      await countQuery.refetch();
      setManualRefresh("idle");
    } catch (error) {
      const reason = getRecoveryRefreshFailure(error);
      const failedAtMs = Date.now();
      // A pre-failure read must not clear this failure, even if it resolves late.
      await queryClient.cancelQueries(codexSessionRecoveryCountFilter);
      setManualRefresh({ reason, failedAtMs });
    } finally {
      activeAction.current = null;
    }
  };

  const openLatestProxyFailure = async () => {
    if (activeAction.current || busy || !hasProxyFailures) return;

    activeAction.current = "openProxyFailure";
    setIsOpeningProxyFailure(true);
    try {
      const dispatched = await invoke<boolean>(
        "open_latest_codex_proxy_failure",
      );
      if (dispatched) {
        toast.info(t("streamRetry.usageLimitResume.proxyFailureOpenRequested"));
      } else {
        toast.info(t("streamRetry.usageLimitResume.proxyFailureExpired"));
        await queryClient.cancelQueries(codexSessionRecoveryCountFilter);
        await countQuery.refetch();
      }
    } catch {
      toast.error(t("streamRetry.usageLimitResume.proxyFailureOpenFailed"));
    } finally {
      activeAction.current = null;
      setIsOpeningProxyFailure(false);
    }
  };

  const openInterruptedChat = async ({
    threadId,
    turnId,
  }: CodexInterruptedChat) => {
    if (
      activeAction.current ||
      busy ||
      countQuery.isFetching ||
      !isOpenableInterruptedChat({ threadId, turnId })
    )
      return;

    activeAction.current = "openInterruptedChat";
    setOpeningInterruptedChat({ threadId, turnId });
    try {
      const dispatched = await invoke<boolean>("open_codex_interrupted_chat", {
        threadId,
        turnId,
      });
      if (dispatched) {
        toast.info(t("streamRetry.usageLimitResume.interruptedOpenRequested"));
      } else {
        toast.info(t("streamRetry.usageLimitResume.interruptedOpenExpired"));
        await countQuery.refetch();
      }
    } catch {
      toast.error(t("streamRetry.usageLimitResume.interruptedOpenFailed"));
    } finally {
      activeAction.current = null;
      setOpeningInterruptedChat(null);
    }
  };

  const shouldRecheck =
    !hasRecoverableChats && (recoveryFailure !== null || scanNeedsRecheck);
  const unavailable = busy || isOpeningChat || (!shouldRecheck && !canResume);
  const showBatchAction =
    !proxyFailureIsPrimary &&
    (bulkRecovery !== undefined ||
      hasReadyChats ||
      (!hasManualGuidance && !hasInterruptedRows) ||
      isChecking ||
      isSending ||
      shouldRecheck);
  const showInterruptedListButton =
    !bulkRecovery &&
    (openInterruptedHeads.length > 0 || savedInterruptedHeads.length > 0);
  const detailsLabel = t(
    showInterruptedListButton
      ? "streamRetry.usageLimitResume.interruptedListAction"
      : "streamRetry.usageLimitResume.details",
  );
  const showProxyFailureInDetails =
    bulkRecovery !== undefined && !proxyFailureIsPrimary;
  const actionDescription =
    recoveryFailure && hasRecoverableChats
      ? t("streamRetry.usageLimitResume.description")
      : description;
  const countValue = isIncompleteEmpty ? null : (detectedCount ?? null);
  const showEligibleCount =
    countValue !== null || (hasBulkScanState && !scanIsRunning);
  const countLabel =
    countValue !== null
      ? t(
          bulkRecovery
            ? "streamRetry.usageLimitResume.bulkCounts.detected"
            : "streamRetry.usageLimitResume.countLabel",
          { count: countValue },
        )
      : isIncompleteEmpty
        ? t("streamRetry.usageLimitResume.countIncomplete")
        : recoveryFailure && !isChecking
          ? status
          : t("streamRetry.usageLimitResume.countChecking");
  const scanState =
    isChecking || recoveryFailure
      ? status
      : allScansComplete
        ? t("streamRetry.usageLimitResume.scanComplete")
        : observerUnverified
          ? t("streamRetry.usageLimitResume.observerWaitingScan")
          : scanHasGaps
            ? t("streamRetry.usageLimitResume.scanIncomplete")
            : t("streamRetry.usageLimitResume.scanPartial");
  const details =
    recoveryFailure && !isChecking
      ? description
      : observerUnverified
        ? t("streamRetry.usageLimitResume.observerWaitingDetails")
        : hasBulkScanState &&
            scanIncomplete &&
            !scanIsRunning &&
            countValue === 0
          ? t("streamRetry.usageLimitResume.incompleteZeroDetails")
          : isIncompleteEmpty && (!scanIncomplete || scanIsRunning)
            ? t("streamRetry.usageLimitResume.partialZeroDetails")
            : countValue === 0
              ? t("streamRetry.usageLimitResume.zeroDetails")
              : description;
  const statusIcon =
    isSending ||
    isChecking ||
    isOpeningChat ||
    recoveryFailure === "desktopConnecting" ? (
      <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
    ) : recoveryFailure ? (
      <CircleAlert className="h-3.5 w-3.5 text-amber-500" aria-hidden="true" />
    ) : bulkRecovery ? null : hasReadyChats || interruptedHeads.length > 0 ? (
      <CheckCircle2
        className="h-3.5 w-3.5 text-emerald-500"
        aria-hidden="true"
      />
    ) : (
      <CircleAlert
        className="h-3.5 w-3.5 text-muted-foreground"
        aria-hidden="true"
      />
    );
  const statusText = (
    <span
      className="truncate"
      data-testid="codex-usage-limit-resume-status-text"
    >
      {isSending
        ? t("streamRetry.usageLimitResume.sendingStatus")
        : proxyFailureIsPrimary && !recoveryFailure
          ? proxyFailureHelp
          : bulkRecovery && (hasBulkScanState || !isIncompleteEmpty)
            ? scanState
            : !bulkRecovery &&
                interruptedHeads.length > 0 &&
                !hasReadyChats &&
                !recoveryFailure
              ? t(
                  interruptedHeads.length === 1
                    ? "streamRetry.usageLimitResume.interruptedReadyStatusOne"
                    : "streamRetry.usageLimitResume.interruptedReadyStatus",
                  { count: interruptedHeads.length },
                )
              : status}
    </span>
  );
  const proxyFailureAction = hasProxyFailures && (
    <>
      <span id={proxyFailureHelpId} hidden>
        {proxyFailureHelp}
      </span>
      <Button
        type="button"
        size="sm"
        variant={proxyFailureIsPrimary ? "default" : "outline"}
        className="h-7 shrink-0 gap-1 px-2 text-xs"
        aria-describedby={proxyFailureHelpId}
        aria-busy={isOpeningProxyFailure}
        disabled={busy || isOpeningChat}
        onClick={() => void openLatestProxyFailure()}
      >
        {isOpeningProxyFailure && (
          <Loader2 className="h-3 w-3 animate-spin" aria-hidden="true" />
        )}
        {t("streamRetry.usageLimitResume.proxyFailureOpenAction")}
      </Button>
    </>
  );
  const interruptedStatus = interruptedCount !== null && (
    <span
      className="shrink-0 whitespace-nowrap tabular-nums"
      data-testid="codex-usage-limit-interrupted-count"
    >
      {interruptedStatusText}
    </span>
  );

  return (
    <div
      data-testid="codex-usage-limit-resume-control"
      className={cn("flex h-full min-w-0 items-center gap-3 py-2", className)}
    >
      <div
        data-testid="codex-usage-limit-resume-status"
        className="flex min-h-10 min-w-0 flex-1 items-center gap-2.5 text-sm text-muted-foreground"
        role="status"
        aria-live="polite"
        title={recoveryFailure && !isChecking ? description : undefined}
      >
        {statusIcon}
        {(bulkRecovery || hasReadyChats || !hasInterruptedRows) && (
          <div
            className={cn(
              "flex shrink-0 items-center gap-1.5",
              !bulkRecovery && "flex-col gap-0.5",
            )}
          >
            {bulkRecovery && (
              <span className="text-xs text-muted-foreground">
                {t("streamRetry.usageLimitResume.bulkCounts.detected")}
              </span>
            )}
            <span
              data-testid="codex-usage-limit-resume-count"
              aria-label={countLabel}
              className={cn(
                "inline-flex h-6 min-w-6 items-center justify-center rounded-full px-1.5 text-xs font-semibold tabular-nums",
                (bulkRecovery?.detectedCount ?? displayedCount?.count ?? 0) > 0
                  ? "bg-primary/15 text-primary"
                  : "bg-muted text-muted-foreground",
              )}
            >
              {countValue ?? "…"}
            </span>
          </div>
        )}
        {!bulkRecovery &&
          (hasInterruptedChats || hasManualGuidance || hasProxyFailures) && (
            <div className="shrink-0 whitespace-nowrap leading-tight">
              {hasInterruptedChats && (
                <div>
                  {interruptedStatus}
                  {nativePlayHelp && (
                    <>
                      <span aria-hidden="true"> · </span>
                      {t("streamRetry.usageLimitResume.nativePlayAction")}
                    </>
                  )}
                </div>
              )}
              {hasUnloadedFailures && (
                <div>
                  <span
                    className="tabular-nums"
                    data-testid="codex-usage-limit-unloaded-failure-count"
                  >
                    {t("streamRetry.usageLimitResume.unloadedFailureStatus", {
                      count: unloadedFailureCount,
                    })}
                  </span>
                  <span aria-hidden="true"> · </span>
                  {t("streamRetry.usageLimitResume.openChatAction")}
                </div>
              )}
              {hasProxyFailures && (
                <div className="tabular-nums">
                  {t("streamRetry.usageLimitResume.proxyFailureStatus", {
                    count: proxyFailureCount,
                  })}
                </div>
              )}
            </div>
          )}
        <div
          className={cn(
            "flex min-w-0 items-center gap-2.5",
            !bulkRecovery && "flex-col items-start gap-1",
          )}
          data-testid={bulkRecovery ? "codex-bulk-recovery-counts" : undefined}
        >
          {eligibleCount !== null &&
            (showEligibleCount || savedInterruptedUnconfirmedCount > 0) && (
              <div className="flex shrink-0 flex-col whitespace-nowrap text-xs tabular-nums">
                {showEligibleCount && (
                  <span className="font-medium text-foreground">
                    {t("streamRetry.usageLimitResume.bulkCounts.eligible", {
                      count: eligibleCount,
                    })}
                  </span>
                )}
                {savedInterruptedUnconfirmedCount > 0 && (
                  <span>
                    {t("streamRetry.usageLimitResume.bulkCounts.unconfirmed", {
                      count: savedInterruptedUnconfirmedCount,
                    })}
                  </span>
                )}
              </div>
            )}
          <div className="flex min-w-0 items-center gap-2 text-xs">
            {bulkRecovery && countValue !== null && (
              <span className="text-border" aria-hidden="true">
                ·
              </span>
            )}
            {statusText}
            {bulkRecovery && hasProxyFailures && !showProxyFailureInDetails && (
              <span className="truncate tabular-nums">
                {t("streamRetry.usageLimitResume.proxyFailureStatus", {
                  count: proxyFailureCount,
                })}
              </span>
            )}
          </div>
        </div>
        {!bulkRecovery && !hasInterruptedChats && interruptedCount !== null && (
          <>
            <span aria-hidden="true">·</span>
            {interruptedStatus}
          </>
        )}
      </div>
      <div className="ml-auto flex shrink-0 items-center gap-1.5">
        {showBatchAction && (
          <span
            className="inline-flex"
            title={actionDescription}
            tabIndex={unavailable ? 0 : undefined}
            aria-label={unavailable ? actionDescription : undefined}
          >
            <Button
              type="button"
              size="sm"
              data-testid="codex-usage-limit-resume-button"
              className={cn(
                "h-8 shrink-0 gap-1 px-2 text-xs",
                hasRecoverableChats &&
                  "bg-primary text-primary-foreground shadow-sm",
              )}
              title={actionDescription}
              aria-busy={busy}
              disabled={unavailable}
              onClick={() => void (shouldRecheck ? refresh() : resume())}
            >
              {busy && <Loader2 className="h-3 w-3 animate-spin" />}
              {label}
            </Button>
          </span>
        )}
        {!showProxyFailureInDetails && proxyFailureAction}
        {hasManualGuidance && (
          <span id={manualGuidanceId} hidden>
            {nativePlayHelp} {openChatHelp}
          </span>
        )}
        <Popover>
          <PopoverTrigger asChild>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="h-8 gap-1 px-2 text-xs"
              data-testid="codex-usage-limit-details-button"
              aria-describedby={
                hasManualGuidance ? manualGuidanceId : undefined
              }
            >
              {detailsLabel}
              <ChevronDown className="h-3.5 w-3.5" aria-hidden="true" />
            </Button>
          </PopoverTrigger>
          <PopoverContent
            align="end"
            sideOffset={6}
            aria-labelledby={detailsTitleId}
            className="w-80 p-3"
          >
            <div className="space-y-3">
              <div>
                <h2 id={detailsTitleId} className="text-sm font-medium">
                  {t("streamRetry.usageLimitResume.detailsTitle")}
                </h2>
                {!bulkRecovery && (
                  <p className="mt-1 text-xs leading-4 text-muted-foreground">
                    {t("streamRetry.usageLimitResume.detailsDescription")}
                  </p>
                )}
              </div>
              <div className="grid grid-cols-2 gap-2 rounded-md bg-muted/50 p-2.5 text-xs">
                {bulkRecovery ? (
                  <>
                    <div>
                      <div className="text-muted-foreground">
                        {t("streamRetry.usageLimitResume.bulkCounts.ready")}
                      </div>
                      <div className="font-semibold tabular-nums">
                        {bulkRecovery.readyCount}
                      </div>
                    </div>
                    <div>
                      <div className="text-muted-foreground">
                        {t("streamRetry.usageLimitResume.bulkCounts.loadable")}
                      </div>
                      <div className="font-semibold tabular-nums">
                        {bulkRecovery.loadableCount}
                      </div>
                    </div>
                  </>
                ) : (
                  <div>
                    <div className="text-muted-foreground">
                      {t("streamRetry.usageLimitResume.readyLabel")}
                    </div>
                    <div className="font-semibold tabular-nums">
                      {countValue ?? "—"}
                    </div>
                  </div>
                )}
                {interruptedCount !== null && (
                  <div>
                    <div className="text-muted-foreground">
                      {interruptedLabelText}
                    </div>
                    <div className="font-semibold tabular-nums">
                      {interruptedCount}
                    </div>
                  </div>
                )}
                {hasUnloadedFailures && (
                  <div>
                    <div className="text-muted-foreground">
                      {t("streamRetry.usageLimitResume.unloadedFailureLabel")}
                    </div>
                    <div className="font-semibold tabular-nums">
                      {unloadedFailureCount}
                    </div>
                  </div>
                )}
                <div>
                  <div className="text-muted-foreground">
                    {t("streamRetry.usageLimitResume.scanLabel")}
                  </div>
                  <div className="font-medium">{scanState}</div>
                </div>
              </div>
              {(!bulkRecovery ||
                recoveryFailure ||
                !allScansComplete ||
                countValue === 0) && (
                <p className="text-[11px] leading-4 text-muted-foreground">
                  {details}
                </p>
              )}
              {bulkRecovery && (
                <p className="text-xs leading-4">
                  {t("streamRetry.usageLimitResume.bulkCounts.help")}
                </p>
              )}
              {nativePlayHelp && (
                <p className="text-xs leading-4">{nativePlayHelp}</p>
              )}
              {hasInterruptedRows && (
                <ul
                  aria-label={interruptedLabelText}
                  className="max-h-48 space-y-1 overflow-y-auto"
                >
                  {interruptedChats.map((chat) => {
                    const opening =
                      openingInterruptedChat?.threadId === chat.threadId &&
                      openingInterruptedChat.turnId === chat.turnId;
                    const openable = isOpenableInterruptedChat(chat);
                    return (
                      <li key={`${chat.threadId}:${chat.turnId}`}>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          className="h-7 w-full justify-start gap-1 px-2 text-xs"
                          aria-busy={opening}
                          disabled={
                            busy ||
                            isOpeningChat ||
                            countQuery.isFetching ||
                            !openable
                          }
                          onClick={() => void openInterruptedChat(chat)}
                        >
                          {opening && (
                            <Loader2
                              className="h-3 w-3 animate-spin"
                              aria-hidden="true"
                            />
                          )}
                          {t(
                            "streamRetry.usageLimitResume.interruptedOpenAction",
                            {
                              suffix: chat.threadId.slice(-8),
                            },
                          )}
                        </Button>
                      </li>
                    );
                  })}
                </ul>
              )}
              {openChatHelp && (
                <p className="text-xs leading-4">{openChatHelp}</p>
              )}
              {savedInterruptedUnavailable && (
                <p className="text-xs leading-4">
                  {t(
                    "streamRetry.usageLimitResume.savedInterruptedUnavailable",
                  )}
                </p>
              )}
              {savedInterruptedUnconfirmedCount > 0 && (
                <p className="text-xs leading-4">
                  {t(
                    "streamRetry.usageLimitResume.savedInterruptedUnconfirmed",
                    { count: savedInterruptedUnconfirmedCount },
                  )}
                </p>
              )}
              {proxyFailureHelp && (
                <div className="space-y-2 text-xs leading-4">
                  {showProxyFailureInDetails && (
                    <p className="font-medium">
                      {t("streamRetry.usageLimitResume.proxyFailureStatus", {
                        count: proxyFailureCount,
                      })}
                    </p>
                  )}
                  <p>{proxyFailureHelp}</p>
                  {showProxyFailureInDetails && proxyFailureAction}
                </div>
              )}
              {!manualScanSupported && (
                <p className="text-[11px] leading-4 text-muted-foreground">
                  {t(
                    "streamRetry.usageLimitResume.errors.refreshUnsupported.description",
                  )}
                </p>
              )}
              {lastSubmission !== null && (
                <div className="space-y-1 border-t pt-2 text-xs leading-4">
                  <p className="font-medium">
                    {lastSubmission === "failed"
                      ? t("streamRetry.usageLimitResume.failed")
                      : lastSubmission === "versionMismatch"
                        ? t(
                            "streamRetry.usageLimitResume.errors.bulkResumeUnsupported.description",
                          )
                        : submissionSummary(lastSubmission)}
                  </p>
                  {desktopUnavailable > 0 && (
                    <>
                      <p>{desktopUnavailableDetails(desktopUnavailable)}</p>
                      <p className="text-muted-foreground">
                        {t("streamRetry.usageLimitResume.desktopReconnectHelp")}
                      </p>
                    </>
                  )}
                  {blockerDetails && <p>{blockerDetails}</p>}
                </div>
              )}
            </div>
          </PopoverContent>
        </Popover>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          className="h-7 w-7"
          data-testid="codex-usage-limit-refresh-button"
          aria-label={t("streamRetry.usageLimitResume.refresh")}
          title={t("streamRetry.usageLimitResume.refresh")}
          aria-busy={isManuallyRefreshing}
          disabled={
            isManuallyRefreshing || pendingCount !== null || isOpeningChat
          }
          onClick={() => void refresh()}
        >
          <RefreshCw
            className={cn(
              "h-3.5 w-3.5",
              isManuallyRefreshing && "animate-spin",
            )}
          />
        </Button>
      </div>
    </div>
  );
}

export function StreamRetryHeaderToggle({
  className,
  onOpenActivity,
}: StreamRetryHeaderToggleProps) {
  const { t } = useTranslation();
  const unlimitedReconnectsId = useId();
  const queryClient = useQueryClient();
  const { data: settings, isLoading } = useSettingsQuery();
  const mode = resolveStreamRetryMode(
    settings?.streamRetryMode,
    settings?.enableStreamRetry,
  );
  const attempts = clampStreamRetryMaxAttempts(
    settings?.streamRetryMaxAttempts,
  );
  const label = t("streamRetry.label", { defaultValue: "Stream Retry" });
  const modeLabel = t(`streamRetry.mode.${mode}`, { defaultValue: mode });
  const [isSaving, setIsSaving] = useState(false);
  const busy = !settings || isLoading || isSaving;

  const update = async (patch: StreamRetrySettingsPatch) => {
    if (!settings) return;
    setIsSaving(true);
    try {
      await persistStreamRetryPatch(queryClient, patch);
    } catch {
      toast.error(t("settings.saveFailedGeneric"));
    } finally {
      setIsSaving(false);
    }
  };
  const setMode = (next: Mode) => void update(streamRetryModePatch(next));

  return (
    <div
      data-testid="stream-retry-header-toggle"
      className={cn(
        "flex h-8 shrink-0 items-center gap-1 rounded-lg bg-muted/50 px-1.5",
        className,
      )}
      title={t(`streamRetry.help.${mode}`)}
    >
      {busy ? (
        <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
      ) : (
        <RefreshCw
          className={cn(
            "h-4 w-4 transition-colors",
            mode === "off"
              ? "text-muted-foreground"
              : mode === "aggressive"
                ? "text-amber-500"
                : "text-sky-500",
          )}
        />
      )}
      <span className="whitespace-nowrap text-xs font-medium text-foreground/80">
        {label}
      </span>
      <Switch
        checked={mode !== "off"}
        onCheckedChange={(enabled) => setMode(enabled ? "safe" : "off")}
        disabled={busy}
        aria-label={label}
      />
      <span className="whitespace-nowrap text-[11px] text-muted-foreground">
        {modeLabel}
      </span>
      <Popover>
        <PopoverTrigger asChild>
          <button
            type="button"
            disabled={busy}
            aria-label={`${label}: ${modeLabel}`}
            title={t(`streamRetry.help.${mode}`)}
            className="inline-flex h-7 w-7 items-center justify-center rounded-md hover:bg-black/5 dark:hover:bg-white/5"
          >
            <Settings2 className="h-3.5 w-3.5 text-muted-foreground" />
          </button>
        </PopoverTrigger>
        <PopoverContent align="end" sideOffset={6} className="w-64 p-3">
          <div className="space-y-3">
            <div>
              <div className="text-sm font-medium">
                {t("streamRetry.title", { defaultValue: "Turn recovery" })}
              </div>
              <div className="text-xs leading-4 text-muted-foreground">
                {t("streamRetry.description", {
                  defaultValue: "Choose how interrupted streams recover.",
                })}
              </div>
            </div>
            <div
              className="grid grid-cols-3 gap-1"
              role="group"
              aria-label={label}
            >
              {modes.map((item) => (
                <button
                  key={item}
                  type="button"
                  aria-pressed={mode === item}
                  disabled={busy}
                  onClick={() => setMode(item)}
                  className={cn(
                    "rounded-md px-2 py-1.5 text-xs",
                    mode === item
                      ? "bg-primary text-primary-foreground"
                      : "bg-muted text-muted-foreground hover:text-foreground",
                  )}
                >
                  {t(`streamRetry.mode.${item}`, { defaultValue: item })}
                </button>
              ))}
            </div>
            {mode === "aggressive" && (
              <div
                className="flex items-center justify-between gap-3 text-xs"
                title={t("streamRetry.unlimitedReconnectsHelp")}
              >
                <label htmlFor={unlimitedReconnectsId}>
                  {t("streamRetry.unlimitedReconnects")}
                </label>
                <Switch
                  id={unlimitedReconnectsId}
                  checked={settings?.streamRetryUnlimitedReconnects ?? false}
                  disabled={busy}
                  onCheckedChange={(enabled) =>
                    void update({ streamRetryUnlimitedReconnects: enabled })
                  }
                />
              </div>
            )}
            <label
              className={cn(
                "flex items-center justify-between gap-3 text-xs",
                mode !== "aggressive" && "opacity-50",
              )}
            >
              <span>
                {t("streamRetry.maxAttempts", {
                  defaultValue: "Desktop continuation attempts",
                })}
                : {attempts}
              </span>
              <input
                aria-label={t("streamRetry.maxAttempts", {
                  defaultValue: "Desktop continuation attempts",
                })}
                type="range"
                min={1}
                max={3}
                step={1}
                value={attempts}
                disabled={mode !== "aggressive" || busy}
                onChange={(event) =>
                  update({ streamRetryMaxAttempts: Number(event.target.value) })
                }
                className="w-24 accent-primary"
              />
            </label>
            <div className="text-[11px] leading-4 text-muted-foreground">
              {t(`streamRetry.help.${mode}`)}
            </div>
          </div>
        </PopoverContent>
      </Popover>
      {onOpenActivity ? (
        <button
          type="button"
          onClick={onOpenActivity}
          aria-label={t("streamRetry.activity.open", {
            defaultValue: "Open stream retry activity",
          })}
          title={t("streamRetry.activity.open", {
            defaultValue: "Open stream retry activity",
          })}
          className="inline-flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground hover:bg-black/5 hover:text-foreground dark:hover:bg-white/5"
        >
          <RadioTower className="h-4 w-4" />
        </button>
      ) : null}
    </div>
  );
}
