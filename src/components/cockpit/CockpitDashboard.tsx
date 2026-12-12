import {
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type Ref,
} from "react";
import {
  Activity,
  ChevronDown,
  Clock3,
  RotateCcw,
  ShieldAlert,
  ShieldCheck,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  diagnosticFindings,
  diagnosticSeverity,
  findingHelpKey,
  findingSeverity,
  isRequestHealthOverviewFresh,
  requestHealthBytes,
  scopedRequestFindings,
  type RequestHealthFindingScope,
} from "@/lib/requestHealthDisplay";
import { cn } from "@/lib/utils";
import type {
  RequestHealthDiagnostic,
  RequestHealthOverview,
  RequestHealthSnapshot,
  ThroughputMinutes,
} from "@/types/proxy";
import { CockpitSummary, type CockpitDetailTarget } from "./CockpitSummary";
import { RequestOutcomesChart } from "./RequestOutcomesChart";
import { CockpitThroughput, throughputWindowLabel } from "./CockpitThroughput";
import { CockpitReasoningEffort } from "./CockpitReasoningEffort";
import { CockpitCardLayout } from "./CockpitCardLayout";
import { CockpitOpenAIStatusCard } from "./CockpitOpenAIStatusCard";
import { WatchdogStatusPanel } from "./WatchdogStatusPanel";

const RETAINED_OBSERVATIONS_LIMIT = 100;
const PAGE_SIZE = 10;
const MINUTE_MS = 60 * 1000;
const HOUR_MS = 60 * MINUTE_MS;

function useMetricsFormat() {
  const { t, i18n } = useTranslation();
  const locale = i18n?.resolvedLanguage || i18n?.language;
  const number = new Intl.NumberFormat(locale);
  const dateTime = new Intl.DateTimeFormat(locale, {
    dateStyle: "medium",
    timeStyle: "medium",
  });
  const unavailable = t("cockpitDashboard.metricUnavailable");

  return {
    number: (value: number | null) =>
      value === null ? unavailable : number.format(value),
    duration: (value: number | null) =>
      value === null
        ? unavailable
        : t("cockpitDashboard.milliseconds", {
            value: number.format(value),
          }),
    time: (value: string) => {
      const timestamp = Date.parse(value);
      return Number.isFinite(timestamp)
        ? dateTime.format(timestamp)
        : unavailable;
    },
  };
}

type SectionTarget = { id?: string; headingRef?: Ref<HTMLHeadingElement> };

function Section({
  icon,
  title,
  children,
  id,
  headingRef,
}: SectionTarget & {
  icon: ReactNode;
  title: string;
  children: ReactNode;
}) {
  return (
    <section
      id={id}
      className="min-w-0 space-y-3 rounded-lg border border-border bg-card p-4"
    >
      <h4
        ref={headingRef}
        tabIndex={headingRef ? -1 : undefined}
        className="flex items-center gap-2 rounded-sm text-sm font-semibold focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        {icon}
        {title}
      </h4>
      {children}
    </section>
  );
}

