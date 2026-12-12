import { useTranslation } from "react-i18next";
import { cn } from "@/lib/utils";
import type { CodexGuardianStatus } from "@/types/proxy";

const safeCount = (value: unknown): number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0
    ? value
    : 0;

const verificationIssueKeys = {
  runtime_not_current: "runtimeNotCurrent",
  catalog_unavailable: "catalogUnavailable",
  diagnostics_unavailable: "diagnosticsUnavailable",
  observer_not_found: "observerNotFound",
  observer_pending: "observerPending",
  observer_error: "observerError",
  observer_unsupported: "observerUnsupported",
  observer_unreadable: "observerUnreadable",
  native_visibility_unverified: "nativeVisibilityUnverified",
  boolean_control_unverified: "booleanControlUnverified",
  effort_mismatch: "effortMismatch",
  flag_mismatch: "flagMismatch",
} as const;

type VerificationIssue = keyof typeof verificationIssueKeys;

const isVerificationIssue = (value: unknown): value is VerificationIssue =>
  typeof value === "string" &&
  Object.prototype.hasOwnProperty.call(verificationIssueKeys, value);

const diagnosticCountKeys = {
  errorObserverCount: "errorQueries",
  pendingObserverCount: "pendingQueries",
  unsupportedObserverCount: "unsupportedQueries",
  unreadableObserverCount: "unreadableQueries",
  nativeVisibilityUnverifiedObserverCount: "nativeVisibilityCount",
  booleanControlUnverifiedModelCount: "booleanUnverifiedCount",
  booleanControlReadyModelCount: "booleanReadyCount",
  booleanControlNotObservedModelCount: "booleanNotObservedCount",
  effortMismatchCount: "effortMismatchCount",
  flagMismatchCount: "flagMismatchCount",
  missingMaxModelCount: "missingMaxCount",
  missingUltraModelCount: "missingUltraCount",
} as const;

