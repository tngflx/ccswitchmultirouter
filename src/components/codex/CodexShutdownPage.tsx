import { useEffect, useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ChevronDown, Clock, RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { StreamRetryToggle } from "@/components/proxy/StreamRetryToggle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/components/ui/collapsible";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import {
  codexShutdownApi,
  type CodexShutdownOptions,
  type CodexShutdownMode,
  type CodexShutdownPhase,
} from "@/lib/api/codexShutdown";
import { useSettingsQuery } from "@/lib/query";
import {
  useAppProxyConfig,
  useSetCapacityRetryEnabled,
  useProxyTakeoverStatus,
} from "@/lib/query/proxy";
import { useSetAutoFailoverEnabled } from "@/lib/query/failover";
import { persistStreamRetryPatch } from "@/lib/streamRetryPolicy";
import { extractErrorMessage } from "@/utils/errorUtils";

const STATUS_KEY = ["codexShutdown", "status"] as const;
const COUNTDOWN_OPTIONS = [30, 60, 120];

function isArmed(phase?: CodexShutdownPhase) {
  return phase === "waiting" || phase === "countdown";
}

interface RetrySettingsProps {
  settings: ReturnType<typeof useSettingsQuery>["data"];
  settingsError: boolean;
  proxyConfig: ReturnType<typeof useAppProxyConfig>["data"];
  proxyError: boolean;
  codexTakeoverEnabled: boolean;
  takeoverError: boolean;
}

function RetrySettings({
  settings,
  settingsError,
  proxyConfig,
  proxyError,
  codexTakeoverEnabled,
  takeoverError,
}: RetrySettingsProps) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const capacityRetryId = useId();
  const autoFailoverId = useId();
  const capacityRetry = useSetCapacityRetryEnabled();
  const autoFailover = useSetAutoFailoverEnabled();
  const autoFailoverEnabled = proxyConfig?.autoFailoverEnabled;

  return (
    <div className="space-y-4 px-6 pb-6">
      {settingsError || proxyError || takeoverError ? (
        <p role="alert" className="text-sm text-destructive">
          {t("codexShutdown.retryLoadError")}
        </p>
      ) : (
        (!settings || !proxyConfig) && (
          <p role="status" className="text-sm text-muted-foreground">
            {t("common.loading")}
          </p>
        )
      )}
      {settings && (
        <StreamRetryToggle
          mode={settings.streamRetryMode}
          enableStreamRetry={settings.enableStreamRetry}
          maxAttempts={settings.streamRetryMaxAttempts}
          unlimitedReconnects={settings.streamRetryUnlimitedReconnects}
          disabled={settingsError}
          onChange={async (patch) => {
            try {
              await persistStreamRetryPatch(queryClient, patch);
            } catch {
              toast.error(t("settings.saveFailedGeneric"));
            }
          }}
        />
      )}
      {proxyConfig && (
        <div className="flex items-start justify-between gap-4 border-t border-border/50 pt-4">
          <div className="space-y-1">
            <Label htmlFor={capacityRetryId}>
              {t("proxy.capacityRetry.label")}
            </Label>
            <p className="text-xs leading-5 text-muted-foreground">
              {t("proxy.capacityRetry.description")}
            </p>
          </div>
          <Switch
            id={capacityRetryId}
            checked={proxyConfig.capacityRetryEnabled}
            disabled={proxyError || capacityRetry.isPending}
            onCheckedChange={(enabled) => capacityRetry.mutate({ enabled })}
          />
        </div>
      )}
      {autoFailoverEnabled !== undefined && (
        <div className="flex items-start justify-between gap-4 border-t border-border/50 pt-4">
          <div className="space-y-1">
            <Label htmlFor={autoFailoverId}>
              {t("codexShutdown.autoFailover")}
            </Label>
            <p className="text-xs leading-5 text-muted-foreground">
              {t("codexShutdown.autoFailoverDescription")}
            </p>
          </div>
          <Switch
            id={autoFailoverId}
            checked={autoFailoverEnabled}
            disabled={
              proxyError ||
              autoFailover.isPending ||
              (!autoFailoverEnabled && (takeoverError || !codexTakeoverEnabled))
            }
            onCheckedChange={(enabled) =>
              autoFailover.mutate({ appType: "codex", enabled })
            }
          />
        </div>
      )}
    </div>
  );
}

