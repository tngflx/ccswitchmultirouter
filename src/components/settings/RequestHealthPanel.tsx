import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  Activity,
  Clock3,
  DatabaseZap,
  RefreshCw,
  Save,
  ShieldCheck,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import {
  CockpitDashboard,
  type CockpitWatchdogOptions,
} from "@/components/cockpit/CockpitDashboard";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { useRequestHealthOverview } from "@/hooks/useRequestHealthDiagnostics";
import { proxyApi } from "@/lib/api/proxy";
import { settingsApi } from "@/lib/api/settings";
import { cn } from "@/lib/utils";
import type {
  OpenAIResponsesContractStatus,
  RequestHealthConfig,
  RequestHealthAgentScope,
  RequestHealthOverview,
  RequestHealthSnapshot,
  ThroughputMinutes,
} from "@/types/proxy";

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function lastContractCheck(
  contract: OpenAIResponsesContractStatus | undefined,
): string | null {
  return contract?.latestCheckFailure?.checkedAt ?? contract?.checkedAt ?? null;
}

function newerContract(
  current: OpenAIResponsesContractStatus | undefined,
  incoming: OpenAIResponsesContractStatus,
): OpenAIResponsesContractStatus {
  const currentCheck = lastContractCheck(current);
  const incomingCheck = lastContractCheck(incoming);
  if (
    current &&
    currentCheck &&
    (!incomingCheck || Date.parse(currentCheck) > Date.parse(incomingCheck))
  ) {
    return current;
  }
  return incoming;
}

function validNumber(
  value: string,
  min: number,
  max: number,
  integer = true,
): boolean {
  const number = Number(value);
  return (
    value.trim() !== "" &&
    Number.isFinite(number) &&
    (!integer || Number.isInteger(number)) &&
    number >= min &&
    number <= max
  );
}

