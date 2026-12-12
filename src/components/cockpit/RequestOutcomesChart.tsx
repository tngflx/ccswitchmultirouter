import { useId } from "react";
import { Activity, ArrowRight } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import type { RequestHealthOverview } from "@/types/proxy";

interface RequestOutcomesChartProps {
  requestLog?: RequestHealthOverview["requestLog"];
  onOpenRequests: () => void;
  requestDetailsId?: string;
}

function HourlyRequestVolume({
  counts,
  windowHours,
  number,
}: {
  counts?: number[];
  windowHours: number;
  number: Intl.NumberFormat;
}) {
  const { t } = useTranslation();
  const headingId = useId();

  if (!counts?.length || counts.length !== windowHours) {
    return (
      <p className="text-xs text-muted-foreground">
        {t("cockpitDashboard.hourlyVolumeUnavailable")}
      </p>
    );
  }

  const lastHour = counts[counts.length - 1];
  const peakHour = Math.max(...counts);
  const scale = Math.max(peakHour, 1);

  return (
    <figure
      aria-labelledby={headingId}
      className="space-y-2 border-t border-border/60 pt-3"
    >
      <figcaption id={headingId} className="text-xs font-medium">
        {t("cockpitDashboard.hourlyVolume")}
      </figcaption>
      <div className="space-y-1">
        <div
          aria-hidden="true"
          className="flex h-10 items-end gap-0.5 border-b border-border"
        >
          {counts.map((count, index) => (
            <div key={index} className="flex h-full min-w-0 flex-1 items-end">
              <span
                className={
                  index === counts.length - 1
                    ? "w-full rounded-t-sm bg-sky-700 dark:bg-sky-300"
                    : "w-full rounded-t-sm bg-sky-600/90 dark:bg-sky-500"
                }
                style={{ height: `${(count / scale) * 100}%` }}
              />
            </div>
          ))}
        </div>
        <div className="flex justify-between gap-2 text-xs text-muted-foreground">
          <span>
            {t("cockpitDashboard.earlierHours", {
              hours: number.format(windowHours),
            })}
          </span>
          <span>{t("cockpitDashboard.now")}</span>
        </div>
      </div>
      <dl className="flex flex-wrap gap-x-4 gap-y-1 text-xs">
        <div className="flex items-baseline gap-1.5">
          <dt className="text-muted-foreground">
            {t("cockpitDashboard.lastHour")}
          </dt>
          <dd className="font-medium tabular-nums">
            {number.format(lastHour)}
          </dd>
        </div>
        <div className="flex items-baseline gap-1.5">
          <dt className="text-muted-foreground">
            {t("cockpitDashboard.peakHour")}
          </dt>
          <dd className="font-medium tabular-nums">
            {number.format(peakHour)}
          </dd>
        </div>
      </dl>
    </figure>
  );
}