/** Installation and live picker verification are intentionally distinct. */
export function ModelPickerGuardianStatus({
  status,
}: {
  status: CodexGuardianStatus;
}) {
  const { t } = useTranslation();
  const installed = safeCount(status.injectedTargetCount);
  const readyCount = safeCount(status.pickerReadyTargetCount);
  const rendererConnected =
    status.codexRunning &&
    status.cdpAvailable &&
    (status.desktopConnectionState === undefined ||
      status.desktopConnectionState === "connected");
  const current = status.active && rendererConnected && status.injected;
  const connectionIssue =
    status.desktopConnectionState === "connecting"
      ? "desktopConnecting"
      : status.desktopConnectionState === "noListener"
        ? "desktopNotLinked"
        : status.desktopConnectionState === "closed"
          ? "desktopNotRunning"
          : "observerUnavailable";
  const needsLaunchHelp =
    connectionIssue === "desktopNotRunning" ||
    connectionIssue === "desktopNotLinked";
  const showConnectionHelp =
    needsLaunchHelp ||
    connectionIssue === "desktopConnecting" ||
    connectionIssue === "observerUnavailable";
  const ready =
    current &&
    installed > 0 &&
    status.pickerStatus === "ready" &&
    readyCount === installed;
  const runtimeNotCurrent =
    rendererConnected &&
    Array.isArray(status.pickerVerificationIssues) &&
    status.pickerVerificationIssues.includes("runtime_not_current");
  const observedLabel = ["pending", "error", "mismatch", "unverified"].includes(
    status.pickerStatus ?? "",
  )
    ? status.pickerStatus
    : "unverified";
  const label = !rendererConnected
    ? "polling"
    : status.pickerStatus === "not_required"
      ? "notRequired"
      : runtimeNotCurrent
        ? "unverified"
        : !status.injected
          ? "pendingInjection"
          : ready
            ? "ready"
            : observedLabel;

  // Never retain diagnostic evidence after the runtime loses currentness.
  const diagnostics = current ? status.pickerDiagnostics : null;
  const showComposer = current && status.pickerStatus !== "not_required";
  const composer = showComposer ? status.composerEffortOptions : null;
  const composerMissingMax =
    composer?.catalogDeclaresMax === true && !composer.efforts.includes("max");
  const showReadyColor = ready && !composerMissingMax;
  const verificationIssues =
    ((current && !ready) || runtimeNotCurrent) &&
    Array.isArray(status.pickerVerificationIssues)
      ? [
          ...new Set(
            status.pickerVerificationIssues.filter(isVerificationIssue),
          ),
        ]
      : [];
  const showMissingEvidence =
    current &&
    !ready &&
    status.pickerStatus !== "not_required" &&
    !diagnostics &&
    verificationIssues.length === 0;

  return (
    <div
      role="status"
      data-testid="model-picker-guardian-status"
      data-picker-ready={String(ready)}
      className={cn(
        "mt-3 rounded-lg border p-3 text-xs leading-5",
        showReadyColor
          ? "border-emerald-200 bg-emerald-50 text-emerald-800 dark:border-emerald-700/50 dark:bg-emerald-950/25 dark:text-emerald-100"
          : status.cdpAvailable
            ? "border-amber-200 bg-amber-50 text-amber-800 dark:border-amber-700/50 dark:bg-amber-950/25 dark:text-amber-100"
            : "border-slate-200 bg-slate-50 text-slate-600 dark:border-slate-600/50 dark:bg-slate-900/60 dark:text-slate-300",
      )}
    >
      <div className="flex items-center gap-2 font-semibold">
        <span
          className={cn(
            "inline-block h-2 w-2 rounded-full",
            showReadyColor
              ? "bg-emerald-500"
              : status.cdpAvailable
                ? "bg-amber-400"
                : "bg-slate-400",
          )}
        />
        {t("modelPickerGuardian.title")} ·{" "}
        {status.desktopConnectionState && !rendererConnected
          ? t(`streamRetry.usageLimitResume.errors.${connectionIssue}.status`)
          : t(`modelPickerGuardian.${label}`)}
      </div>
      {rendererConnected ? (
        <div className="mt-1">{status.message}</div>
      ) : showConnectionHelp ? (
        <div className="mt-1">
          {t(
            `streamRetry.usageLimitResume.errors.${connectionIssue}.description`,
          )}
        </div>
      ) : status.desktopConnectionState === undefined ? (
        <div className="mt-1">
          {t("streamRetry.usageLimitResume.errors.observerUnavailable.status")}
        </div>
      ) : null}
      {showComposer && (
        <div className="mt-1">
          {composer
            ? t("modelPickerGuardian.composerOptions", {
                model: composer.model,
                efforts:
                  composer.efforts.join(", ") ||
                  t("modelPickerGuardian.composerOptionsEmpty"),
              })
            : t("modelPickerGuardian.composerUnverified")}
          {composerMissingMax && (
            <div className="font-semibold">
              {t("modelPickerGuardian.composerMissingMax")}
            </div>
          )}
        </div>
      )}
      {verificationIssues.length > 0 && (
        <ul className="mt-1 list-disc space-y-0.5 pl-4">
          {verificationIssues.map((issue) => (
            <li key={issue}>
              {t(`modelPickerGuardian.issues.${verificationIssueKeys[issue]}`)}
            </li>
          ))}
        </ul>
      )}
      {showMissingEvidence && (
        <div className="mt-1">{t("modelPickerGuardian.missingEvidence")}</div>
      )}
      {diagnostics && (
        <div className="mt-1 flex flex-wrap gap-x-3 font-mono text-[11px] opacity-80">
          <span>
            {t("modelPickerGuardian.queries", {
              successful: safeCount(diagnostics.successObserverCount),
              total: safeCount(diagnostics.pickerObserverCount),
            })}
          </span>
          {Object.entries(diagnosticCountKeys).map(([key, labelKey]) => {
            const count = safeCount(
              diagnostics[key as keyof typeof diagnosticCountKeys],
            );
            return count > 0 ? (
              <span key={key}>
                {t(`modelPickerGuardian.${labelKey}`, { count })}
              </span>
            ) : null;
          })}
        </div>
      )}
      <div className="mt-1 font-mono text-[11px] opacity-80">
        {t("modelPickerGuardian.runtime", {
          running: t(
            `modelPickerGuardian.${status.codexRunning ? "running" : "notRunning"}`,
          ),
          available: t(
            `modelPickerGuardian.${status.cdpAvailable ? "available" : "unavailable"}`,
          ),
        })}{" "}
        ·{" "}
        {t("modelPickerGuardian.targets", {
          installed,
          ready: current ? readyCount : 0,
        })}
      </div>
    </div>
  );
}
