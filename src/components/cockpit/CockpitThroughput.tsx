import { useId, useState, type Ref } from "react";
import type { ReactNode } from "react";
import {
  CircleAlert,
  CircleHelp,
  CircleX,
  Clock,
  Gauge,
  ShieldAlert,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import {
  scopedRequestFindings,
  throughputCause,
  throughputSignalTotal,
  type RequestHealthFindingScope,
  type ThroughputCause,
} from "@/lib/requestHealthDisplay";
import { suspiciousInstructionCategories } from "@/lib/suspiciousInstruction";
import { useSuspiciousInstructionActivity } from "@/hooks/useSuspiciousInstructionActivity";
import { cn } from "@/lib/utils";
import type {
  RequestHealthSnapshot,
  RequestHealthThroughputCohort,
  RequestHealthThroughputMetrics,
  RequestHealthThroughputWindow,
  ThroughputMinutes,
  RequestHealthAgentScope,
} from "@/types/proxy";

const MINUTE_MS = 60 * 1000;
const THROUGHPUT_WINDOWS = [1, 60] as const;

// Every cause has a translated title, an icon, and a distinct surface. The
// text always carries the meaning; color is only a secondary cue.
const CAUSE_VISUALS = {
  local_queue: {
    icon: Clock,
    surface:
      "border-orange-500/30 bg-orange-500/10 text-orange-800 dark:text-orange-300",
    title: "requestHealthThroughput.localQueueCause",
  },
  protocol_mismatch: {
    icon: CircleX,
    surface: "border-red-500/25 bg-red-500/10 text-red-800 dark:text-red-300",
    title: "requestHealthThroughput.protocolMismatchCause",
  },
  rate_limit: {
    icon: CircleAlert,
    surface:
      "border-amber-500/30 bg-amber-500/10 text-amber-800 dark:text-amber-300",
    title: "requestHealthThroughput.rateLimitCause",
  },
  upstream_unavailable: {
    icon: CircleX,
    surface: "border-red-500/25 bg-red-500/10 text-red-800 dark:text-red-300",
    title: "requestHealthThroughput.upstreamCause",
  },
  stream_interrupted: {
    icon: CircleAlert,
    surface:
      "border-amber-500/30 bg-amber-500/10 text-amber-800 dark:text-amber-300",
    title: "requestHealthThroughput.streamCause",
  },
  delayed_start: {
    icon: Clock,
    surface:
      "border-amber-500/30 bg-amber-500/10 text-amber-800 dark:text-amber-300",
    title: "requestHealthThroughput.delayedCause",
  },
  unknown: {
    icon: CircleHelp,
    surface: "border-border bg-muted/60 text-muted-foreground",
    title: "requestHealthThroughput.unknownCause",
  },
} satisfies Record<
  ThroughputCause,
  { icon: typeof CircleAlert; surface: string; title: string }
>;

type WindowId = "current" | "baseline" | "week";
type WindowColumn = {
  id: WindowId;
  title: string;
  readings: RequestHealthThroughputWindow;
  relativeRate: number | null;
};

interface CockpitThroughputProps {
  metrics?: RequestHealthThroughputMetrics | null;
  throughputMinutes?: ThroughputMinutes;
  onThroughputMinutesChange?: (minutes: ThroughputMinutes) => void;
  agentScope?: RequestHealthAgentScope;
  onAgentScopeChange?: (scope: RequestHealthAgentScope) => void;
  children?: ReactNode;
  refreshing?: boolean;
  capturedAt: string;
  overviewFresh: boolean;
  snapshot?: RequestHealthSnapshot;
  observationsFresh: boolean;
  sectionId?: string;
  headingRef?: Ref<HTMLHeadingElement>;
  timeline?: {
    id: string;
    inspectFindings: (scope: RequestHealthFindingScope) => void;
  };
}

export function throughputWindowLabel(minutes: ThroughputMinutes) {
  return minutes === 60
    ? "requestHealthThroughput.currentHour"
    : "requestHealthThroughput.currentMinute";
}

export function preferredThroughputCohort(
  metrics?: RequestHealthThroughputMetrics | null,
): RequestHealthThroughputCohort | undefined {
  let preferred = metrics?.cohorts[0];
  let largestSlowdown = 0;
  for (const cohort of metrics?.cohorts ?? []) {
    const { status, slowdownPercent } = cohort.comparison;
    if (
      status === "slower" &&
      slowdownPercent !== null &&
      Number.isFinite(slowdownPercent) &&
      slowdownPercent > largestSlowdown
    ) {
      preferred = cohort;
      largestSlowdown = slowdownPercent;
    }
  }
  return preferred;
}

/**
 * The overview headline uses the cohort with the most eligible current
 * samples. This keeps the headline representative while the detailed view can
 * still focus on the largest slowdown.
 */
export function headlineThroughputCohort(
  metrics?: RequestHealthThroughputMetrics | null,
): RequestHealthThroughputCohort | undefined {
  let headline: RequestHealthThroughputCohort | undefined;
  for (const cohort of metrics?.cohorts ?? []) {
    if (
      !headline ||
      cohort.current.sampleCount > headline.current.sampleCount
    ) {
      headline = cohort;
    }
  }
  return headline;
}

function SlowdownCause({
  cohort,
  metrics,
}: {
  cohort: RequestHealthThroughputCohort;
  metrics: RequestHealthThroughputMetrics;
}) {
  const { i18n, t } = useTranslation();
  const cause = throughputCause(cohort, metrics.slowdownThresholdPercent);
  const { icon: Icon, surface, title } = CAUSE_VISUALS[cause];
  const current = cohort.signals?.current;
  const baseline = cohort.signals?.baseline;
  const number = new Intl.NumberFormat(i18n?.resolvedLanguage);
  const currentCounts = {
    rate: number.format(current?.rateLimited ?? 0),
    gateway: number.format(current?.upstreamUnavailable ?? 0),
    interrupted: number.format(current?.streamInterrupted ?? 0),
    localQueue: number.format(current?.localQueue ?? 0),
    protocolMismatch: number.format(current?.protocolMismatch ?? 0),
  };
  const baselineCounts = {
    rate: number.format(baseline?.rateLimited ?? 0),
    gateway: number.format(baseline?.upstreamUnavailable ?? 0),
    interrupted: number.format(baseline?.streamInterrupted ?? 0),
    localQueue: number.format(baseline?.localQueue ?? 0),
    protocolMismatch: number.format(baseline?.protocolMismatch ?? 0),
  };
  const hints: Record<ThroughputCause, string> = {
    local_queue: t("requestHealthThroughput.localQueueHint", {
      count: currentCounts.localQueue,
    }),
    protocol_mismatch: t("requestHealthThroughput.protocolMismatchHint", {
      count: currentCounts.protocolMismatch,
    }),
    rate_limit: t("requestHealthThroughput.rateLimitHint", {
      count: currentCounts.rate,
    }),
    upstream_unavailable: t("requestHealthThroughput.upstreamHint", {
      count: currentCounts.gateway,
    }),
    stream_interrupted: t("requestHealthThroughput.streamHint", {
      count: currentCounts.interrupted,
    }),
    delayed_start: t("requestHealthThroughput.delayedHint"),
    unknown: t("requestHealthThroughput.unknownHint"),
  };

  return (
    <>
      <div
        role="status"
        className={cn(
          "flex flex-wrap items-start gap-2 rounded-md border px-3 py-2 text-xs",
          surface,
        )}
      >
        <Icon className="mt-0.5 size-4 shrink-0" aria-hidden />
        <div className="min-w-0 space-y-0.5">
          <p className="font-semibold">{t(title)}</p>
          <p>{hints[cause]}</p>
          {throughputSignalTotal(current) > 0 && (
            <p>
              {t("requestHealthThroughput.signalCounts", {
                rate: currentCounts.rate,
                gateway: currentCounts.gateway,
                interrupted: currentCounts.interrupted,
              })}
            </p>
          )}
          {throughputSignalTotal(baseline) > 0 && (
            <p>
              {t("requestHealthThroughput.signalBaseline", {
                hours: metrics.baselineHours,
                rate: baselineCounts.rate,
                gateway: baselineCounts.gateway,
                interrupted: baselineCounts.interrupted,
              })}
            </p>
          )}
        </div>
      </div>
      <p className="text-[11px] text-muted-foreground">
        {t("requestHealthThroughput.causeNote")}
      </p>
    </>
  );
}

function SlowdownEvidence({
  cohort,
  metrics,
  capturedAt,
  snapshot,
  observationsFresh,
  timeline,
}: Pick<
  CockpitThroughputProps,
  "capturedAt" | "snapshot" | "observationsFresh" | "timeline"
> & {
  cohort: RequestHealthThroughputCohort;
  metrics: RequestHealthThroughputMetrics;
}) {
  const { t } = useTranslation();
  const factor = 1 + metrics.slowdownThresholdPercent / 100;
  const references = [cohort.baseline, cohort.week].filter(
    ({ sampleCount }) => sampleCount >= metrics.minimumSamples,
  );
  const firstEvent = cohort.current.ttftP50Ms;
  const referenceFirstEvents = references.flatMap(({ ttftP50Ms }) =>
    ttftP50Ms !== null && ttftP50Ms > 0 ? [ttftP50Ms] : [],
  );
  const firstEventSlow =
    firstEvent !== null &&
    referenceFirstEvents.some((reference) => firstEvent >= reference * factor);
  const firstEventStable =
    firstEvent !== null &&
    referenceFirstEvents.length > 0 &&
    referenceFirstEvents.every((reference) => firstEvent < reference * factor);
  const input = cohort.current.inputTokensP50;
  const inputGrew =
    input !== null &&
    references.some(
      ({ inputTokensP50 }) =>
        inputTokensP50 !== null &&
        inputTokensP50 > 0 &&
        input >= inputTokensP50 * factor,
    );
  const { appType, providerId, model } = cohort.scope;
  const endMs = Date.parse(capturedAt);
  const scope =
    providerId !== null && model !== null
      ? {
          appType,
          providerId,
          model,
          startMs: endMs - metrics.currentMinutes * MINUTE_MS,
          endMs,
        }
      : null;
  let payloadCount = 0;
  let structuralCount = 0;
  if (scope && observationsFresh && snapshot?.config.enabled) {
    for (const diagnostic of snapshot.diagnostics) {
      const findings = scopedRequestFindings(diagnostic, scope);
      if (findings?.payload) payloadCount += 1;
      if (findings?.structural) structuralCount += 1;
    }
  }

  return (
    <>
      <div className="space-y-1.5 text-xs">
        <h5 className="font-semibold">
          {t("requestHealthThroughput.triageTitle")}
        </h5>
        <ul className="list-disc space-y-1 pl-4 text-muted-foreground">
          {!cohort.scope.openAiOfficial && (
            <li>{t("requestHealthThroughput.otherProviderHint")}</li>
          )}
          {firstEventSlow && (
            <li>{t("requestHealthThroughput.firstEventHint")}</li>
          )}
          {firstEventStable && (
            <li>{t("requestHealthThroughput.outputHint")}</li>
          )}
          {inputGrew && <li>{t("requestHealthThroughput.inputHint")}</li>}
          {payloadCount > 0 && (
            <li>
              {t("requestHealthThroughput.payloadHint", {
                count: payloadCount,
              })}
            </li>
          )}
          {structuralCount > 0 && (
            <li>
              {t("requestHealthThroughput.schemaHint", {
                count: structuralCount,
              })}
            </li>
          )}
        </ul>
        {timeline && scope && (payloadCount > 0 || structuralCount > 0) && (
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-controls={timeline.id}
            onClick={() => timeline.inspectFindings(scope)}
          >
            {t("requestHealthThroughput.inspectFindings")}
          </Button>
        )}
      </div>
    </>
  );
}

function OutputRateChart({
  windows,
  headingId,
}: {
  windows: WindowColumn[];
  headingId: string;
}) {
  const { i18n, t } = useTranslation();
  const locale = i18n?.resolvedLanguage;
  const number = new Intl.NumberFormat(locale, { maximumFractionDigits: 1 });
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 1,
    signDisplay: "exceptZero",
  });
  const unavailable = t("cockpitDashboard.metricUnavailable");
  const maximumRate =
    Math.max(
      ...windows.map(
        ({ readings }) =>
          readings.outputTokensPerSecondMax ??
          readings.outputTokensPerSecondP50 ??
          0,
      ),
    ) || 1;

  return (
    <div
      role="region"
      aria-labelledby={headingId}
      tabIndex={0}
      className="overflow-x-auto overscroll-x-contain rounded-md border border-border focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    >
      <table className="w-full min-w-[28rem] table-fixed break-words text-left text-xs">
        <caption className="sr-only">
          {t("requestHealthThroughput.title")}
        </caption>
        <colgroup>
          <col className="w-1/5" />
          <col />
          <col />
          <col className="w-1/6" />
        </colgroup>
        <thead className="bg-muted/40 text-muted-foreground">
          <tr>
            <td />
            <th scope="col" className="px-3 py-2 font-medium">
              {t("requestHealthThroughput.medianRate")}
            </th>
            <th scope="col" className="px-3 py-2 font-medium">
              {t("requestHealthThroughput.highestRate")}
            </th>
            <th scope="col" className="px-3 py-2 text-right font-medium">
              {t("requestHealthThroughput.samples")}
            </th>
          </tr>
        </thead>
        <tbody className="divide-y divide-border/60">
          {windows.map(({ id, title, readings, relativeRate }) => {
            const rate = readings.outputTokensPerSecondP50;
            const highestRate =
              readings.outputTokensPerSecondMax ?? rate ?? null;
            return (
              <tr key={id} className={cn(id === "current" && "bg-primary/5")}>
                <th scope="row" className="px-3 py-2.5 text-left font-medium">
                  {title}
                </th>
                <td className="space-y-1.5 px-3 py-2.5 tabular-nums">
                  <div className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                    <span
                      className={cn(
                        "font-semibold",
                        id === "current" ? "text-xl" : "text-sm",
                      )}
                    >
                      {rate === null
                        ? unavailable
                        : t("requestHealthThroughput.tokensPerSecond", {
                            value: number.format(rate),
                          })}
                    </span>
                    {relativeRate !== null && (
                      <span className="text-[11px] text-muted-foreground">
                        {t("requestHealthThroughput.comparisonChange", {
                          percent: percent.format(relativeRate - 1),
                        })}
                      </span>
                    )}
                  </div>
                  {rate !== null && (
                    <div
                      className="h-2.5 overflow-hidden rounded-sm bg-muted"
                      aria-hidden
                    >
                      <div
                        className={cn(
                          "h-full rounded-sm",
                          id === "current"
                            ? "bg-primary"
                            : "bg-muted-foreground/50",
                        )}
                        style={{ width: `${(100 * rate) / maximumRate}%` }}
                      />
                    </div>
                  )}
                </td>
                <td className="space-y-1.5 px-3 py-2.5 tabular-nums">
                  <span className="font-medium">
                    {highestRate === null
                      ? unavailable
                      : t("requestHealthThroughput.tokensPerSecond", {
                          value: number.format(highestRate),
                        })}
                  </span>
                  {highestRate !== null && (
                    <div
                      className="h-2.5 overflow-hidden rounded-sm bg-muted"
                      aria-hidden
                    >
                      <div
                        className="h-full rounded-sm bg-emerald-500/70"
                        style={{
                          width: `${(100 * highestRate) / maximumRate}%`,
                        }}
                      />
                    </div>
                  )}
                </td>
                <td className="px-3 py-2.5 text-right tabular-nums">
                  {number.format(readings.sampleCount)}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function MeasurementDetails({
  windows,
  metrics,
}: {
  windows: WindowColumn[];
  metrics: RequestHealthThroughputMetrics;
}) {
  const { i18n, t } = useTranslation();
  const headingId = useId();
  const number = new Intl.NumberFormat(i18n?.resolvedLanguage, {
    maximumFractionDigits: 1,
  });
  const unavailable = t("cockpitDashboard.metricUnavailable");
  const rowLabels = [
    ["ttftP50Ms", "medianFirstEvent"],
    ["ttftP95Ms", "p95FirstEvent"],
    ["inputTokensP50", "medianInput"],
  ] as const;

  return (
    <details className="rounded-md border border-border text-xs">
      <summary
        id={headingId}
        className="cursor-pointer rounded-md px-3 py-2 font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        {t("requestHealthThroughput.measurementDetails")}
      </summary>
      {windows.length > 0 && (
        <div
          role="region"
          aria-labelledby={headingId}
          tabIndex={0}
          className="overflow-x-auto border-y border-border focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <table
            aria-labelledby={headingId}
            className="w-full min-w-[22rem] break-words text-left"
          >
            <thead className="bg-muted/40 text-muted-foreground">
              <tr>
                <td />
                {windows.map(({ id, title }) => (
                  <th key={id} scope="col" className="px-2.5 py-2 font-medium">
                    {title}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-border/60">
              {rowLabels.map(([field, label]) => (
                <tr key={field}>
                  <th scope="row" className="px-2.5 py-2 text-left font-medium">
                    {t(`requestHealthThroughput.${label}`)}
                  </th>
                  {windows.map(({ id, readings }) => {
                    const value = readings[field];
                    return (
                      <td key={id} className="px-2.5 py-2 tabular-nums">
                        {value === null
                          ? unavailable
                          : field === "inputTokensP50"
                            ? number.format(value)
                            : t("cockpitDashboard.milliseconds", {
                                value: number.format(value),
                              })}
                      </td>
                    );
                  })}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <div className="space-y-1 px-3 py-2 text-muted-foreground">
        <p>
          {t("requestHealthThroughput.measurement", {
            tokens: metrics.minimumOutputTokens,
            duration: metrics.minimumOutputDurationMs,
          })}
        </p>
        <p>
          {t("requestHealthThroughput.windows", {
            day: metrics.baselineHours,
            week: metrics.weekHours / 24,
          })}
        </p>
        {metrics.coverage.week.sampleCapped && (
          <p>{t("requestHealthThroughput.weekSampled")}</p>
        )}
      </div>
    </details>
  );
}

export function CockpitThroughput(props: CockpitThroughputProps) {
  const {
    metrics,
    throughputMinutes = metrics?.currentMinutes ?? 1,
    onThroughputMinutesChange,
    agentScope = "all",
    onAgentScopeChange,
    children,
    refreshing,
    sectionId,
    headingRef,
  } = props;
  const { i18n, t } = useTranslation();
  const selectId = useId();
  const headingId = useId();
  const [selectedKey, setSelectedKey] = useState<string>();
  const options = metrics?.cohorts.map((cohort, index) => {
    const { appType, providerId, providerName, model } = cohort.scope;
    return {
      cohort,
      key: JSON.stringify([
        appType,
        providerId,
        model,
        providerId === null || model === null ? index : null,
      ]),
      label: [
        appType,
        providerName ??
          providerId ??
          t("requestHealthThroughput.unknownProvider"),
        model ?? t("requestHealthThroughput.unknownModel"),
      ].join(" · "),
    };
  });
  const preferredCohort = preferredThroughputCohort(metrics);
  const selected =
    options?.find(({ key }) => key === selectedKey) ??
    options?.find(({ cohort }) => cohort === preferredCohort);
  const cohort = selected?.cohort;
  const windows: { id: WindowId; title: string }[] = metrics
    ? [
        {
          id: "current",
          title: t(throughputWindowLabel(metrics.currentMinutes)),
        },
        {
          id: "baseline",
          title: t("requestHealthThroughput.baseline", {
            hours: metrics.baselineHours,
          }),
        },
        {
          id: "week",
          title: t("requestHealthThroughput.week", {
            days: metrics.weekHours / 24,
          }),
        },
      ]
    : [];
  const cappedWindows = windows.filter(
    ({ id }) => metrics?.coverage[id].sampleCapped,
  );
  const measurements = cohort
    ? windows.map((window) => ({
        ...window,
        readings: cohort[window.id],
        relativeRate:
          window.id === "current"
            ? null
            : cohort.comparison[
                window.id === "baseline" ? "baselineRatio" : "weekRatio"
              ],
      }))
    : [];
  const slower = cohort?.comparison.status === "slower";
  const slowdown = cohort?.comparison.slowdownPercent;
  const locale = i18n?.resolvedLanguage;
  const suspicious = useSuspiciousInstructionActivity();
  const relevantHits = suspicious.filter(
    (hit) =>
      (!cohort?.scope.providerId ||
        hit.providerId === cohort.scope.providerId) &&
      (!cohort?.scope.model || hit.model === cohort.scope.model),
  );
  const tripwireCategories = Array.from(
    new Set(
      relevantHits.flatMap((hit) => suspiciousInstructionCategories(hit.flags)),
    ),
  );

  return (
    <section
      id={sectionId}
      className="min-w-0 space-y-3 rounded-lg border border-border bg-card p-4"
    >
      <h4
        id={headingId}
        ref={headingRef}
        tabIndex={headingRef ? -1 : undefined}
        className="flex items-center gap-2 rounded-sm text-sm font-semibold focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <Gauge className="size-4 shrink-0 text-primary" aria-hidden />
        {t("requestHealthThroughput.title")}
      </h4>
      {onThroughputMinutesChange && (
        <div
          role="group"
          aria-label={t("requestHealthThroughput.currentWindow")}
          className="flex flex-wrap gap-1.5"
        >
          {THROUGHPUT_WINDOWS.map((minutes) => (
            <Button
              key={minutes}
              type="button"
              size="sm"
              variant={minutes === throughputMinutes ? "secondary" : "outline"}
              aria-pressed={minutes === throughputMinutes}
              onClick={() => onThroughputMinutesChange(minutes)}
            >
              {t(throughputWindowLabel(minutes))}
            </Button>
          ))}
        </div>
      )}
      {onAgentScopeChange && (
        <div
          role="group"
          aria-label={t("cockpitDashboard.agentActivity.scope")}
          className="flex flex-wrap gap-1.5"
        >
          {(
            [
              ["all", "cockpitDashboard.agentActivity.scopeAll"],
              ["main", "cockpitDashboard.agentActivity.scopeMain"],
              ["subagent", "cockpitDashboard.agentActivity.scopeSubAgent"],
            ] as const
          ).map(([scope, label]) => (
            <Button
              key={scope}
              type="button"
              size="sm"
              variant={scope === agentScope ? "secondary" : "outline"}
              aria-pressed={scope === agentScope}
              onClick={() => onAgentScopeChange(scope)}
            >
              {t(label)}
            </Button>
          ))}
        </div>
      )}
      {metrics && selected && cohort ? (
        <>
          <label
            htmlFor={selectId}
            className="block space-y-1.5 text-xs font-medium"
          >
            <span>{t("requestHealthThroughput.cohort")}</span>
            <select
              id={selectId}
              value={selected.key}
              onChange={(event) => setSelectedKey(event.target.value)}
              className="block w-full rounded-md border border-input bg-background px-2.5 py-2 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              {options?.map(({ key, label }) => (
                <option key={key} value={key}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          {relevantHits.length > 0 && (
            <div
              role="status"
              className="flex flex-wrap items-start gap-2 rounded-md border border-red-500/25 bg-red-500/10 px-3 py-2 text-xs text-red-800 dark:text-red-300"
            >
              <ShieldAlert className="mt-0.5 size-4 shrink-0" aria-hidden />
              <div className="min-w-0 space-y-0.5">
                <p className="font-semibold">
                  {t("requestHealthThroughput.instructionTripwireTitle")}
                </p>
                <p>
                  {t("requestHealthThroughput.instructionTripwireHint", {
                    count: relevantHits.length,
                  })}
                </p>
                {tripwireCategories.length > 0 && (
                  <p>
                    {t(
                      "requestHealthThroughput.instructionTripwireCategories",
                      {
                        categories: tripwireCategories
                          .map((category) =>
                            t(
                              `requestHealthThroughput.instructionCategory.${category}`,
                            ),
                          )
                          .join(", "),
                      },
                    )}
                  </p>
                )}
              </div>
            </div>
          )}
          <OutputRateChart headingId={headingId} windows={measurements} />
          <p
            className={cn(
              "text-xs",
              slower
                ? "font-semibold text-destructive"
                : "text-muted-foreground",
            )}
          >
            {slower && slowdown != null
              ? t("requestHealthThroughput.slower", {
                  percent: new Intl.NumberFormat(locale, {
                    maximumFractionDigits: 1,
                  }).format(slowdown),
                })
              : cohort.comparison.status === "insufficient_data"
                ? t("requestHealthThroughput.insufficient", {
                    count: metrics.minimumSamples,
                  })
                : t("requestHealthThroughput.within", {
                    percent: metrics.slowdownThresholdPercent,
                  })}
          </p>
          {slower && props.overviewFresh && (
            <SlowdownCause cohort={cohort} metrics={metrics} />
          )}
          {slower && props.overviewFresh && (
            <SlowdownEvidence
              capturedAt={props.capturedAt}
              snapshot={props.snapshot}
              observationsFresh={props.observationsFresh}
              timeline={props.timeline}
              cohort={cohort}
              metrics={metrics}
            />
          )}
        </>
      ) : (
        <p className="rounded-md border border-dashed px-3 py-2 text-xs text-muted-foreground">
          {t(
            metrics
              ? "requestHealthThroughput.noSamples"
              : refreshing
                ? "cockpitDashboard.loading"
                : "requestHealthThroughput.unavailable",
          )}
        </p>
      )}
      {metrics && cappedWindows.length > 0 && (
        <p className="text-xs text-muted-foreground">
          {t("requestHealthThroughput.capped", {
            limit: new Intl.NumberFormat(locale).format(metrics.scanLimit),
            windows: cappedWindows.map(({ title }) => title).join(", "),
          })}
        </p>
      )}
      {children}
      {metrics && (
        <MeasurementDetails windows={measurements} metrics={metrics} />
      )}
    </section>
  );
}
