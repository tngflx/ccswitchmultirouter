import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type Ref,
} from "react";
import { useTranslation } from "react-i18next";
import {
  Activity,
  CheckCircle2,
  RefreshCw,
  Settings,
  ShieldAlert,
  ShieldCheck,
} from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { watchdogApi, type WatchdogStatus } from "@/lib/api/watchdog";

interface WatchdogStatusPanelProps {
  /** A dashboard-wide refresh also refreshes the watchdog probe. */
  refreshVersion?: number;
  id?: string;
  headingRef?: Ref<HTMLHeadingElement>;
  onOpenSettings?: () => void;
  onLoadingChange?: (loading: boolean) => void;
}

export function WatchdogStatusPanel({
  refreshVersion = 0,
  id,
  headingRef,
  onOpenSettings,
  onLoadingChange,
}: WatchdogStatusPanelProps = {}) {
  const { t } = useTranslation();
  const headingId = useId();
  const [status, setStatus] = useState<WatchdogStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [failed, setFailed] = useState(false);
  const pendingRead = useRef<symbol | null>(null);

  const load = useCallback(async () => {
    if (pendingRead.current) return;
    const read = Symbol();
    pendingRead.current = read;
    setLoading(true);
    onLoadingChange?.(true);
    try {
      const next = await watchdogApi.getStatus();
      if (pendingRead.current !== read) return;
      setStatus(next);
      setFailed(false);
    } catch {
      // Native errors may contain private details; never render or log them.
      if (pendingRead.current === read) setFailed(true);
    } finally {
      if (pendingRead.current === read) {
        pendingRead.current = null;
        setLoading(false);
        onLoadingChange?.(false);
      }
    }
  }, [onLoadingChange]);

  useEffect(() => {
    return () => {
      pendingRead.current = null;
      onLoadingChange?.(false);
    };
  }, [onLoadingChange]);

  useEffect(() => {
    void load();
  }, [load, refreshVersion]);

  const supervisorBadge = !status
    ? null
    : !status.enabled
      ? {
          label: t("settings.watchdogStateDisabled"),
          variant: "secondary" as const,
        }
      : status.supervisorAlive
        ? {
            label: t("settings.watchdogStateRunning"),
            variant: "default" as const,
          }
        : status.supervisorMode === "pnpm-dev"
          ? {
              label: t("cockpitDashboard.watchdogUnverified"),
              variant: "secondary" as const,
            }
          : {
              label: t("settings.watchdogStateStopped"),
              variant: "destructive" as const,
            };

  return (
    <section
      id={id}
      aria-labelledby={headingId}
      className="min-w-0 space-y-3 rounded-lg border border-border bg-card p-4"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4
          id={headingId}
          ref={headingRef}
          tabIndex={headingRef ? -1 : undefined}
          className="flex scroll-mt-4 items-center gap-2 rounded-sm text-sm font-semibold focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <Activity
            className="size-4 shrink-0 text-primary"
            aria-hidden="true"
          />
          {t("cockpitDashboard.watchdogTitle")}
        </h4>
        <div className="flex flex-wrap items-center gap-2">
          {onOpenSettings && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              className="gap-2"
              onClick={onOpenSettings}
            >
              <Settings className="size-3.5" aria-hidden="true" />
              {t("cockpitDashboard.watchdogSettings")}
            </Button>
          )}
          <Button
            type="button"
            size="icon"
            variant="ghost"
            className="size-8"
            title={t("settings.watchdogRefresh")}
            aria-label={t("settings.watchdogRefresh")}
            onClick={() => void load()}
            disabled={loading}
          >
            <RefreshCw
              className={loading ? "size-3.5 animate-spin" : "size-3.5"}
              aria-hidden="true"
            />
          </Button>
        </div>
      </div>

      {failed ? (
        <p role="alert" className="text-xs text-destructive">
          {t(
            status
              ? "cockpitDashboard.watchdogStale"
              : "settings.watchdogLoadFailed",
          )}
        </p>
      ) : null}
      {!status && !failed ? (
        <p role="status" className="text-xs text-muted-foreground">
          {t("settings.watchdogLoading")}
        </p>
      ) : null}
      {status ? (
        <div className="space-y-2 text-xs">
          <div className="flex flex-wrap items-center gap-2">
            <ShieldCheck className="h-3.5 w-3.5 text-emerald-500" />
            <span className="text-muted-foreground">
              {t("settings.watchdogSupervisor")}
            </span>
            {supervisorBadge ? (
              <Badge variant={supervisorBadge.variant}>
                {supervisorBadge.label}
              </Badge>
            ) : null}
            {status.supervisorMode === "rust" && (
              <span className="text-muted-foreground">
                {t("cockpitDashboard.watchdogNativeOwner")}
              </span>
            )}
            {status.supervisorMode === "pnpm-dev" ? (
              <div className="basis-full space-y-0.5 pl-5 text-muted-foreground">
                <p>{t("settings.watchdogDevSupervisor")}</p>
                <p>{t("settings.watchdogDevSupervisorDescription")}</p>
              </div>
            ) : null}
            {status.supervisorPid ? (
              <span className="font-mono text-muted-foreground">
                PID {status.supervisorPid}
              </span>
            ) : null}
          </div>

          {status.supervisorMode === "pnpm-dev" &&
          typeof status.enabledOverride === "boolean" ? (
            <div
              role="status"
              className="space-y-1 rounded-md border border-amber-500/30 bg-amber-500/5 px-3 py-2 text-muted-foreground"
            >
              <p className="font-medium text-foreground">
                {t(
                  status.enabledOverride
                    ? "settings.watchdogDevOverrideEnabled"
                    : "settings.watchdogDevOverrideDisabled",
                )}
              </p>
              <p>{t("settings.watchdogDevOverrideDescription")}</p>
              {typeof status.configuredEnabled === "boolean" ? (
                <p>
                  {t(
                    status.configuredEnabled
                      ? "settings.watchdogConfiguredEnabled"
                      : "settings.watchdogConfiguredDisabled",
                  )}
                </p>
              ) : null}
            </div>
          ) : null}

          <div className="flex flex-wrap items-center gap-2">
            <span className="text-muted-foreground">
              {t("settings.watchdogRestartsWindow")}
            </span>
            <span className="font-mono">
              {status.restartsInWindow ??
                t("cockpitDashboard.watchdogRestartCountUnavailable")}
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {status.portReady ? (
              <CheckCircle2 className="h-3.5 w-3.5 text-emerald-500" />
            ) : (
              <ShieldAlert className="h-3.5 w-3.5 text-amber-500" />
            )}
            <span className="text-muted-foreground">
              {t("settings.watchdogPortLabel")}
            </span>
            <span className="font-mono">
              {status.port > 0 ? `127.0.0.1:${status.port}` : "-"}
            </span>
            <Badge variant={status.portReady ? "default" : "destructive"}>
              {status.portReady
                ? t("settings.watchdogPortReady")
                : t("settings.watchdogPortNotReady")}
            </Badge>
            {status.listenerPid ? (
              <span className="font-mono text-muted-foreground">
                PID {status.listenerPid}
              </span>
            ) : null}
          </div>

          <details
            open={!status.portReady}
            className="rounded-md border border-border/40 px-3 py-2"
          >
            <summary className="cursor-pointer select-none text-muted-foreground">
              {t("settings.watchdogDiagnostics")}
            </summary>
            <div className="mt-2 space-y-3">
              {!status.portReady && status.portDiagnosis ? (
                <div className="space-y-1">
                  <p className="text-muted-foreground">
                    {t("settings.watchdogDiagnosis")}
                  </p>
                  <pre className="max-h-32 overflow-auto whitespace-pre-wrap break-all rounded-md bg-muted/50 p-2 font-mono text-[11px] leading-relaxed text-muted-foreground">
                    {status.portDiagnosis}
                  </pre>
                </div>
              ) : null}

              <div className="space-y-1">
                <p className="text-muted-foreground">
                  {t("settings.watchdogRecentEvents")}
                </p>
                {status.recentEvents.length === 0 ? (
                  <p className="text-muted-foreground">
                    {t(
                      status.supervisorMode === "pnpm-dev"
                        ? "cockpitDashboard.watchdogDevEvents"
                        : "settings.watchdogNoEvents",
                    )}
                  </p>
                ) : (
                  <ul className="space-y-0.5 font-mono text-[11px] text-muted-foreground">
                    {status.recentEvents.map((event, index) => (
                      <li key={`${event.timestamp}-${event.event}-${index}`}>
                        <span>{event.timestamp}</span>{" "}
                        <span
                          className={
                            event.level === "error" ? "text-destructive" : ""
                          }
                        >
                          {event.event}
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            </div>
          </details>
        </div>
      ) : null}
      <details className="rounded-md border border-border/40 px-3 py-2 text-xs">
        <summary className="cursor-pointer select-none text-muted-foreground">
          {t("settings.crashRecoveryWhenTitle")}
        </summary>
        <ul className="mt-2 list-disc space-y-1 pl-4 text-muted-foreground">
          <li>{t("settings.crashRecoveryUnexpected")}</li>
          <li>{t("settings.crashRecoveryManualQuit")}</li>
          <li>{t("settings.crashRecoveryRateLimit")}</li>
          <li>{t("settings.crashRecoveryDevOutput")}</li>
        </ul>
      </details>
    </section>
  );
}