export function CodexShutdownPage() {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const [dryRun, setDryRun] = useState(true);
  const [countdownSeconds, setCountdownSeconds] = useState(60);
  const [shutdownMode, setShutdownMode] = useState<CodexShutdownMode>("idle");
  const [confirmArm, setConfirmArm] = useState(false);
  const { data: settings, isError: settingsError } = useSettingsQuery();
  const { data: proxyConfig, isError: proxyError } = useAppProxyConfig("codex");
  const { data: takeoverStatus, isError: takeoverError } =
    useProxyTakeoverStatus(false);
  const codexTakeoverEnabled = takeoverStatus?.codex === true;

  const mutation = useMutation({
    mutationFn: (options: CodexShutdownOptions | "cancel") =>
      options === "cancel"
        ? codexShutdownApi.cancel()
        : codexShutdownApi.arm(options),
    onMutate: () =>
      queryClient.cancelQueries({ queryKey: STATUS_KEY, exact: true }),
    onSuccess: async (status) => {
      await queryClient.cancelQueries({ queryKey: STATUS_KEY, exact: true });
      queryClient.setQueryData(STATUS_KEY, status);
      setConfirmArm(false);
    },
    onError: (error) => {
      toast.error(extractErrorMessage(error) || t("codexShutdown.actionError"));
    },
  });
  const statusQuery = useQuery({
    queryKey: STATUS_KEY,
    queryFn: codexShutdownApi.getStatus,
    enabled: !mutation.isPending,
    refetchInterval: (query) => {
      const phase = query.state.data?.phase;
      return isArmed(phase) ||
        phase === "requesting" ||
        phase === "shutdownRequested"
        ? 1000
        : false;
    },
    retry: false,
  });
  const status = statusQuery.data;
  const armed = isArmed(status?.phase);
  const runMode = status?.mode ?? shutdownMode;
  const currentMode =
    armed ||
    status?.phase === "requesting" ||
    status?.phase === "shutdownRequested"
      ? (status?.mode ?? shutdownMode)
      : shutdownMode;
  useEffect(() => {
    if (status?.mode && status.phase !== "disarmed") {
      setShutdownMode(status.mode);
    }
  }, [status?.mode, status?.phase]);
  const showControls =
    status &&
    status.phase !== "unavailable" &&
    status.phase !== "requesting" &&
    status.phase !== "shutdownRequested";
  const canArm =
    showControls && !armed && !statusQuery.isError && !mutation.isPending;
  const loadError = statusQuery.isError
    ? extractErrorMessage(statusQuery.error) || t("codexShutdown.loadError")
    : "";

  return (
    <div className="h-full overflow-y-auto px-6 py-4">
      <div className="mx-auto grid max-w-3xl gap-4 pb-4">
        <Card>
          <CardHeader className="gap-3 sm:flex-row sm:items-start sm:justify-between sm:space-y-0">
            <div className="space-y-1.5">
              <CardTitle className="text-base">
                {t("codexShutdown.statusTitle")}
              </CardTitle>
              <CardDescription>
                {t("codexShutdown.description")}
              </CardDescription>
            </div>
            <Button
              type="button"
              size="sm"
              variant="outline"
              className="shrink-0 gap-2 self-start"
              disabled={statusQuery.isFetching || mutation.isPending}
              onClick={() => void statusQuery.refetch()}
            >
              <RefreshCw className="size-4" aria-hidden="true" />
              {t("codexShutdown.refresh")}
            </Button>
          </CardHeader>
          <CardContent className="space-y-4">
            <p className="text-sm text-muted-foreground">
              {t(
                currentMode === "idle"
                  ? "codexShutdown.idleRequirements"
                  : "codexShutdown.freshFailuresRequired",
              )}
            </p>
            {statusQuery.isPending && (
              <p role="status" className="text-sm text-muted-foreground">
                {t("common.loading")}
              </p>
            )}
            {loadError && (
              <p role="alert" className="break-words text-sm text-destructive">
                {loadError}
              </p>
            )}
            {status && (
              <>
                <div
                  role="status"
                  className="flex flex-wrap items-center gap-2"
                >
                  <Badge
                    variant={
                      armed || status.phase === "requesting"
                        ? "default"
                        : "secondary"
                    }
                  >
                    {t(`codexShutdown.phase.${status.phase}`)}
                  </Badge>
                  {armed && (
                    <Badge variant="outline">
                      {t(
                        status.dryRun
                          ? "codexShutdown.dryRun"
                          : "codexShutdown.liveMode",
                      )}
                    </Badge>
                  )}
                </div>
                {status.phase === "previewComplete" &&
                  status.blockers.length === 0 &&
                  (runMode === "idle" ||
                    (status.exhaustedTurns !== undefined &&
                      status.attempts !== undefined)) &&
                  status.desktopSessions !== undefined &&
                  status.proxyInFlight !== undefined && (
                    <div className="space-y-2 rounded-md border bg-muted/30 p-3">
                      <h4 className="text-xs font-medium">
                        {t("codexShutdown.readinessTitle", {
                          defaultValue: "Readiness evidence",
                        })}
                      </h4>
                      <dl className="grid grid-cols-2 gap-2 text-xs sm:grid-cols-4">
                        {runMode === "recovery" && (
                          <>
                            <div>
                              <dt className="text-muted-foreground">
                                {t("codexShutdown.exhaustedTurns", {
                                  defaultValue: "Exhausted turns",
                                })}
                              </dt>
                              <dd className="font-mono tabular-nums">
                                {status.exhaustedTurns ?? "—"}
                              </dd>
                            </div>
                            <div>
                              <dt className="text-muted-foreground">
                                {t("codexShutdown.retryAttempts", {
                                  defaultValue: "Retry attempts",
                                })}
                              </dt>
                              <dd className="font-mono tabular-nums">
                                {status.attempts ?? "—"}
                              </dd>
                            </div>
                          </>
                        )}
                        <div>
                          <dt className="text-muted-foreground">
                            {t("codexShutdown.desktopSessions", {
                              defaultValue: "Codex sessions",
                            })}
                          </dt>
                          <dd className="font-mono tabular-nums">
                            {status.desktopSessions ?? "—"}
                          </dd>
                        </div>
                        <div>
                          <dt className="text-muted-foreground">
                            {t("codexShutdown.proxyInFlight", {
                              defaultValue: "In-flight proxy requests",
                            })}
                          </dt>
                          <dd className="font-mono tabular-nums">
                            {status.proxyInFlight ?? "—"}
                          </dd>
                        </div>
                      </dl>
                      <ul className="grid gap-1 text-xs sm:grid-cols-2">
                        {runMode === "recovery" && (
                          <li
                            className={
                              status.exhaustedTurns && status.exhaustedTurns > 0
                                ? "text-emerald-700 dark:text-emerald-300"
                                : "text-muted-foreground"
                            }
                          >
                            {t("codexShutdown.readyRetries", {
                              defaultValue: "All stream retries exhausted",
                            })}
                          </li>
                        )}
                        <li
                          className={
                            status.proxyInFlight === 0
                              ? "text-emerald-700 dark:text-emerald-300"
                              : "text-muted-foreground"
                          }
                        >
                          {t("codexShutdown.readyProxy", {
                            defaultValue: "No in-flight proxy work",
                          })}
                        </li>
                      </ul>
                    </div>
                  )}
                {status.phase === "countdown" &&
                  status.secondsRemaining !== null && (
                    <p className="flex items-center gap-2 text-lg font-semibold tabular-nums">
                      <Clock className="size-5" aria-hidden="true" />
                      {t("codexShutdown.remaining", {
                        count: status.secondsRemaining,
                      })}
                    </p>
                  )}
                {status.phase === "previewComplete" && (
                  <div className="space-y-1 text-sm text-muted-foreground">
                    <p>{t("codexShutdown.previewResult")}</p>
                    <p>{t("codexShutdown.previewScope")}</p>
                  </div>
                )}
                {status.blockers.length > 0 && (
                  <div className="space-y-1.5 rounded-md border bg-muted/30 px-3 py-2.5 text-sm">
                    <h4 className="font-medium">
                      {t(
                        status.phase === "canceled"
                          ? "codexShutdown.canceledReason"
                          : "codexShutdown.blockersTitle",
                      )}
                    </h4>
                    <ul className="list-disc space-y-1 pl-5 text-muted-foreground">
                      {status.blockers.map((blocker) => (
                        <li key={blocker}>
                          {t(`codexShutdown.blockers.${blocker}`, {
                            defaultValue: blocker,
                          })}
                        </li>
                      ))}
                    </ul>
                  </div>
                )}
                {status.error && (
                  <p
                    role="alert"
                    className="break-words text-sm text-destructive"
                  >
                    {status.error}
                  </p>
                )}
              </>
            )}
          </CardContent>
        </Card>

        {showControls && (
          <Card>
            <CardHeader>
              <CardTitle className="text-base">
                {t("codexShutdown.controlsTitle")}
              </CardTitle>
            </CardHeader>
            <CardContent className="space-y-4">
              {armed ? (
                <Button
                  type="button"
                  variant="outline"
                  disabled={mutation.isPending}
                  onClick={() => mutation.mutate("cancel")}
                >
                  {t("codexShutdown.cancel")}
                </Button>
              ) : (
                <>
                  <div className="flex flex-wrap items-end gap-x-6 gap-y-4">
                    <div className="space-y-2">
                      <Label htmlFor="codex-shutdown-mode">
                        {t("codexShutdown.mode")}
                      </Label>
                      <Select
                        value={shutdownMode}
                        onValueChange={(value) =>
                          setShutdownMode(value as CodexShutdownMode)
                        }
                        disabled={!canArm}
                      >
                        <SelectTrigger
                          id="codex-shutdown-mode"
                          className="w-48"
                        >
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="recovery">
                            {t("codexShutdown.recoveryMode")}
                          </SelectItem>
                          <SelectItem value="idle">
                            {t("codexShutdown.idleMode")}
                          </SelectItem>
                        </SelectContent>
                      </Select>
                    </div>
                    <div className="space-y-2">
                      <Label htmlFor="codex-shutdown-countdown">
                        {t("codexShutdown.duration")}
                      </Label>
                      <Select
                        value={String(countdownSeconds)}
                        onValueChange={(value) =>
                          setCountdownSeconds(Number(value))
                        }
                        disabled={!canArm}
                      >
                        <SelectTrigger
                          id="codex-shutdown-countdown"
                          className="w-40"
                        >
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {COUNTDOWN_OPTIONS.map((seconds) => (
                            <SelectItem key={seconds} value={String(seconds)}>
                              {t("codexShutdown.seconds", { count: seconds })}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                    </div>
                    <div className="flex min-h-9 items-center gap-2">
                      <Checkbox
                        id="codex-shutdown-dry-run"
                        checked={dryRun}
                        onCheckedChange={(checked) =>
                          setDryRun(checked === true)
                        }
                        disabled={!canArm}
                      />
                      <Label htmlFor="codex-shutdown-dry-run">
                        {t("codexShutdown.dryRun")}
                      </Label>
                    </div>
                  </div>
                  <Button
                    type="button"
                    variant={dryRun ? "default" : "destructive"}
                    disabled={!canArm}
                    onClick={() => {
                      if (dryRun) {
                        mutation.mutate({
                          dryRun,
                          countdownSeconds,
                          mode: shutdownMode,
                        });
                      } else {
                        setConfirmArm(true);
                      }
                    }}
                  >
                    {t(
                      dryRun ? "codexShutdown.armPreview" : "codexShutdown.arm",
                    )}
                  </Button>
                </>
              )}
            </CardContent>
          </Card>
        )}

        {showControls && (
          <Card>
            <Collapsible>
              <CardTitle className="text-base">
                <CollapsibleTrigger asChild>
                  <button
                    type="button"
                    className="group flex w-full items-center justify-between gap-3 rounded-lg px-6 py-4 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                  >
                    <span className="min-w-0 space-y-1.5">
                      <span className="block">
                        {t("codexShutdown.retrySettings")}
                      </span>
                      <span className="block text-sm font-normal leading-normal tracking-normal text-muted-foreground">
                        {t("codexShutdown.retryPrerequisites")}
                      </span>
                    </span>
                    <ChevronDown
                      className="size-4 shrink-0 text-muted-foreground transition-transform group-data-[state=open]:rotate-180"
                      aria-hidden="true"
                    />
                  </button>
                </CollapsibleTrigger>
              </CardTitle>
              <CollapsibleContent>
                <RetrySettings
                  settings={settings}
                  settingsError={settingsError}
                  proxyConfig={proxyConfig}
                  proxyError={proxyError}
                  codexTakeoverEnabled={codexTakeoverEnabled}
                  takeoverError={takeoverError}
                />
              </CollapsibleContent>
            </Collapsible>
          </Card>
        )}
      </div>

      <ConfirmDialog
        isOpen={confirmArm}
        title={t("codexShutdown.confirmTitle")}
        message={t("codexShutdown.confirmDescription")}
        confirmText={t("codexShutdown.arm")}
        pending={mutation.isPending}
        onConfirm={() => {
          if (canArm)
            mutation.mutate({
              dryRun: false,
              countdownSeconds,
              mode: shutdownMode,
            });
        }}
        onCancel={() => setConfirmArm(false)}
      />
    </div>
  );
}
