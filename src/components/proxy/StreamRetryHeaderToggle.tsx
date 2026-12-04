import { useEffect, useId, useRef, useState } from "react";
import {
  CheckCircle2,
  CircleAlert,
  Info,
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

interface CodexSessionRecoveryCount {
  count: number;
  complete: boolean;
  /**
   * `partial` indicates active enumeration. `incomplete` indicates a scan
   * that finished with gaps. `unverified` indicates no current scan receipt.
   */
  scanState?: "complete" | "partial" | "incomplete" | "unverified";
  scanVerifiedAtMs?: number;
}

interface CodexSessionRecoveryResult {
  candidateCount: number;
  submitted: number;
  deferred: number;
  skipped: number;
  uncertain: number;
  desktopUnavailable?: number;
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

type RecoveryRefreshFailure =
  | "scanTimedOut"
  | "observerStopped"
  | "observerUnavailable"
  | "desktopConnecting"
  | "desktopNotLinked"
  | "desktopNotRunning"
  | "refreshUnsupported"
  | "failed";

function recoveryErrorMessage(error: unknown): string | undefined {
  return typeof error === "string"
    ? error
    : error instanceof Error
      ? error.message
      : undefined;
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
  const queryClient = useQueryClient();
  const activeAction = useRef<"resume" | "refresh" | null>(null);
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
  const canPoll = !isManuallyRefreshing && pendingCount === null;
  const countQuery = useQuery({
    queryKey: codexSessionRecoveryCountKey,
    queryFn: () =>
      invoke<CodexSessionRecoveryCount>("get_codex_usage_limit_resume_count"),
    enabled: visible,
    // Local IPC is available offline. The next poll can retry a failed read.
    networkMode: "always",
    retry: false,
    refetchInterval: canPoll ? 5_000 : false,
    refetchIntervalInBackground: true,
    refetchOnMount: "always",
    refetchOnWindowFocus: canPoll,
    refetchOnReconnect: canPoll,
  });
  const [lastSubmission, setLastSubmission] = useState<
    CodexSessionRecoveryResult | "failed" | null
  >(null);
  const refreshFailure =
    typeof manualRefresh === "object" ? manualRefresh : null;
  const scanVerifiedAtMs = countQuery.data?.scanVerifiedAtMs;
  const recoveredFromRefreshFailure =
    refreshFailure !== null &&
    countQuery.isSuccess &&
    typeof scanVerifiedAtMs === "number" &&
    scanVerifiedAtMs > refreshFailure.failedAtMs;
  useEffect(() => {
    if (recoveredFromRefreshFailure) {
      setManualRefresh((current) =>
        current === refreshFailure ? "idle" : current,
      );
    }
  }, [recoveredFromRefreshFailure, refreshFailure]);

  if (!visible) return null;

  const manualFailure = recoveredFromRefreshFailure
    ? null
    : (refreshFailure?.reason ?? null);
  const countFailure = countQuery.isError
    ? recoveryErrorMessage(countQuery.error) === recoveryEvidenceStorageError
      ? "evidenceStorageUnavailable"
      : "countReadFailed"
    : null;
  const recoveryFailure = countFailure ?? manualFailure;
  const isChecking =
    isManuallyRefreshing ||
    (countQuery.isFetching && !countQuery.data && !manualFailure);
  // A failed scan does not revoke tickets verified independently by the
  // backend. Ask the current projection, not the cache from before the error.
  // Only a new scan receipt clears the scan warning itself.
  const hasFreshReadyChatsAfterRefreshFailure =
    refreshFailure !== null &&
    countQuery.isSuccess &&
    countQuery.dataUpdatedAt > refreshFailure.failedAtMs &&
    countQuery.data.count > 0;
  const availableCount =
    isChecking ||
    !countQuery.isSuccess ||
    (manualFailure && !hasFreshReadyChatsAfterRefreshFailure)
      ? null
      : countQuery.data;
  const hasReadyChats = availableCount !== null && availableCount.count > 0;
  const canResume = hasReadyChats && !countQuery.isFetching;
  const displayedCount = pendingCount ?? availableCount;
  const isIncompleteEmpty =
    displayedCount?.complete === false && displayedCount.count === 0;
  const observerUnverified =
    displayedCount?.complete === false &&
    displayedCount.scanState === "unverified";
  const scanInProgress = displayedCount?.scanState === "partial";
  const scanIncomplete = displayedCount?.scanState === "incomplete";
  const busy = pendingCount !== null || isChecking;
  const lastResult = lastSubmission === "failed" ? null : lastSubmission;
  const desktopUnavailable = lastResult?.desktopUnavailable ?? 0;
  const submissionSummary = (result: CodexSessionRecoveryResult) =>
    t("streamRetry.usageLimitResume.result", { ...result });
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
    label = hasReadyChats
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
  } else if (displayedCount && displayedCount.count > 0) {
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
      count: displayedCount.count,
    });
  } else if (displayedCount?.complete) {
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
      scanInProgress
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
      const result = await invoke<CodexSessionRecoveryResult>(
        "resume_codex_usage_limited_turns",
      );
      setLastSubmission(result);
      const summary = submissionSummary(result);
      const unavailableCount = result.desktopUnavailable ?? 0;
      if (unavailableCount > 0) {
        toast.info(summary, {
          description: desktopUnavailableDetails(unavailableCount),
        });
      } else {
        toast.info(summary);
      }
    } catch {
      setLastSubmission("failed");
      toast.error(t("streamRetry.usageLimitResume.failed"));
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

  const shouldRecheck = recoveryFailure !== null && !hasReadyChats;
  const unavailable = busy || (!shouldRecheck && !canResume);
  const actionDescription =
    recoveryFailure && hasReadyChats
      ? t("streamRetry.usageLimitResume.description")
      : description;
  const countValue = isIncompleteEmpty ? null : (displayedCount?.count ?? null);
  const countLabel =
    countValue !== null
      ? t("streamRetry.usageLimitResume.countLabel", { count: countValue })
      : isIncompleteEmpty
        ? t("streamRetry.usageLimitResume.countIncomplete")
        : recoveryFailure && !isChecking
          ? status
          : t("streamRetry.usageLimitResume.countChecking");
  const scanState =
    isChecking || recoveryFailure
      ? status
      : displayedCount?.complete
        ? t("streamRetry.usageLimitResume.scanComplete")
        : observerUnverified
          ? t("streamRetry.usageLimitResume.observerWaitingScan")
          : scanIncomplete
            ? t("streamRetry.usageLimitResume.scanIncomplete")
            : t("streamRetry.usageLimitResume.scanPartial");
  const details =
    recoveryFailure && !isChecking
      ? description
      : observerUnverified
        ? t("streamRetry.usageLimitResume.observerWaitingDetails")
        : isIncompleteEmpty && !scanIncomplete
          ? t("streamRetry.usageLimitResume.partialZeroDetails")
          : countValue === 0
            ? t("streamRetry.usageLimitResume.zeroDetails")
            : description;
  const statusIcon =
    isSending || isChecking || recoveryFailure === "desktopConnecting" ? (
      <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
    ) : recoveryFailure ? (
      <CircleAlert className="h-3.5 w-3.5 text-amber-500" aria-hidden="true" />
    ) : hasReadyChats ? (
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

  return (
    <div
      data-testid="codex-usage-limit-resume-control"
      className={cn("flex min-w-0 items-center gap-2", className)}
    >
      <div
        data-testid="codex-usage-limit-resume-status"
        className="flex min-w-0 items-center gap-1.5 text-xs text-muted-foreground"
        role="status"
        aria-live="polite"
        title={recoveryFailure && !isChecking ? description : undefined}
      >
        {statusIcon}
        <span
          className="truncate"
          data-testid="codex-usage-limit-resume-status-text"
        >
          {isSending ? t("streamRetry.usageLimitResume.sendingStatus") : status}
        </span>
      </div>
      <div className="ml-auto flex shrink-0 items-center gap-1.5">
        <span
          data-testid="codex-usage-limit-resume-count"
          aria-label={countLabel}
          className={cn(
            "inline-flex h-6 min-w-6 items-center justify-center rounded-full px-1.5 text-xs font-semibold tabular-nums",
            hasReadyChats
              ? "bg-primary/15 text-primary"
              : "bg-muted text-muted-foreground",
          )}
        >
          {countValue ?? "…"}
        </span>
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
              "h-7 shrink-0 gap-1 px-2 text-xs",
              hasReadyChats && "bg-primary text-primary-foreground shadow-sm",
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
        <Popover>
          <PopoverTrigger asChild>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              className="h-7 w-7"
              data-testid="codex-usage-limit-details-button"
              aria-label={t("streamRetry.usageLimitResume.details")}
              title={t("streamRetry.usageLimitResume.details")}
            >
              <Info className="h-3.5 w-3.5" />
            </Button>
          </PopoverTrigger>
          <PopoverContent align="end" sideOffset={6} className="w-80 p-3">
            <div className="space-y-3">
              <div>
                <div className="text-sm font-medium">
                  {t("streamRetry.usageLimitResume.detailsTitle")}
                </div>
                <p className="mt-1 text-xs leading-4 text-muted-foreground">
                  {t("streamRetry.usageLimitResume.detailsDescription")}
                </p>
              </div>
              <div className="grid grid-cols-2 gap-2 rounded-md bg-muted/50 p-2 text-xs">
                <div>
                  <div className="text-muted-foreground">
                    {t("streamRetry.usageLimitResume.readyLabel")}
                  </div>
                  <div className="font-semibold tabular-nums">
                    {countValue ?? "—"}
                  </div>
                </div>
                <div>
                  <div className="text-muted-foreground">
                    {t("streamRetry.usageLimitResume.scanLabel")}
                  </div>
                  <div className="font-medium">{scanState}</div>
                </div>
              </div>
              <p className="text-[11px] leading-4 text-muted-foreground">
                {details}
              </p>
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
          disabled={isManuallyRefreshing || pendingCount !== null}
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
