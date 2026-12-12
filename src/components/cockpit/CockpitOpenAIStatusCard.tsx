import { useId, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import {
  Activity,
  CircleAlert,
  CircleCheck,
  CircleHelp,
  CircleX,
  ExternalLink,
  RefreshCw,
  Wrench,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { proxyApi } from "@/lib/api/proxy";
import { settingsApi } from "@/lib/api/settings";
import { cn } from "@/lib/utils";
import type {
  OpenAIComponentStatus,
  RequestHealthOpenAIIncident,
  RequestHealthOpenAIStatus,
} from "@/types/proxy";

const STATUS_URL = "https://status.openai.com/";
const HEALTHY_REFRESH_MS = 5 * 60_000;
const FAILED_REFRESH_MS = 60_000;
const DAY_MS = 24 * 60 * 60 * 1000;
const COMPONENTS = ["codexApi", "responses"] as const;
const STATUS_PRIORITY: readonly OpenAIComponentStatus[] = [
  "outage",
  "degraded",
  "maintenance",
  "unknown",
  "operational",
];
const STATUS_VISUALS = {
  operational: {
    icon: CircleCheck,
    surface:
      "border-emerald-500/25 bg-emerald-500/10 text-emerald-800 dark:text-emerald-300",
  },
  degraded: {
    icon: CircleAlert,
    surface:
      "border-amber-500/30 bg-amber-500/10 text-amber-800 dark:text-amber-300",
  },
  outage: {
    icon: CircleX,
    surface: "border-red-500/25 bg-red-500/10 text-red-800 dark:text-red-300",
  },
  maintenance: {
    icon: Wrench,
    surface: "border-sky-500/25 bg-sky-500/10 text-sky-800 dark:text-sky-300",
  },
  unknown: {
    icon: CircleHelp,
    surface: "border-border bg-muted/60 text-muted-foreground",
  },
} satisfies Record<
  OpenAIComponentStatus,
  { icon: typeof CircleCheck; surface: string }
>;

const INCIDENT_VISUALS = {
  investigating: STATUS_VISUALS.degraded.surface,
  identified: STATUS_VISUALS.degraded.surface,
  monitoring: STATUS_VISUALS.maintenance.surface,
  resolved: STATUS_VISUALS.operational.surface,
  unknown: STATUS_VISUALS.unknown.surface,
};

type IncidentWindow = { title: string; startMs: number; endMs: number };

function refreshInterval(data: RequestHealthOpenAIStatus | undefined) {
  return data?.sourceAvailable && data.incidentHistoryAvailable
    ? HEALTHY_REFRESH_MS
    : FAILED_REFRESH_MS;
}

function overlapTitles(
  incident: RequestHealthOpenAIIncident,
  checkedAt: number,
  windows: IncidentWindow[],
) {
  const reportedAt = Date.parse(incident.reportedAt);
  const open = ["investigating", "identified", "monitoring"].includes(
    incident.status,
  );
  const endedAt = incident.resolvedAt
    ? Date.parse(incident.resolvedAt)
    : open
      ? checkedAt + 1
      : reportedAt;
  if (
    !Number.isFinite(reportedAt) ||
    !Number.isFinite(endedAt) ||
    endedAt < reportedAt
  )
    return [];

  return windows
    .filter(({ startMs, endMs }) =>
      reportedAt === endedAt
        ? reportedAt >= startMs && reportedAt < endMs
        : reportedAt < endMs && endedAt > startMs,
    )
    .map(({ title }) => title);
}

function IncidentActivity({
  incidents,
  checkedAt,
}: {
  incidents: RequestHealthOpenAIIncident[];
  checkedAt: number;
}) {
  const { i18n, t } = useTranslation();
  const captionId = useId();
  if (!Number.isFinite(checkedAt)) return null;
  const dayFormat = new Intl.DateTimeFormat(i18n.resolvedLanguage, {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });
  const lastDay = Math.floor(checkedAt / DAY_MS) * DAY_MS;
  const firstDay = lastDay - 6 * DAY_MS;
  const days = Array.from({ length: 7 }, (_, index) => ({
    start: firstDay + index * DAY_MS,
    count: 0,
  }));
  for (const incident of incidents) {
    const reportedAt = Date.parse(incident.reportedAt);
    const bucket = days[Math.floor((reportedAt - firstDay) / DAY_MS)];
    if (bucket && reportedAt <= checkedAt) bucket.count += 1;
  }
  const max = Math.max(1, ...days.map(({ count }) => count));

  return (
    <figure
      aria-labelledby={captionId}
      className="rounded-lg border border-border bg-background p-3"
    >
      <figcaption
        id={captionId}
        className="text-xs font-medium text-muted-foreground"
      >
        {t("requestHealthThroughput.incidentActivity")}
      </figcaption>
      <ol className="mt-2 grid grid-cols-7 gap-1.5 sm:gap-2">
        {days.map(({ start, count }) => {
          const day = dayFormat.format(start);
          return (
            <li
              key={start}
              title={t("requestHealthThroughput.incidentDay", {
                day,
                reports: count,
              })}
              className="min-w-0 text-center"
            >
              <span className="sr-only">
                {t("requestHealthThroughput.incidentDay", {
                  day,
                  reports: count,
                })}
              </span>
              <div
                aria-hidden
                className="flex h-12 flex-col justify-end gap-0.5"
              >
                {count > 0 && (
                  <span className="text-[10px] font-semibold tabular-nums text-sky-700 dark:text-sky-300">
                    {count}
                  </span>
                )}
                <div
                  className={cn(
                    "rounded-sm",
                    count > 0 ? "bg-sky-500 dark:bg-sky-400" : "bg-muted",
                  )}
                  style={{ height: count > 0 ? 8 + (20 * count) / max : 4 }}
                />
              </div>
              <time
                aria-hidden
                dateTime={new Date(start).toISOString().slice(0, 10)}
                className="mt-1 block whitespace-nowrap text-[10px] text-muted-foreground"
              >
                {day}
              </time>
            </li>
          );
        })}
      </ol>
    </figure>
  );
}

export function CockpitOpenAIStatusCard({
  windows = [],
}: {
  windows?: IncidentWindow[];
}) {
  const { i18n, t } = useTranslation();
  const titleId = useId();
  const [openFailed, setOpenFailed] = useState(false);
  const { data, isError, isFetching, isPending, refetch } = useQuery({
    queryKey: ["request-health-openai-status"],
    queryFn: () => proxyApi.getRequestHealthOpenAIStatus(),
    staleTime: ({ state }) => refreshInterval(state.data),
    refetchInterval: ({ state }) =>
      refreshInterval(state.error ? undefined : state.data),
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    retry: false,
  });
  const components = COMPONENTS.map((name) => ({
    name,
    status: data?.sourceAvailable ? data[name] : ("unknown" as const),
  }));
  const overall =
    STATUS_PRIORITY.find((status) =>
      components.some((component) => component.status === status),
    ) ?? "unknown";
  const { icon: StatusIcon, surface } = STATUS_VISUALS[overall];
  const checkedAt = Date.parse(data?.checkedAt ?? "");
  const historyCheckedAt = Date.parse(data?.incidentHistoryCheckedAt ?? "");
  const incidents = data?.incidents ?? [];
  const dateTime = new Intl.DateTimeFormat(i18n.resolvedLanguage, {
    dateStyle: "medium",
    timeStyle: "short",
  });

  function openLink(url: string) {
    setOpenFailed(false);
    void settingsApi.openExternal(url).catch(() => setOpenFailed(true));
  }

  return (
    <Card
      role="region"
      aria-labelledby={titleId}
      className="space-y-4 rounded-xl border-border bg-card p-4 sm:p-5"
    >
      <header className="flex flex-wrap items-center justify-between gap-3">
        <h4
          id={titleId}
          className="flex items-center gap-2.5 text-base font-semibold tracking-tight"
        >
          <Activity className="size-5 shrink-0 text-primary" aria-hidden />
          {t("requestHealthThroughput.publicTitle")}
        </h4>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={isFetching}
            onClick={() => void refetch()}
          >
            <RefreshCw
              className={cn(
                "size-3.5",
                isFetching && "motion-safe:animate-spin",
              )}
              aria-hidden
            />
            {t("requestHealthThroughput.refreshStatus")}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => openLink(STATUS_URL)}
          >
            {t("requestHealthThroughput.openStatus")}
            <ExternalLink className="size-3.5 shrink-0" aria-hidden />
          </Button>
        </div>
      </header>

      <div
        role="status"
        className={cn(
          "flex flex-wrap items-center justify-between gap-x-4 gap-y-2 rounded-lg border px-4 py-3.5",
          surface,
        )}
      >
        <div className="flex items-center gap-2.5 text-sm font-semibold sm:text-base">
          <StatusIcon className="size-5 shrink-0" aria-hidden />
          {t(
            isPending
              ? "requestHealthThroughput.publicLoading"
              : data?.sourceAvailable
                ? `requestHealthThroughput.statusSummary.${overall}`
                : "requestHealthThroughput.publicUnavailable",
          )}
        </div>
        {data?.sourceAvailable && Number.isFinite(checkedAt) && (
          <time dateTime={data.checkedAt} className="text-xs font-medium">
            {t("requestHealthThroughput.checked", {
              time: dateTime.format(checkedAt),
            })}
          </time>
        )}
      </div>

      {isError && data && (
        <p role="alert" className="text-xs text-destructive">
          {t("requestHealthThroughput.statusRefreshFailed")}
        </p>
      )}
      {openFailed && (
        <p role="alert" className="text-xs text-destructive">
          {t("requestHealthThroughput.openFailed")}
        </p>
      )}

      <dl className="grid gap-2 sm:grid-cols-2">
        {components.map(({ name, status }) => {
          const { icon: Icon, surface } = STATUS_VISUALS[status];
          return (
            <div
              key={name}
              className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border px-3 py-2.5"
            >
              <dt className="text-sm font-medium">
                {t(`requestHealthThroughput.${name}`)}
              </dt>
              <dd
                className={cn(
                  "inline-flex items-center gap-1.5 rounded-md border px-2 py-1 text-xs font-medium",
                  surface,
                )}
              >
                <Icon className="size-3.5 shrink-0" aria-hidden />
                {t(`requestHealthThroughput.states.${status}`)}
              </dd>
            </div>
          );
        })}
      </dl>

      <div className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h5 className="text-sm font-semibold">
            {t("requestHealthThroughput.incidentTitle")}
          </h5>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={() => openLink(`${STATUS_URL}history`)}
          >
            {t("requestHealthThroughput.incidentHistory")}
            <ExternalLink className="size-3.5 shrink-0" aria-hidden />
          </Button>
        </div>
        {data?.incidentHistoryAvailable ? (
          <>
            <IncidentActivity
              incidents={incidents}
              checkedAt={historyCheckedAt}
            />
            {incidents.length > 0 ? (
              <ul
                tabIndex={0}
                aria-label={t("requestHealthThroughput.incidentTitle")}
                className="max-h-64 divide-y divide-border overflow-auto rounded-lg border border-border focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                {incidents.map((incident) => {
                  const overlap = overlapTitles(
                    incident,
                    historyCheckedAt,
                    windows,
                  );
                  const reportedAt = Date.parse(incident.reportedAt);
                  const resolvedAt = Date.parse(incident.resolvedAt ?? "");
                  return (
                    <li
                      key={incident.id}
                      className="space-y-1 border-l-2 border-l-transparent px-3 py-2.5 hover:border-l-primary/70 hover:bg-muted/20"
                    >
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <Button
                          type="button"
                          variant="link"
                          size="sm"
                          className="h-auto whitespace-normal p-0 text-left text-sm leading-snug"
                          onClick={() =>
                            openLink(
                              `${STATUS_URL}incidents/${encodeURIComponent(incident.id)}`,
                            )
                          }
                        >
                          {incident.title}
                        </Button>
                        <span
                          className={cn(
                            "rounded-md border px-2 py-0.5 text-xs font-medium",
                            INCIDENT_VISUALS[incident.status],
                          )}
                        >
                          {t(
                            `requestHealthThroughput.incidentStates.${incident.status}`,
                          )}
                        </span>
                      </div>
                      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
                        {Number.isFinite(reportedAt) && (
                          <time dateTime={incident.reportedAt}>
                            {t("requestHealthThroughput.incidentReported", {
                              time: dateTime.format(reportedAt),
                            })}
                          </time>
                        )}
                        {Number.isFinite(resolvedAt) && (
                          <time dateTime={incident.resolvedAt ?? undefined}>
                            {t("requestHealthThroughput.incidentResolved", {
                              time: dateTime.format(resolvedAt),
                            })}
                          </time>
                        )}
                        {overlap.length > 0 && (
                          <span className="rounded bg-muted px-1.5 py-0.5 font-medium text-foreground">
                            {t("requestHealthThroughput.incidentOverlap", {
                              windows: overlap.join(", "),
                            })}
                          </span>
                        )}
                      </div>
                    </li>
                  );
                })}
              </ul>
            ) : (
              <p className="text-xs text-muted-foreground">
                {t("requestHealthThroughput.incidentEmpty")}
              </p>
            )}
            {Number.isFinite(historyCheckedAt) && (
              <time
                dateTime={data.incidentHistoryCheckedAt}
                className="block text-xs text-muted-foreground"
              >
                {t("requestHealthThroughput.incidentChecked", {
                  time: dateTime.format(historyCheckedAt),
                })}
              </time>
            )}
          </>
        ) : (
          !isPending && (
            <p className="text-xs text-muted-foreground">
              {t("requestHealthThroughput.incidentUnavailable")}
            </p>
          )
        )}
      </div>
    </Card>
  );
}