export function RequestOutcomesChart({
  requestLog,
  onOpenRequests,
  requestDetailsId,
}: RequestOutcomesChartProps) {
  const { t, i18n } = useTranslation();
  const chartTitleId = useId();
  const locale = i18n?.resolvedLanguage || i18n?.language;
  const number = new Intl.NumberFormat(locale);
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 2,
  });
  const metrics = requestLog?.metrics;
  const failureRate =
    metrics && metrics.logged > 0 ? metrics.failed / metrics.logged : null;
  const breakdown = metrics && [
    {
      label: t("cockpitDashboard.rateLimited"),
      value: metrics.rateLimited,
      color: "bg-amber-500 dark:bg-amber-400",
    },
    {
      label: t("cockpitDashboard.serverErrors"),
      value: metrics.serverErrors,
      color: "bg-red-500 dark:bg-red-400",
    },
    {
      label: t("cockpitDashboard.otherFailures"),
      value: metrics.failed - metrics.rateLimited - metrics.serverErrors,
      color: "bg-violet-500 dark:bg-violet-400",
    },
  ];

  return (
    <section
      aria-labelledby={chartTitleId}
      className="min-w-0 space-y-4 rounded-lg border border-border bg-card p-4"
    >
      <div className="space-y-1">
        <h4
          id={chartTitleId}
          className="flex items-center gap-2 text-sm font-semibold"
        >
          <Activity
            className="size-4 shrink-0 text-primary"
            aria-hidden="true"
          />
          {t("cockpitDashboard.requestOutcomes")}
        </h4>
        {metrics && (
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.proxyWindow", {
              hours: metrics.windowHours,
            })}
          </p>
        )}
      </div>

      {metrics && failureRate !== null ? (
        <div className="space-y-3">
          <dl className="flex flex-wrap items-baseline justify-between gap-x-5 gap-y-2">
            <div>
              <dt className="text-xs text-muted-foreground">
                {t("cockpitDashboard.failureRate")}
              </dt>
              <dd className="mt-0.5 text-2xl font-semibold tabular-nums">
                {percent.format(failureRate)}
              </dd>
            </div>
            <div>
              <dt className="text-xs text-muted-foreground">
                {t("cockpitDashboard.logged")}
              </dt>
              <dd className="mt-0.5 text-base font-semibold tabular-nums">
                {number.format(metrics.logged)}
              </dd>
            </div>
          </dl>
          <div
            aria-hidden="true"
            className="flex h-2 overflow-hidden rounded-full"
          >
            <span
              className="bg-sky-500 dark:bg-sky-400"
              style={{ width: `${(1 - failureRate) * 100}%` }}
            />
            <span
              className="bg-red-500 dark:bg-red-400"
              style={{ width: `${failureRate * 100}%` }}
            />
          </div>
          <dl className="flex flex-wrap justify-between gap-x-4 gap-y-1.5 text-xs">
            <div className="flex items-baseline gap-1.5">
              <dt className="flex items-baseline gap-1.5 text-muted-foreground">
                <span
                  aria-hidden="true"
                  className="size-2 shrink-0 rounded-sm bg-sky-500 dark:bg-sky-400"
                />
                {t("cockpitDashboard.succeededRequests")}
              </dt>
              <dd className="font-medium tabular-nums">
                {number.format(metrics.logged - metrics.failed)}
              </dd>
            </div>
            <div className="flex items-baseline gap-1.5">
              <dt className="flex items-baseline gap-1.5 text-muted-foreground">
                <span
                  aria-hidden="true"
                  className="size-2 shrink-0 rounded-sm bg-red-500 dark:bg-red-400"
                />
                {t("cockpitDashboard.failed")}
              </dt>
              <dd className="font-medium tabular-nums">
                {number.format(metrics.failed)}
              </dd>
            </div>
          </dl>
          {metrics.failed > 0 && breakdown && (
            <div className="space-y-2 border-t border-border/60 pt-3">
              <h5 className="text-xs font-medium">
                {t("cockpitDashboard.failureBreakdown")}
              </h5>
              <div
                aria-hidden="true"
                className="flex h-1.5 overflow-hidden rounded-full"
              >
                {breakdown.map(({ label, value, color }) => (
                  <span
                    key={label}
                    className={color}
                    style={{ width: `${(value / metrics.failed) * 100}%` }}
                  />
                ))}
              </div>
              <dl className="grid grid-cols-3 gap-2">
                {breakdown.map(({ label, value, color }) => (
                  <div key={label} className="min-w-0">
                    <dt className="flex items-baseline gap-1.5 text-xs text-muted-foreground">
                      <span
                        aria-hidden="true"
                        className={`size-2 shrink-0 rounded-sm ${color}`}
                      />
                      {label}
                    </dt>
                    <dd className="mt-1 pl-3.5 text-sm font-medium tabular-nums">
                      {number.format(value)}
                    </dd>
                  </div>
                ))}
              </dl>
              <Button
                type="button"
                variant="outline"
                size="sm"
                aria-controls={requestDetailsId}
                onClick={onOpenRequests}
              >
                {t("cockpitDashboard.viewFailedRequests")}
                <ArrowRight className="size-3.5" aria-hidden="true" />
              </Button>
            </div>
          )}
        </div>
      ) : (
        <p className="rounded-md bg-muted/50 px-3 py-2.5 text-sm text-muted-foreground">
          {t(
            metrics
              ? "cockpitDashboard.noRequests"
              : "cockpitDashboard.metricUnavailable",
          )}
        </p>
      )}

      {metrics && (
        <HourlyRequestVolume
          counts={metrics.hourlyLogged}
          windowHours={metrics.windowHours}
          number={number}
        />
      )}

      {(metrics?.sampleCapped ||
        requestLog?.loggingEnabled === false ||
        requestLog?.loggingEnabled === null) && (
        <div className="space-y-1 text-xs text-muted-foreground">
          {metrics?.sampleCapped && (
            <p>
              {t("cockpitDashboard.proxyCapped", {
                hours: metrics.windowHours,
                limit: number.format(metrics.scanLimit),
              })}
            </p>
          )}
          {requestLog?.loggingEnabled === false && (
            <p>{t("cockpitDashboard.loggingOff")}</p>
          )}
          {requestLog?.loggingEnabled === null && (
            <p>{t("cockpitDashboard.loggingUnknown")}</p>
          )}
        </div>
      )}
    </section>
  );
}