function MetricGrid({
  metrics,
}: {
  metrics: { label: string; value: ReactNode; alert?: boolean }[];
}) {
  return (
    <dl className="grid grid-cols-2 gap-2 sm:grid-cols-3">
      {metrics.map(({ label, value, alert }) => (
        <div key={label} className="min-w-0 rounded-md bg-muted/60 p-2.5">
          <dt className="break-words text-xs text-muted-foreground">{label}</dt>
          <dd
            className={cn(
              "mt-1 text-base font-semibold tabular-nums",
              alert && "text-destructive",
            )}
          >
            {value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

function ReadState({
  children,
  alert = false,
}: {
  children: ReactNode;
  alert?: boolean;
}) {
  return (
    <p
      role={alert ? "alert" : undefined}
      className={cn(
        "rounded-md border border-dashed px-3 py-2 text-xs",
        alert
          ? "border-destructive/30 text-destructive"
          : "text-muted-foreground",
      )}
    >
      {children}
    </p>
  );
}

function RequestLogSection({
  requestLog,
  ...target
}: Pick<RequestHealthOverview, "requestLog"> & SectionTarget) {
  const { t } = useTranslation();
  const format = useMetricsFormat();
  const { loggingEnabled, metrics } = requestLog;

  return (
    <Section
      {...target}
      icon={<Activity className="size-4 shrink-0 text-primary" aria-hidden />}
      title={t("cockpitDashboard.proxyTitle")}
    >
      {loggingEnabled !== true && (
        <ReadState>
          {t(
            loggingEnabled === false
              ? "cockpitDashboard.loggingOff"
              : "cockpitDashboard.loggingUnknown",
          )}
        </ReadState>
      )}
      {metrics ? (
        <>
          <p className="text-xs text-muted-foreground">
            {metrics.sampleCapped
              ? t("cockpitDashboard.proxyCapped", {
                  limit: format.number(metrics.scanLimit),
                  hours: metrics.windowHours,
                })
              : t("cockpitDashboard.proxyWindow", {
                  hours: metrics.windowHours,
                })}
          </p>
          <MetricGrid
            metrics={[
              {
                label: t("cockpitDashboard.logged"),
                value: format.number(metrics.logged),
              },
              {
                label: t("cockpitDashboard.failed"),
                value: format.number(metrics.failed),
                alert: metrics.failed > 0,
              },
              {
                label: t("cockpitDashboard.rateLimited"),
                value: format.number(metrics.rateLimited),
              },
              {
                label: t("cockpitDashboard.serverErrors"),
                value: format.number(metrics.serverErrors),
              },
              {
                label: t("cockpitDashboard.latency"),
                value: format.duration(metrics.latencyP95Ms),
              },
              {
                label: t("cockpitDashboard.firstToken"),
                value: format.duration(metrics.firstTokenP95Ms),
              },
              ...(metrics.usageUnavailable == null
                ? []
                : [
                    {
                      label: t("usage.unavailable"),
                      value: format.number(metrics.usageUnavailable),
                    },
                  ]),
            ]}
          />
          {metrics.recentFailures.length > 0 ? (
            <div className="space-y-2">
              <h5 className="text-xs font-medium">
                {t("cockpitDashboard.recentFailures")}
              </h5>
              <ul className="max-h-52 divide-y overflow-auto rounded-md border border-border text-xs">
                {metrics.recentFailures.map((failure, index) => (
                  <li
                    key={`${failure.requestId}-${failure.at}-${index}`}
                    className="flex flex-wrap items-center gap-x-3 gap-y-1 p-2"
                  >
                    <time
                      dateTime={failure.at}
                      className="text-muted-foreground"
                    >
                      {format.time(failure.at)}
                    </time>
                    <Badge variant="outline" className="text-destructive">
                      {t("cockpitDashboard.statusCode", {
                        code: failure.statusCode,
                      })}
                    </Badge>
                    {failure.recordedError && (
                      <span className="font-medium text-destructive">
                        {t("cockpitDashboard.recordedError")}
                      </span>
                    )}
                    <span>{failure.appType}</span>
                    <span>
                      {t(
                        failure.streaming
                          ? "cockpitDashboard.stream"
                          : "cockpitDashboard.buffered",
                      )}
                    </span>
                    <span>{format.duration(failure.latencyMs)}</span>
                    {failure.requestId && (
                      <code className="break-all text-muted-foreground">
                        {failure.requestId}
                      </code>
                    )}
                  </li>
                ))}
              </ul>
            </div>
          ) : (
            <ReadState>
              {t(
                metrics.logged > 0
                  ? "cockpitDashboard.noFailures"
                  : "cockpitDashboard.noRequests",
              )}
            </ReadState>
          )}
        </>
      ) : (
        <ReadState>{t("cockpitDashboard.metricUnavailable")}</ReadState>
      )}
    </Section>
  );
}

function RetrySection({
  retries,
  children,
  ...target
}: SectionTarget & {
  retries?: RequestHealthOverview["retries"];
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const format = useMetricsFormat();
  return (
    <Section
      {...target}
      icon={<RotateCcw className="size-4 shrink-0 text-primary" aria-hidden />}
      title={t("cockpitDashboard.retryTitle")}
    >
      {retries ? (
        <>
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.retryWindow")}
          </p>
          <MetricGrid
            metrics={[
              {
                label: t("cockpitDashboard.streamScheduled"),
                value: format.number(retries.streamScheduled),
              },
              {
                label: t("cockpitDashboard.streamDispatched"),
                value: format.number(retries.streamDispatched),
              },
              {
                label: t("cockpitDashboard.streamExhausted"),
                value: format.number(retries.streamExhausted),
                alert: retries.streamExhausted > 0,
              },
              {
                label: t("cockpitDashboard.transportRetries"),
                value: format.number(retries.transportRetries),
              },
            ]}
          />
          {retries.latestAt && (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.latestRetry", {
                time: format.time(retries.latestAt),
              })}
            </p>
          )}
        </>
      ) : (
        <ReadState>
          {t(
            retries === null
              ? "cockpitDashboard.retryOff"
              : "cockpitDashboard.metricUnavailable",
          )}
        </ReadState>
      )}
      {children && (
        <div className="border-t border-border pt-3">{children}</div>
      )}
    </Section>
  );
}

function LifecycleSection({
  lifecycle,
  ...target
}: Pick<RequestHealthOverview, "lifecycle"> & SectionTarget) {
  const { t } = useTranslation();
  const format = useMetricsFormat();
  const { history } = lifecycle;
  return (
    <Section
      {...target}
      icon={<Clock3 className="size-4 shrink-0 text-primary" aria-hidden />}
      title={t("cockpitDashboard.lifecycleTitle")}
    >
      {history ? (
        <>
          <p className="text-xs text-muted-foreground">
            {history.oldestAt
              ? t("cockpitDashboard.lifecycleWindow", {
                  time: format.time(history.oldestAt),
                })
              : t("cockpitDashboard.lifecycleScope")}
          </p>
          {history.historyTruncated && (
            <ReadState>{t("cockpitDashboard.lifecycleTruncated")}</ReadState>
          )}
          <MetricGrid
            metrics={[
              {
                label: t("cockpitDashboard.starts"),
                value: format.number(history.starts),
              },
              {
                label: t("cockpitDashboard.runtimeReady"),
                value: format.number(history.runtimeReady),
              },
              {
                label: t("cockpitDashboard.uncleanExits"),
                value: format.number(history.uncleanExits),
                alert: history.uncleanExits > 0,
              },
              {
                label: t("cockpitDashboard.forcedExits"),
                value: format.number(history.forcedExits),
                alert: history.forcedExits > 0,
              },
              {
                label: t("cockpitDashboard.startupDuration"),
                value: format.duration(history.latestStartupMs),
              },
            ]}
          />
          <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
            {history.latestStartAt && (
              <p>
                {t("cockpitDashboard.latestStart", {
                  time: format.time(history.latestStartAt),
                })}
              </p>
            )}
            {history.latestReadyAt && (
              <p>
                {t("cockpitDashboard.latestReady", {
                  time: format.time(history.latestReadyAt),
                })}
              </p>
            )}
          </div>
          {history.recentEvents.length > 0 ? (
            <div className="space-y-2">
              <h5 className="text-xs font-medium">
                {t("cockpitDashboard.recentLifecycle")}
              </h5>
              <ul className="max-h-52 divide-y overflow-auto rounded-md border border-border text-xs">
                {history.recentEvents.map((event, index) => (
                  <li
                    key={`${event.kind}-${event.at}-${index}`}
                    className="flex flex-wrap gap-x-3 gap-y-1 p-2"
                  >
                    <time dateTime={event.at} className="text-muted-foreground">
                      {format.time(event.at)}
                    </time>
                    <span>{t(`cockpitDashboard.event.${event.kind}`)}</span>
                    {event.durationMs !== null && (
                      <span>{format.duration(event.durationMs)}</span>
                    )}
                  </li>
                ))}
              </ul>
            </div>
          ) : (
            <ReadState>{t("cockpitDashboard.noLifecycle")}</ReadState>
          )}
        </>
      ) : (
        <ReadState>{t("cockpitDashboard.metricUnavailable")}</ReadState>
      )}
    </Section>
  );
}

type ObservationFilter = "all" | "abnormal" | "error" | "warning";

function RequestObservations({
  diagnostics,
  scope,
}: {
  diagnostics: RequestHealthDiagnostic[];
  scope?: RequestHealthFindingScope;
}) {
  const { t } = useTranslation();
  const format = useMetricsFormat();
  const [filter, setFilter] = useState<ObservationFilter>("all");
  const [search, setSearch] = useState("");
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);
  const [expanded, setExpanded] = useState<string | null>();
  const observations = useMemo(
    () =>
      diagnostics
        .filter((entry) => !scope || scopedRequestFindings(entry, scope))
        .map((entry, index) => {
          const findings = diagnosticFindings(entry);
          const key = `${entry.traceId ?? entry.sessionId}-${entry.generatedAt}-${index}`;
          const severity = diagnosticSeverity(entry, findings);
          return {
            entry,
            findings,
            key,
            severity,
            abnormal: severity === "error" || severity === "warning",
          };
        }),
    [diagnostics, scope],
  );
  const abnormalCount = observations.filter((entry) => entry.abnormal).length;
  const severityLabel = {
    error: t("settings.requestHealth.severityError"),
    warning: t("settings.requestHealth.severityWarning"),
    info: t("settings.requestHealth.severityInfo"),
    healthy: t("settings.requestHealth.severityHealthy"),
  };
  const query = search.trim().toLowerCase();
  const matches = observations.filter((item) => {
    const { entry, findings } = item;
    return (
      (filter === "all" ||
        (filter === "abnormal" ? item.abnormal : item.severity === filter)) &&
      (!query ||
        [
          entry.providerName,
          entry.providerId,
          entry.model,
          entry.traceId,
          entry.reviewAction,
          ...findings.map(({ code }) => code),
        ].some((value) => value?.toLowerCase().includes(query)))
    );
  });
  const visible = matches.slice(0, visibleCount);

  return (
    <div className="space-y-3">
      <MetricGrid
        metrics={[
          {
            label: t("cockpitDashboard.observed"),
            value: format.number(observations.length),
          },
          {
            label: t("cockpitDashboard.abnormal"),
            value: format.number(abnormalCount),
            alert: abnormalCount > 0,
          },
          {
            label: t("cockpitDashboard.blocked"),
            value: format.number(
              observations.filter(({ entry }) => entry.blocked).length,
            ),
          },
          {
            label: t("cockpitDashboard.tokenLimit"),
            value: format.number(
              observations.filter(({ entry }) => entry.tokenLimitExceeded)
                .length,
            ),
          },
        ]}
      />
      {abnormalCount > 0 && (
        <ReadState alert>
          {t("settings.requestHealth.historyWarning")}
        </ReadState>
      )}
      {observations.length > 0 ? (
        <>
          <div className="flex flex-wrap gap-2">
            <Input
              type="search"
              className="h-9 min-w-48 flex-1"
              aria-label={t("cockpitDashboard.search")}
              placeholder={t("cockpitDashboard.search")}
              value={search}
              onChange={(event) => {
                setSearch(event.target.value);
                setVisibleCount(PAGE_SIZE);
              }}
            />
            <select
              className="h-9 rounded-md border border-input bg-background px-2 text-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              aria-label={t("cockpitDashboard.severity")}
              value={filter}
              onChange={(event) => {
                setFilter(event.target.value as ObservationFilter);
                setVisibleCount(PAGE_SIZE);
              }}
            >
              <option value="all">{t("cockpitDashboard.allSeverities")}</option>
              <option value="abnormal">
                {t("cockpitDashboard.abnormalOnly")}
              </option>
              <option value="error">
                {t("settings.requestHealth.severityError")}
              </option>
              <option value="warning">
                {t("settings.requestHealth.severityWarning")}
              </option>
            </select>
          </div>
          {visible.length > 0 ? (
            <>
              <p className="text-xs text-muted-foreground" role="status">
                {t("cockpitDashboard.matches", {
                  shown: visible.length,
                  total: matches.length,
                })}
              </p>
              <ul className="divide-y rounded-md border border-border">
                {visible.map(({ entry, findings, key, severity }) => {
                  const isExpanded =
                    key ===
                    (expanded === undefined ? observations[0]?.key : expanded);
                  return (
                    <li key={key} className="text-xs">
                      <button
                        type="button"
                        aria-expanded={isExpanded}
                        onClick={() => setExpanded(isExpanded ? null : key)}
                        className="flex w-full flex-wrap items-center gap-x-3 gap-y-1 rounded-sm px-3 py-2.5 text-start hover:bg-muted/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                      >
                        <ChevronDown
                          className={cn(
                            "size-3.5 shrink-0",
                            isExpanded && "rotate-180",
                          )}
                          aria-hidden
                        />
                        <Badge
                          role="img"
                          aria-label={severityLabel[severity]}
                          variant={
                            severity === "error" ? "destructive" : "outline"
                          }
                        >
                          {severityLabel[severity]}
                        </Badge>
                        <span className="break-words font-medium">
                          {entry.providerName} · {entry.model}
                        </span>
                        <time
                          dateTime={entry.generatedAt}
                          className="text-muted-foreground"
                        >
                          {format.time(entry.generatedAt)}
                        </time>
                        <span className="text-muted-foreground">
                          {entry.reviewAction ??
                            t("settings.requestHealth.actionNone")}
                        </span>
                      </button>
                      {isExpanded && (
                        <div className="space-y-2 px-4 pb-3 pt-1">
                          <dl className="grid gap-2 sm:grid-cols-3">
                            {[
                              [
                                "cockpitDashboard.payloadBytes",
                                `${requestHealthBytes(entry.optimizedBytes)} / ${requestHealthBytes(entry.thresholdBytes)}`,
                              ],
                              [
                                "settings.requestHealth.estimatedInputTokens",
                                format.number(entry.estimatedInputTokens),
                              ],
                              [
                                "settings.requestHealth.items",
                                format.number(entry.itemCount),
                              ],
                              [
                                "settings.requestHealth.removed",
                                requestHealthBytes(entry.bytesRemoved),
                              ],
                              [
                                "settings.requestHealth.mediaBytes",
                                requestHealthBytes(entry.mediaBytes),
                              ],
                            ].map(([label, value]) => (
                              <div key={label}>
                                <dt className="text-muted-foreground">
                                  {t(label)}
                                </dt>
                                <dd>{value}</dd>
                              </div>
                            ))}
                            {entry.traceId && (
                              <div>
                                <dt className="text-muted-foreground">
                                  {t("cockpitDashboard.sourceTrace")}
                                </dt>
                                <dd className="break-all font-mono">
                                  {entry.traceId}
                                </dd>
                              </div>
                            )}
                          </dl>
                          {findings.length > 0 && (
                            <ul className="space-y-1 border-t border-border pt-2">
                              {findings.map((finding, index) => (
                                <li
                                  key={`${finding.code}-${index}`}
                                  className={cn("break-words", {
                                    "text-red-800 dark:text-red-200":
                                      findingSeverity(finding) === "error",
                                    "text-amber-700 dark:text-amber-300":
                                      findingSeverity(finding) === "warning",
                                    "text-muted-foreground":
                                      findingSeverity(finding) === "info",
                                  })}
                                >
                                  <code className="me-2 font-semibold">
                                    {finding.code}
                                  </code>
                                  {finding.detail}
                                  <p className="mt-1 leading-relaxed text-muted-foreground">
                                    {t(findingHelpKey(finding.code))}
                                  </p>
                                </li>
                              ))}
                            </ul>
                          )}
                        </div>
                      )}
                    </li>
                  );
                })}
              </ul>
              {visible.length < matches.length && (
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => setVisibleCount((count) => count + PAGE_SIZE)}
                >
                  {t("cockpitDashboard.more")}
                </Button>
              )}
            </>
          ) : (
            <ReadState>
              {t(
                filter === "abnormal" && !query && abnormalCount === 0
                  ? "cockpitDashboard.noAbnormal"
                  : "cockpitDashboard.noFilterMatches",
              )}
            </ReadState>
          )}
        </>
      ) : (
        <ReadState>
          {t(
            scope
              ? "cockpitDashboard.noFilterMatches"
              : "cockpitDashboard.noObservations",
          )}
        </ReadState>
      )}
    </div>
  );
}

export interface CockpitWatchdogOptions {
  refreshVersion: number;
  focusOnMount: boolean;
  onOpenSettings?: () => void;
  onLoadingChange?: (loading: boolean) => void;
}

interface CockpitDashboardProps {
  overview?: RequestHealthOverview;
  overviewRefreshing: boolean;
  overviewFailed: boolean;
  throughputMinutes?: ThroughputMinutes;
  onThroughputMinutesChange?: (minutes: ThroughputMinutes) => void;
  snapshot?: RequestHealthSnapshot;
  observationsRefreshing: boolean;
  observationsFailed: boolean;
  actions?: ReactNode;
  retryActivity?: ReactNode;
  codexCompatibility?: ReactNode;
  codexStorageHygiene?: ReactNode;
  codexAgentActivity?: ReactNode;
  codexGuidelineSignals?: ReactNode;
  agentsTemplate?: ReactNode;
  responsesContract?: ReactNode;
  watchdog?: CockpitWatchdogOptions;
}

export function CockpitDashboard({
  overview,
  overviewRefreshing,
  overviewFailed,
  throughputMinutes,
  onThroughputMinutesChange,
  snapshot,
  observationsRefreshing,
  observationsFailed,
  actions,
  retryActivity,
  codexCompatibility,
  codexStorageHygiene,
  codexAgentActivity,
  codexGuidelineSignals,
  agentsTemplate,
  responsesContract,
  watchdog,
}: CockpitDashboardProps) {
  const { t } = useTranslation();
  const format = useMetricsFormat();
  const overviewFresh =
    !!overview &&
    !overviewFailed &&
    !overviewRefreshing &&
    isRequestHealthOverviewFresh(overview.capturedAt);
  const throughput = overview?.throughput;
  // The request log comparison uses whole-second time bounds.
  const capturedSecond =
    Math.floor(Date.parse(overview?.capturedAt ?? "") / 1000) * 1000;
  const currentStart =
    capturedSecond - (throughput?.currentMinutes ?? 0) * MINUTE_MS;
  const incidentWindows =
    overviewFresh &&
    throughput?.cohorts.some(({ scope }) => scope.openAiOfficial) &&
    Number.isFinite(capturedSecond)
      ? [
          {
            title: t(throughputWindowLabel(throughput.currentMinutes)),
            startMs: currentStart,
            endMs: capturedSecond + 1000,
          },
          {
            title: t("requestHealthThroughput.baseline", {
              hours: throughput.baselineHours,
            }),
            startMs: currentStart - throughput.baselineHours * HOUR_MS,
            endMs: currentStart,
          },
          {
            title: t("requestHealthThroughput.week", {
              days: throughput.weekHours / 24,
            }),
            startMs: currentStart - throughput.weekHours * HOUR_MS,
            endMs: currentStart,
          },
        ]
      : undefined;
  const timelineId = useId();
  const timelineHeading = useRef<HTMLHeadingElement>(null);
  const sectionId = useId();
  const throughputHeading = useRef<HTMLHeadingElement>(null);
  const requestHeading = useRef<HTMLHeadingElement>(null);
  const retryHeading = useRef<HTMLHeadingElement>(null);
  const lifecycleHeading = useRef<HTMLHeadingElement>(null);
  const watchdogHeading = useRef<HTMLHeadingElement>(null);
  const watchdogId = `${sectionId}-watchdog`;
  const focusWatchdog = watchdog?.focusOnMount;
  useEffect(() => {
    if (focusWatchdog) watchdogHeading.current?.focus();
  }, [focusWatchdog]);
  const targets = {
    throughput: throughputHeading,
    requests: requestHeading,
    retries: retryHeading,
    lifecycle: lifecycleHeading,
  };
  const controls = {
    throughput: `${sectionId}-throughput`,
    requests: overview ? `${sectionId}-requests` : undefined,
    retries: overview || retryActivity ? `${sectionId}-retries` : undefined,
    lifecycle: overview ? `${sectionId}-lifecycle` : undefined,
  };
  const [findingScope, setFindingScope] = useState<RequestHealthFindingScope>();
  const findingsCount = snapshot?.config.enabled
    ? snapshot.diagnostics.reduce((count, request) => {
        const severity = diagnosticSeverity(request);
        return count + Number(severity === "warning" || severity === "error");
      }, 0)
    : null;

  function showTimeline(scope?: RequestHealthFindingScope) {
    setFindingScope(scope);
    timelineHeading.current?.focus();
  }

  function showDetail(target: CockpitDetailTarget) {
    targets[target].current?.focus();
  }

  return (
    <div className="min-w-0 space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border pb-3">
        <div className="min-w-0 space-y-1">
          <h3 className="text-xl font-semibold tracking-tight">
            {t("cockpitDashboard.overview")}
          </h3>
          {overview && (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.capturedAt", {
                time: format.time(overview.capturedAt),
              })}
            </p>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {watchdog && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              aria-controls={watchdogId}
              onClick={() => watchdogHeading.current?.focus()}
              className="gap-1.5"
            >
              <ShieldCheck className="size-4" aria-hidden="true" />
              {t("cockpitDashboard.watchdog")}
            </Button>
          )}
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-controls={timelineId}
            onClick={() => showTimeline()}
            className={cn("gap-1.5", !!findingsCount && "text-destructive")}
          >
            <ShieldAlert className="size-4" aria-hidden="true" />
            {t("cockpitDashboard.requestFindings")}
            {findingsCount !== null && (
              <span className="tabular-nums">
                {format.number(findingsCount)}
              </span>
            )}
          </Button>
          {actions}
        </div>
      </div>
      {overviewRefreshing ? (
        <p role="status" className="text-xs text-muted-foreground">
          {t(
            overview
              ? "cockpitDashboard.refreshing"
              : "cockpitDashboard.loading",
          )}
        </p>
      ) : overviewFailed || (overview && !overviewFresh) ? (
        <ReadState alert>
          {t(
            overview
              ? "cockpitDashboard.stale"
              : "cockpitDashboard.unavailable",
          )}
        </ReadState>
      ) : null}
      <CockpitSummary
        overview={overview}
        throughputMinutes={throughputMinutes}
        loading={overviewRefreshing && !overview}
        controls={controls}
        onOpen={showDetail}
      />
      <CockpitCardLayout
        items={[
          {
            id: "responses-contract",
            label: t("settings.requestHealth.contractTitle"),
            width: "full",
            placeFirstIfNew: true,
            content: responsesContract,
          },
          {
            id: "openai-status",
            label: t("requestHealthThroughput.publicTitle"),
            width: "full",
            placeFirstIfNew: true,
            content: <CockpitOpenAIStatusCard windows={incidentWindows} />,
          },
          {
            id: "throughput",
            label: t("requestHealthThroughput.title"),
            width: "wide",
            content: (
              <CockpitThroughput
                sectionId={controls.throughput}
                headingRef={throughputHeading}
                metrics={throughput}
                throughputMinutes={throughputMinutes}
                onThroughputMinutesChange={onThroughputMinutesChange}
                refreshing={overviewRefreshing}
                capturedAt={overview?.capturedAt ?? ""}
                overviewFresh={overviewFresh}
                snapshot={snapshot}
                observationsFresh={
                  !observationsFailed && !observationsRefreshing
                }
                timeline={{ id: timelineId, inspectFindings: showTimeline }}
              />
            ),
          },
          {
            id: "request-outcomes",
            label: t("cockpitDashboard.requestOutcomes"),
            content: (
              <RequestOutcomesChart
                requestLog={overview?.requestLog}
                requestDetailsId={controls.requests}
                onOpenRequests={() => showDetail("requests")}
              />
            ),
          },
          {
            id: "reasoning-effort",
            label: t("cockpitEffort.title"),
            width: "full",
            content: <CockpitReasoningEffort />,
          },
          {
            id: "request-log",
            label: t("cockpitDashboard.proxyTitle"),
            content: overview && (
              <RequestLogSection
                id={controls.requests}
                headingRef={requestHeading}
                requestLog={overview.requestLog}
              />
            ),
          },
          {
            id: "retries",
            label: t("cockpitDashboard.retryTitle"),
            content: (overview || retryActivity) && (
              <RetrySection
                id={controls.retries}
                headingRef={retryHeading}
                retries={overview?.retries}
              >
                {retryActivity}
              </RetrySection>
            ),
          },
          {
            id: "lifecycle",
            label: t("cockpitDashboard.lifecycleTitle"),
            content: overview && (
              <LifecycleSection
                id={controls.lifecycle}
                headingRef={lifecycleHeading}
                lifecycle={overview.lifecycle}
              />
            ),
          },
          {
            id: "codex-compatibility",
            label: t("codexCompatibility.title"),
            content: codexCompatibility,
          },
          {
            id: "codex-storage-hygiene",
            label: t("cockpitDashboard.storageHygiene.title"),
            content: codexStorageHygiene,
          },
          {
            id: "codex-agent-activity",
            label: t("cockpitDashboard.agentActivity.title"),
            content: codexAgentActivity,
          },
          {
            id: "codex-guideline-signals",
            label: t("cockpitDashboard.guidelineSignals.title"),
            content: codexGuidelineSignals,
          },
          {
            id: "agents-template",
            label: t("cockpitDashboard.agentsTemplate.title"),
            width: "wide",
            content: agentsTemplate,
          },
          {
            id: "watchdog",
            label: t("cockpitDashboard.watchdogTitle"),
            width: "wide",
            content: watchdog && (
              <WatchdogStatusPanel
                id={watchdogId}
                headingRef={watchdogHeading}
                refreshVersion={watchdog.refreshVersion}
                onOpenSettings={watchdog.onOpenSettings}
                onLoadingChange={watchdog.onLoadingChange}
              />
            ),
          },
          {
            id: "timeline",
            label: t("settings.requestHealth.timeline"),
            width: "full",
            content: (
              <Section
                id={timelineId}
                headingRef={timelineHeading}
                icon={
                  <ShieldAlert
                    className="size-4 shrink-0 text-primary"
                    aria-hidden
                  />
                }
                title={t("settings.requestHealth.timeline")}
              >
                <p className="text-xs text-muted-foreground">
                  {t("cockpitDashboard.observationsWindow", {
                    limit: RETAINED_OBSERVATIONS_LIMIT,
                  })}
                </p>
                {findingScope && (
                  <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border bg-muted/40 px-3 py-2">
                    <p className="min-w-0 break-words text-xs" role="status">
                      {t("cockpitDashboard.findingScope", {
                        model: findingScope.model,
                        provider: findingScope.providerId,
                        start: format.time(
                          new Date(findingScope.startMs).toISOString(),
                        ),
                        end: format.time(
                          new Date(findingScope.endMs).toISOString(),
                        ),
                      })}
                    </p>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => showTimeline()}
                    >
                      {t("cockpitDashboard.clearFindingScope")}
                    </Button>
                  </div>
                )}
                {observationsFailed && (
                  <ReadState alert>
                    {t(
                      snapshot
                        ? "cockpitDashboard.advisoryStale"
                        : "cockpitDashboard.advisoryUnavailable",
                    )}
                  </ReadState>
                )}
                {snapshot ? (
                  snapshot.config.enabled ? (
                    <RequestObservations
                      key={findingScope ? JSON.stringify(findingScope) : "all"}
                      diagnostics={snapshot.diagnostics}
                      scope={findingScope}
                    />
                  ) : (
                    <ReadState>{t("cockpitDashboard.advisoryOff")}</ReadState>
                  )
                ) : !observationsFailed ? (
                  <p role="status" className="text-xs text-muted-foreground">
                    {t("cockpitDashboard.advisoryLoading")}
                  </p>
                ) : null}
              </Section>
            ),
          },
        ]}
      />
    </div>
  );
}