export function RequestHealthPanel({
  snapshot,
  isRefreshing,
  loadError,
  onRefresh,
  onOpenStatus,
  onSaved,
  onSaveConfig,
  onSetEnabled,
  retryActivity,
  codexCompatibility,
  codexStorageHygiene,
  codexAgentActivity,
  codexGuidelineSignals,
  agentsTemplate,
  codexAgentActivityLoading,
  watchdog,
  watchdogLoading,
  mode = "full",
}: {
  snapshot?: RequestHealthSnapshot;
  isRefreshing: boolean;
  loadError?: string | null;
  onRefresh: () => void;
  onOpenStatus?: () => void;
  onSaved?: (config: RequestHealthConfig) => void;
  onSaveConfig?: (
    config: RequestHealthConfig,
  ) => Promise<RequestHealthConfig | null>;
  onSetEnabled?: (enabled: boolean) => Promise<RequestHealthConfig>;
  retryActivity?: ReactNode;
  codexCompatibility?: ReactNode;
  codexStorageHygiene?: ReactNode;
  codexAgentActivity?:
    | ReactNode
    | ((
        overview: RequestHealthOverview | undefined,
        drilldowns: ReactNode,
      ) => ReactNode);
  codexGuidelineSignals?: ReactNode;
  agentsTemplate?: ReactNode;
  codexAgentActivityLoading?: boolean;
  watchdog?: CockpitWatchdogOptions;
  watchdogLoading?: boolean;
  mode?: "full" | "settings" | "status";
}) {
  const { t } = useTranslation();
  const showSettings = mode !== "status";
  const showStatus = mode !== "settings";
  const [throughputMinutes, setThroughputMinutes] =
    useState<ThroughputMinutes>(1);
  const [agentScope, setAgentScope] = useState<RequestHealthAgentScope>("all");
  const overview = useRequestHealthOverview(
    showStatus,
    throughputMinutes,
    agentScope,
  );
  const isRefreshingStatus =
    isRefreshing ||
    overview.isRefreshing ||
    Boolean(watchdogLoading) ||
    Boolean(codexAgentActivityLoading);
  const [draft, setDraft] = useState<RequestHealthConfig | null>(null);
  const [thresholdKb, setThresholdKb] = useState("");
  const [maxTokens, setMaxTokens] = useState("");
  const [timeoutSeconds, setTimeoutSeconds] = useState("");
  const [isSaving, setIsSaving] = useState(false);
  const [isSettingEnabled, setIsSettingEnabled] = useState(false);
  const [saveMessage, setSaveMessage] = useState<string | null>(null);
  const [contract, setContract] = useState<
    OpenAIResponsesContractStatus | undefined
  >(snapshot?.contract);
  const [isCheckingContract, setIsCheckingContract] = useState(false);
  const [contractActionError, setContractActionError] = useState<string | null>(
    null,
  );
  const contractTitleId = useId();
  const saving = useRef(false);
  const settingEnabled = useRef(false);
  const editVersion = useRef(0);
  const fieldEditVersions = useRef(
    new Map<keyof RequestHealthConfig, number>(),
  );
  const checkingContract = useRef(false);
  const contractCheckBaseline = useRef<string | null>(null);

  const adoptConfig = useCallback(
    (
      config: RequestHealthConfig,
      preserveFields: Array<keyof RequestHealthConfig> = [],
    ) => {
      setDraft((current) => ({
        ...config,
        ...Object.fromEntries(
          preserveFields.map((key) => [key, current?.[key] ?? config[key]]),
        ),
      }));
      if (!preserveFields.includes("largeRequestThresholdBytes")) {
        setThresholdKb(String(config.largeRequestThresholdBytes / 1024));
      }
      if (!preserveFields.includes("maxCodexInputTokens")) {
        setMaxTokens(String(config.maxCodexInputTokens));
      }
      if (!preserveFields.includes("reviewTimeoutSeconds")) {
        setTimeoutSeconds(String(config.reviewTimeoutSeconds));
      }
    },
    [],
  );

  useEffect(() => {
    if (!snapshot?.config || saving.current || settingEnabled.current) return;
    adoptConfig(snapshot.config, [...fieldEditVersions.current.keys()]);
  }, [snapshot?.config, adoptConfig]);

  useEffect(() => {
    if (snapshot?.contract) {
      const incoming = snapshot.contract;
      const incomingCheck = lastContractCheck(incoming);
      setContract((current) => newerContract(current, incoming));
      if (
        !checkingContract.current &&
        incomingCheck &&
        (!contractCheckBaseline.current ||
          Date.parse(incomingCheck) > Date.parse(contractCheckBaseline.current))
      ) {
        setContractActionError(null);
      }
    }
  }, [snapshot?.contract]);

  const markEdited = (key: keyof RequestHealthConfig) => {
    fieldEditVersions.current.set(key, ++editVersion.current);
    setSaveMessage(null);
  };

  const update = <K extends keyof RequestHealthConfig>(
    key: K,
    value: RequestHealthConfig[K],
  ) => {
    markEdited(key);
    setDraft((current) => (current ? { ...current, [key]: value } : current));
  };

  const numericInputsValid =
    validNumber(thresholdKb, 64, 16384, false) &&
    validNumber(maxTokens, 1000, 2000000) &&
    validNumber(timeoutSeconds, 15, 300);

  async function save() {
    if (saving.current || settingEnabled.current) return;
    if (!draft || !numericInputsValid) {
      const message = t("settings.saveFailedGeneric", {
        defaultValue: "Save failed, please try again",
      });
      setSaveMessage(message);
      toast.error(message, { closeButton: true });
      return;
    }
    const submittedVersion = editVersion.current;
    saving.current = true;
    setIsSaving(true);
    setSaveMessage(null);
    try {
      const saved = await (onSaveConfig ?? settingsApi.saveRequestHealthConfig)(
        draft,
      );
      if (!saved || typeof saved.enabled !== "boolean") {
        throw new Error(
          t("settings.saveFailedGeneric", {
            defaultValue: "Save failed, please try again",
          }),
        );
      }
      // Keep edits made after submission while adopting backend normalization.
      for (const [key, version] of fieldEditVersions.current) {
        if (version <= submittedVersion) fieldEditVersions.current.delete(key);
      }
      const editedDuringSave = [...fieldEditVersions.current.keys()];
      adoptConfig(saved, editedDuringSave);
      const message = t(
        editedDuringSave.length > 0
          ? "settings.requestHealth.savedPendingEdits"
          : "settings.requestHealth.saved",
      );
      setSaveMessage(message);
      toast.success(message, { closeButton: true });
      onSaved?.(saved);
    } catch (error) {
      const message = errorMessage(error);
      setSaveMessage(message);
      toast.error(message, { closeButton: true });
    } finally {
      saving.current = false;
      setIsSaving(false);
    }
  }

  async function setEnabled(enabled: boolean) {
    if (!draft || saving.current || settingEnabled.current) return;
    const previous = draft.enabled;
    settingEnabled.current = true;
    setIsSettingEnabled(true);
    setSaveMessage(null);
    setDraft((current) => (current ? { ...current, enabled } : current));
    try {
      const saved = await (onSetEnabled ?? settingsApi.setRequestHealthEnabled)(
        enabled,
      );
      if (!saved || typeof saved.enabled !== "boolean") {
        throw new Error(
          t("settings.saveFailedGeneric", {
            defaultValue: "Save failed, please try again",
          }),
        );
      }
      fieldEditVersions.current.delete("enabled");
      const pendingEdits = [...fieldEditVersions.current.keys()];
      adoptConfig(saved, pendingEdits);
      const message = t(
        pendingEdits.length > 0
          ? "settings.requestHealth.savedPendingEdits"
          : "settings.requestHealth.saved",
      );
      setSaveMessage(message);
      toast.success(message, { closeButton: true });
      onSaved?.(saved);
    } catch (error) {
      setDraft((current) =>
        current ? { ...current, enabled: previous } : current,
      );
      const message = errorMessage(error);
      setSaveMessage(message);
      toast.error(message, { closeButton: true });
    } finally {
      settingEnabled.current = false;
      setIsSettingEnabled(false);
    }
  }

  async function checkContract() {
    if (checkingContract.current) return;
    checkingContract.current = true;
    contractCheckBaseline.current = lastContractCheck(contract);
    setIsCheckingContract(true);
    setContractActionError(null);
    try {
      const checked = await proxyApi.checkOpenAIResponsesContract();
      setContract((current) => newerContract(current, checked));
    } catch (error) {
      setContractActionError(errorMessage(error));
    } finally {
      checkingContract.current = false;
      setIsCheckingContract(false);
    }
  }

  const contractStatus =
    contractActionError &&
    contract?.status !== "up_to_date" &&
    contract?.status !== "drift_detected"
      ? "check_failed"
      : contract?.status;
  const contractFailure =
    contractActionError ??
    contract?.latestCheckFailure?.error ??
    contract?.error;
  const contractFailureCheckedAt = contractActionError
    ? null
    : contract?.latestCheckFailure?.checkedAt;
  const contractStatusLabel =
    contractStatus === "up_to_date"
      ? t("settings.requestHealth.contractStatusCurrent")
      : contractStatus === "drift_detected"
        ? t("settings.requestHealth.contractStatusDrift")
        : contractStatus === "check_failed"
          ? t("settings.requestHealth.contractStatusFailed")
          : t("settings.requestHealth.contractStatusNotChecked");
  const contractStatusClass =
    contractStatus === "up_to_date"
      ? "border-emerald-300/70 bg-emerald-50/70 text-emerald-800 dark:border-emerald-700/50 dark:bg-emerald-950/20 dark:text-emerald-200"
      : contractStatus === "drift_detected" || contractStatus === "check_failed"
        ? "border-amber-300/70 bg-amber-50/70 text-amber-900 dark:border-amber-700/50 dark:bg-amber-950/20 dark:text-amber-100"
        : "border-border bg-background/50 text-muted-foreground";

  const responsesContract = (
    <section
      aria-labelledby={contractTitleId}
      className="rounded-lg border border-border bg-card p-4"
    >
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex min-w-0 items-start gap-3">
          <ShieldCheck
            className="mt-0.5 h-5 w-5 shrink-0 text-primary"
            aria-hidden
          />
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2">
              <h4 id={contractTitleId} className="text-sm font-semibold">
                {t("settings.requestHealth.contractTitle")}
              </h4>
              {contractStatus && (
                <Badge
                  role="status"
                  variant="outline"
                  className={cn("border", contractStatusClass)}
                >
                  {contractStatusLabel}
                </Badge>
              )}
            </div>
            <p className="mt-1 max-w-3xl text-xs leading-relaxed text-muted-foreground">
              {t("settings.requestHealth.contractDescription")}
            </p>
          </div>
        </div>
        <Button
          type="button"
          size="sm"
          variant="outline"
          onClick={() => void checkContract()}
          disabled={isCheckingContract}
        >
          <RefreshCw
            className={cn("h-4 w-4", isCheckingContract && "animate-spin")}
            aria-hidden
          />
          {t("settings.requestHealth.contractCheck")}
        </Button>
      </div>
      {contract ? (
        <div className="mt-3 grid gap-2 text-xs sm:grid-cols-2">
          <div className="rounded-md border border-border/70 px-3 py-2">
            <div className="text-muted-foreground">
              {t("settings.requestHealth.contractSnapshot")}
            </div>
            <div className="mt-1 font-medium">
              v{contract.version} · {contract.verifiedAt}
            </div>
          </div>
          <div className="rounded-md border border-border/70 px-3 py-2">
            <div className="text-muted-foreground">
              {t(
                contract.latestCheckFailure
                  ? "settings.requestHealth.contractLastConclusiveCheck"
                  : "settings.requestHealth.contractLastChecked",
              )}
            </div>
            <div className="mt-1 flex items-center gap-1 font-medium">
              <Clock3 className="h-3.5 w-3.5 text-muted-foreground" />
              {contract.checkedAt ??
                t("settings.requestHealth.contractNeverChecked")}
            </div>
          </div>
          <div className="rounded-md border border-border/70 px-3 py-2 sm:col-span-2">
            <div className="text-muted-foreground">
              {t("settings.requestHealth.contractCoverage")}
            </div>
            <div className="mt-1">{contract.coverage}</div>
            <div className="mt-2 break-all font-mono text-[11px] text-muted-foreground">
              {contract.source}
            </div>
          </div>
        </div>
      ) : (
        <div role="status" className="mt-3 text-xs text-muted-foreground">
          {t(
            isRefreshing
              ? "settings.requestHealth.contractLoading"
              : "settings.requestHealth.contractUnavailable",
          )}
        </div>
      )}
      {contract?.changedSections.length ? (
        <div
          role="alert"
          className="mt-3 rounded-md border border-amber-300/70 bg-amber-50 px-3 py-2 text-xs text-amber-900 dark:border-amber-700/50 dark:bg-amber-950/20 dark:text-amber-100"
        >
          <div className="font-semibold">
            {t("settings.requestHealth.contractChanged")}
          </div>
          <div className="mt-1">{contract.changedSections.join(", ")}</div>
        </div>
      ) : null}
      {contractStatus === "drift_detected" ? (
        <p className="mt-3 text-xs leading-relaxed text-muted-foreground">
          {t("settings.requestHealth.contractDriftHelp")}
        </p>
      ) : null}
      {contractStatus === "drift_detected" && contract?.declarationChanges ? (
        <details className="mt-3 rounded-md border border-border/70 px-3 py-2 text-xs">
          <summary className="cursor-pointer font-medium">
            {t("settings.requestHealth.contractDeclarationDiff", {
              added: contract.declarationChanges.addedCount,
              removed: contract.declarationChanges.removedCount,
            })}
          </summary>
          <p className="mt-2 text-muted-foreground">
            {t("settings.requestHealth.contractDiffScope")}
          </p>
          <div className="mt-2 max-h-64 overflow-auto whitespace-pre-wrap break-all font-mono text-[11px]">
            {[
              ...contract.declarationChanges.removed.map((line) => `- ${line}`),
              ...contract.declarationChanges.added.map((line) => `+ ${line}`),
            ].map((line, index) => (
              <div key={index}>{line}</div>
            ))}
          </div>
        </details>
      ) : null}
      {contractFailure || contractStatus === "check_failed" ? (
        <div
          role="alert"
          className="mt-3 space-y-1 rounded-md border border-amber-300/70 bg-amber-50 px-3 py-2 text-xs text-amber-900 dark:border-amber-700/50 dark:bg-amber-950/20 dark:text-amber-100"
        >
          <div className="flex flex-wrap items-center gap-x-2">
            <span className="font-semibold">
              {t("settings.requestHealth.contractLatestCheckFailed")}
            </span>
            {contractFailureCheckedAt && (
              <time dateTime={contractFailureCheckedAt}>
                {contractFailureCheckedAt}
              </time>
            )}
          </div>
          {contractFailure && <div>{contractFailure}</div>}
          <p>{t("settings.requestHealth.contractFailureHelp")}</p>
        </div>
      ) : null}
    </section>
  );

  return (
    <div className="space-y-4">
      {showSettings && (
        <div className="flex flex-wrap items-start justify-between gap-3 rounded-md border border-cyan-200/70 bg-cyan-50/50 p-4 dark:border-cyan-800/50 dark:bg-cyan-950/20">
          <div className="flex min-w-0 items-start gap-3">
            <ShieldCheck className="mt-0.5 h-6 w-6 shrink-0 text-cyan-600 dark:text-cyan-300" />
            <div>
              <h4 className="text-sm font-semibold">
                {mode === "settings"
                  ? t("settings.tabRequestHealthSettings")
                  : t("settings.requestHealth.title")}
              </h4>
              <p className="mt-1 max-w-3xl text-xs leading-relaxed text-muted-foreground">
                {t("settings.requestHealth.description")}
              </p>
              {mode === "settings" && !onOpenStatus ? (
                <p className="mt-2 text-xs text-muted-foreground">
                  {t("settings.requestHealth.statusLocation")}
                </p>
              ) : null}
            </div>
          </div>
          <div className="flex flex-wrap gap-2">
            {mode === "settings" && onOpenStatus && (
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={onOpenStatus}
              >
                <Activity className="mr-2 h-4 w-4" aria-hidden="true" />
                {t("settings.requestHealth.openDashboard")}
              </Button>
            )}
            <Button
              size="sm"
              onClick={() => void save()}
              disabled={
                !draft || !numericInputsValid || isSaving || isSettingEnabled
              }
            >
              <Save className="mr-2 h-4 w-4" />
              {t("settings.requestHealth.save")}
            </Button>
          </div>
        </div>
      )}

      {loadError && showSettings ? (
        <div
          role="alert"
          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-red-300/70 bg-red-50 px-3 py-2 text-xs text-red-800 dark:border-red-700/50 dark:bg-red-950/20 dark:text-red-200"
        >
          <span>
            {t("settings.requestHealth.loadFailed", { message: loadError })}
          </span>
          <Button
            size="sm"
            variant="outline"
            onClick={onRefresh}
            disabled={isRefreshing}
          >
            <RefreshCw className="h-4 w-4" />
            {t("settings.requestHealth.retry")}
          </Button>
        </div>
      ) : showSettings && !draft ? (
        <div role="status" className="text-xs text-muted-foreground">
          {t("common.loading")}
        </div>
      ) : null}

      {showSettings && draft ? (
        <div className="rounded-md border border-border bg-background/50 p-3">
          <div className="mb-3 flex items-center gap-2 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
            <DatabaseZap className="h-4 w-4 text-cyan-500" />
            {t("settings.requestHealth.mode")}
          </div>
          <div className="grid gap-3 md:grid-cols-2">
            <label className="flex items-center gap-2 rounded-md border border-border p-3 text-sm">
              <input
                type="checkbox"
                checked={draft.enabled}
                disabled={isSaving || isSettingEnabled}
                aria-busy={isSettingEnabled}
                onChange={(event) => void setEnabled(event.target.checked)}
              />
              {t("settings.requestHealth.enabled")}
            </label>
            <label className="rounded-md border border-border p-3 text-sm">
              <span className="mb-2 block font-medium">
                {t("settings.requestHealth.mode")}
              </span>
              <select
                className="w-full rounded-md border border-input bg-background px-2 py-1.5"
                value={draft.optimizationMode}
                onChange={(event) =>
                  update(
                    "optimizationMode",
                    event.target
                      .value as RequestHealthConfig["optimizationMode"],
                  )
                }
              >
                <option value="off">
                  {t("settings.requestHealth.modeOff")}
                </option>
                <option value="diagnose">
                  {t("settings.requestHealth.modeDiagnose")}
                </option>
                <option value="safe">
                  {t("settings.requestHealth.modeSafe")}
                </option>
              </select>
            </label>
            <label className="rounded-md border border-border p-3 text-sm">
              <span className="mb-2 block font-medium">
                {t("settings.requestHealth.threshold")}
              </span>
              <input
                className="w-full rounded-md border border-input bg-background px-2 py-1.5"
                type="number"
                min={64}
                max={16384}
                step="any"
                aria-invalid={!validNumber(thresholdKb, 64, 16384, false)}
                value={thresholdKb}
                onChange={(event) => {
                  setThresholdKb(event.target.value);
                  const value = Number(event.target.value);
                  if (Number.isFinite(value) && value > 0) {
                    update(
                      "largeRequestThresholdBytes",
                      Math.round(Math.min(16384, Math.max(64, value)) * 1024),
                    );
                  } else {
                    markEdited("largeRequestThresholdBytes");
                  }
                }}
              />
            </label>
            <label className="rounded-md border border-border p-3 text-sm">
              <span className="mb-2 block font-medium">
                {t("settings.requestHealth.maxInputTokens")}
              </span>
              <input
                className="w-full rounded-md border border-input bg-background px-2 py-1.5"
                type="number"
                min={1000}
                max={2000000}
                step={1}
                aria-invalid={!validNumber(maxTokens, 1000, 2000000)}
                value={maxTokens}
                onChange={(event) => {
                  setMaxTokens(event.target.value);
                  const value = Number(event.target.value);
                  if (Number.isFinite(value) && value > 0) {
                    update(
                      "maxCodexInputTokens",
                      Math.min(2000000, Math.max(1000, Math.round(value))),
                    );
                  } else {
                    markEdited("maxCodexInputTokens");
                  }
                }}
              />
            </label>
            <label className="rounded-md border border-border p-3 text-sm">
              <span className="mb-2 block font-medium">
                {t("settings.requestHealth.reviewMode")}
              </span>
              <select
                className="w-full rounded-md border border-input bg-background px-2 py-1.5"
                value={draft.reviewMode}
                onChange={(event) =>
                  update(
                    "reviewMode",
                    event.target.value as RequestHealthConfig["reviewMode"],
                  )
                }
              >
                <option value="off">
                  {t("settings.requestHealth.reviewModeOff")}
                </option>
                <option value="first_large_request">
                  {t("settings.requestHealth.reviewModeFirst")}
                </option>
                <option value="sustained_growth">
                  {t("settings.requestHealth.reviewModeSustained")}
                </option>
              </select>
            </label>
            <label className="rounded-md border border-border p-3 text-sm">
              <span className="mb-2 block font-medium">
                {t("settings.requestHealth.reviewTimeout")}
              </span>
              <input
                className="w-full rounded-md border border-input bg-background px-2 py-1.5"
                type="number"
                min={15}
                max={300}
                step={1}
                aria-invalid={!validNumber(timeoutSeconds, 15, 300)}
                value={timeoutSeconds}
                onChange={(event) => {
                  setTimeoutSeconds(event.target.value);
                  const value = Number(event.target.value);
                  if (Number.isFinite(value) && value > 0) {
                    update(
                      "reviewTimeoutSeconds",
                      Math.min(300, Math.max(15, Math.round(value))),
                    );
                  } else {
                    markEdited("reviewTimeoutSeconds");
                  }
                }}
              />
            </label>
            <label className="flex items-center gap-2 rounded-md border border-border p-3 text-sm">
              <input
                type="checkbox"
                checked={draft.summarizeAndRestartEnabled}
                onChange={(event) =>
                  update("summarizeAndRestartEnabled", event.target.checked)
                }
              />
              {t("settings.requestHealth.summarizeAndRestartEnabled")}
            </label>
            <label className="flex items-center gap-2 rounded-md border border-border p-3 text-sm">
              <input
                type="checkbox"
                checked={draft.windowsNotificationsEnabled}
                onChange={(event) =>
                  update("windowsNotificationsEnabled", event.target.checked)
                }
              />
              {t("settings.requestHealth.windowsNotificationsEnabled")}
            </label>
          </div>
          {draft.summarizeAndRestartEnabled &&
          !draft.windowsNotificationsEnabled ? (
            <div
              role="alert"
              className="mt-3 rounded-md border border-amber-300/60 bg-amber-50 px-3 py-2 text-xs text-amber-900 dark:border-amber-700/50 dark:bg-amber-950/20 dark:text-amber-100"
            >
              {t("settings.requestHealth.summarizeRequiresNotifications")}
            </div>
          ) : null}
        </div>
      ) : null}

      {showSettings && saveMessage ? (
        <div role="status" className="text-xs text-muted-foreground">
          {saveMessage}
        </div>
      ) : null}

      {showStatus ? (
        <CockpitDashboard
          overview={overview.data}
          overviewRefreshing={overview.isRefreshing}
          overviewFailed={overview.failed}
          throughputMinutes={throughputMinutes}
          onThroughputMinutesChange={setThroughputMinutes}
          agentScope={agentScope}
          onAgentScopeChange={setAgentScope}
          snapshot={snapshot}
          observationsRefreshing={isRefreshing}
          observationsFailed={!!loadError}
          retryActivity={retryActivity}
          codexCompatibility={codexCompatibility}
          codexStorageHygiene={codexStorageHygiene}
          codexAgentActivity={codexAgentActivity}
          codexGuidelineSignals={codexGuidelineSignals}
          agentsTemplate={agentsTemplate}
          responsesContract={responsesContract}
          watchdog={watchdog}
          actions={
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => {
                onRefresh();
                void overview.refresh();
              }}
              disabled={isRefreshingStatus}
            >
              <RefreshCw
                className={cn(
                  "mr-2 size-4",
                  isRefreshingStatus && "animate-spin",
                )}
                aria-hidden="true"
              />
              {t("settings.requestHealth.refresh")}
            </Button>
          }
        />
      ) : null}
    </div>
  );
}
