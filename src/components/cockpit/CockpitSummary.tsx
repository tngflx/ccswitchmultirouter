import {
  Activity,
  ArrowUpRight,
  Gauge,
  Power,
  RotateCcw,
  type LucideIcon,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "@/lib/utils";
import type { RequestHealthOverview, ThroughputMinutes } from "@/types/proxy";
import {
  headlineThroughputCohort,
  throughputWindowLabel,
} from "./CockpitThroughput";

export type CockpitDetailTarget =
  "throughput" | "requests" | "retries" | "lifecycle";

interface SummaryMetric {
  target: CockpitDetailTarget;
  label: string;
  icon: LucideIcon;
  value: string | null;
  scope: string;
  tone?: "warning" | "destructive";
  coverage?: string;
}

interface CockpitSummaryProps {
  overview?: RequestHealthOverview;
  throughputMinutes?: ThroughputMinutes;
  loading?: boolean;
  onOpen: (target: CockpitDetailTarget) => void;
  controls?: Partial<Record<CockpitDetailTarget, string>>;
}

function MetricCard({
  metric,
  onOpen,
  controls,
}: {
  metric: SummaryMetric;
  onOpen?: () => void;
  controls?: string;
}) {
  const { icon: Icon, label, value, scope, tone, coverage } = metric;
  const style =
    "flex min-w-0 flex-col gap-2 rounded-xl border border-border bg-card px-3.5 py-3 text-start shadow-sm";
  const content = (
    <>
      <span className="flex items-center gap-2">
        <span
          className={cn(
            "flex size-7 shrink-0 items-center justify-center rounded-md bg-primary/10 text-primary",
            tone === "warning" &&
              "bg-amber-500/10 text-amber-700 dark:text-amber-400",
            tone === "destructive" && "bg-destructive/10 text-destructive",
          )}
        >
          <Icon className="size-4" aria-hidden />
        </span>
        <span className="min-w-0 flex-1 text-xs font-semibold leading-tight">
          {label}
        </span>
        {onOpen && (
          <ArrowUpRight
            className="size-3.5 shrink-0 text-muted-foreground"
            aria-hidden
          />
        )}
      </span>
      <span
        className={cn(
          "text-2xl font-semibold leading-none tracking-tight tabular-nums",
          tone === "warning" && "text-amber-700 dark:text-amber-400",
          tone === "destructive" && "text-destructive",
          value === null && "text-muted-foreground/70",
        )}
        aria-hidden={value === null || undefined}
      >
        {value ?? "—"}
      </span>
      <span className="mt-auto text-xs leading-snug text-muted-foreground">
        {scope}
        {coverage && <> · {coverage}</>}
      </span>
    </>
  );

  if (!onOpen) {
    return <div className={style}>{content}</div>;
  }

  return (
    <button
      type="button"
      className={cn(
        style,
        "transition-colors hover:border-primary/40 hover:bg-primary/5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2",
      )}
      onClick={onOpen}
      aria-controls={controls}
    >
      {content}
    </button>
  );
}

export function CockpitSummary({
  overview,
  throughputMinutes = overview?.throughput?.currentMinutes ?? 1,
  loading,
  onOpen,
  controls,
}: CockpitSummaryProps) {
  const { t, i18n } = useTranslation();
  const locale = i18n?.resolvedLanguage || i18n?.language;
  const number = new Intl.NumberFormat(locale, { maximumFractionDigits: 1 });
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 2,
  });
  const noData = t(
    loading ? "cockpitDashboard.loading" : "cockpitDashboard.metricUnavailable",
  );
  const throughput = overview?.throughput;
  const cohort = headlineThroughputCohort(throughput);
  const outputRate = cohort?.current.outputTokensPerSecondP50;
  const highestOutputRate = cohort?.current.outputTokensPerSecondMax ?? null;
  const slowedCohorts =
    throughput?.cohorts.filter(
      ({ comparison }) => comparison.status === "slower",
    ).length ?? 0;
  const requestLog = overview?.requestLog;
  const requests = requestLog?.metrics;
  const retries = overview?.retries;
  const history = overview?.lifecycle.history;
  const recovery = overview?.lifecycle.recovery;
  const startupDetails: string[] = [];
  let throughputScope = noData;

  if (throughput) {
    throughputScope =
      cohort && outputRate != null
        ? [
            [
              cohort.scope.appType,
              cohort.scope.providerName ??
                cohort.scope.providerId ??
                t("requestHealthThroughput.unknownProvider"),
              cohort.scope.model ?? t("requestHealthThroughput.unknownModel"),
            ].join(" · "),
            t("cockpitDashboard.measuredStreams", {
              count: number.format(cohort.current.sampleCount),
            }),
            highestOutputRate != null
              ? t("requestHealthThroughput.highestObservedShort", {
                  value: t("requestHealthThroughput.tokensPerSecond", {
                    value: number.format(highestOutputRate),
                  }),
                })
              : "",
          ]
            .filter(Boolean)
            .join(" · ")
        : t("requestHealthThroughput.noSamples");
  }

  const throughputCoverage = [
    slowedCohorts
      ? `${t("cockpitDashboard.slowerCohorts")} · ${number.format(slowedCohorts)}`
      : "",
    throughput?.coverage.current.sampleCapped
      ? t("cockpitDashboard.sampled")
      : "",
  ]
    .filter(Boolean)
    .join(" · ");

  if (history?.latestStartupMs != null) {
    startupDetails.push(
      t("cockpitDashboard.latestStartupShort", {
        duration: t("cockpitDashboard.milliseconds", {
          value: number.format(history.latestStartupMs),
        }),
      }),
    );
  }
  if (recovery?.restartAttempts != null) {
    startupDetails.push(
      t("cockpitDashboard.restartAttemptsShort", {
        count: number.format(recovery.restartAttempts),
        minutes: number.format(recovery.windowMinutes),
      }),
    );
  }

  const metrics: SummaryMetric[] = [
    {
      target: "throughput",
      label: t("requestHealthThroughput.observedOutputRate", {
        window: t(throughputWindowLabel(throughputMinutes)),
      }),
      icon: Gauge,
      value:
        outputRate == null
          ? null
          : t("requestHealthThroughput.tokensPerSecond", {
              value: number.format(outputRate),
            }),
      scope: throughputScope,
      tone: slowedCohorts ? "warning" : undefined,
      coverage: throughputCoverage || undefined,
    },
    {
      target: "requests",
      label: t("cockpitDashboard.failed"),
      icon: Activity,
      value: requests ? number.format(requests.failed) : null,
      scope: requests
        ? requests.logged > 0
          ? t("cockpitDashboard.failureScope", {
              rate: percent.format(requests.failed / requests.logged),
              total: number.format(requests.logged),
              hours: number.format(requests.windowHours),
            })
          : t("cockpitDashboard.noLogged", {
              hours: number.format(requests.windowHours),
            })
        : noData,
      tone: requests?.failed ? "destructive" : undefined,
      coverage: [
        requests?.sampleCapped ? t("cockpitDashboard.sampled") : "",
        requestLog?.loggingEnabled === false
          ? t("cockpitDashboard.loggingPaused")
          : "",
      ]
        .filter(Boolean)
        .join(" · "),
    },
    {
      target: "retries",
      label: t("cockpitDashboard.streamDispatched"),
      icon: RotateCcw,
      value: retries ? number.format(retries.streamDispatched) : null,
      scope: retries
        ? t("cockpitDashboard.httpRetriesThisRun", {
            count: number.format(retries.transportRetries),
          })
        : overview
          ? t("cockpitDashboard.retryCollectionOff")
          : noData,
      tone: retries?.streamExhausted ? "warning" : undefined,
    },
    {
      target: "lifecycle",
      label: t("cockpitDashboard.starts"),
      icon: Power,
      value: history ? number.format(history.starts) : null,
      scope: startupDetails.join(" · ") || noData,
      tone: recovery?.restartAttempts ? "warning" : undefined,
    },
  ];

  return (
    <section
      aria-label={t("cockpitDashboard.summary")}
      className="grid grid-cols-1 gap-2.5 min-[360px]:grid-cols-2 md:grid-cols-4"
    >
      {metrics.map((metric) => (
        <MetricCard
          key={metric.target}
          metric={metric}
          controls={controls?.[metric.target]}
          onOpen={
            overview || metric.target === "throughput"
              ? () => onOpen(metric.target)
              : undefined
          }
        />
      ))}
    </section>
  );
}
