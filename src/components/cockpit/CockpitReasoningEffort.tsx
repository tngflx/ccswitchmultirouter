import { useId, useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { BrainCircuit, RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { usageApi } from "@/lib/api/usage";
import type { CockpitEffortCohort, CockpitEffortWindow } from "@/types/proxy";
import { CockpitBenchmark } from "./CockpitBenchmark";
import { PaginationControls, usePaginatedItems } from "./Pagination";

const EFFORT_REFRESH_INTERVAL = 60_000;
const WINDOW_HOURS = [24, 168] as const;
const PROTOCOL_NAMES = new Map([
  ["responses", "Responses"],
  ["responses_ws", "Responses WebSocket"],
  ["chat", "Chat Completions"],
  ["messages", "Messages"],
  ["anthropic", "Anthropic Messages"],
]);

function cohortId(cohort: CockpitEffortCohort) {
  return JSON.stringify([
    cohort.providerId,
    cohort.model,
    cohort.protocol,
    cohort.serviceTier,
  ]);
}

function cohortLabel(cohort: CockpitEffortCohort) {
  const protocol = PROTOCOL_NAMES.get(cohort.protocol) ?? cohort.protocol;
  return [
    cohort.providerName || cohort.providerId,
    cohort.model,
    protocol,
    cohort.serviceTier,
  ]
    .filter(Boolean)
    .join(" · ");
}

function EffortMetric({
  value,
  coverage,
}: {
  value: ReactNode;
  coverage?: string;
}) {
  return (
    <TableCell className="whitespace-nowrap px-3 py-2 text-right tabular-nums">
      <div>{value}</div>
      {coverage && (
        <div className="text-xs text-muted-foreground">{coverage}</div>
      )}
    </TableCell>
  );
}

function EffortTable({ cohort }: { cohort: CockpitEffortCohort }) {
  const { t, i18n } = useTranslation();
  const locale = i18n?.resolvedLanguage || i18n?.language;
  const number = new Intl.NumberFormat(locale, { maximumFractionDigits: 1 });
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 1,
  });
  const currency = new Intl.NumberFormat(locale, {
    style: "currency",
    currency: "USD",
    maximumFractionDigits: 8,
  });
  const effortPages = usePaginatedItems(cohort.rows, 8);
  const unavailable = (
    <span aria-label={t("cockpitDashboard.metricUnavailable")}>—</span>
  );
  const sampleCoverage = (count: number, total: number) =>
    t("cockpitEffort.sampleCoverage", {
      measured: number.format(count),
      total: number.format(total),
    });
  const duration = (value: number | null) =>
    value === null
      ? unavailable
      : t("cockpitDashboard.milliseconds", { value: number.format(value) });

  return (
    <div className="min-w-0 rounded-md border">
      <Table aria-label={cohortLabel(cohort)} className="min-w-[50rem]">
        <TableHeader>
          <TableRow className="bg-muted/40 text-xs">
            <TableHead scope="col" className="px-3">
              {t("cockpitEffort.effortMapping")}
            </TableHead>
            {[
              "requests",
              "successfulRequests",
              "meanCost",
              "latency",
              "firstVisible",
              "visibleSpeed",
              "reasoningTokens",
            ].map((metric) => (
              <TableHead key={metric} scope="col" className="px-3 text-right">
                {t(`cockpitEffort.${metric}`)}
              </TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {effortPages.pageItems.map((row) => (
            <TableRow
              key={JSON.stringify([
                row.requestedEffort,
                row.forwardedEffort,
                row.forwardedThinking,
                row.isSubagent,
              ])}
            >
              <th
                scope="row"
                className="whitespace-nowrap px-3 py-2 text-left font-medium"
              >
                {t("cockpitEffort.effortValues", {
                  requested:
                    row.requestedEffort ?? t("cockpitEffort.unspecified"),
                  forwarded:
                    row.forwardedEffort ??
                    (row.forwardedThinking
                      ? t(
                          `cockpitEffort.thinking_${row.forwardedThinking.mode}`,
                        )
                      : t("cockpitEffort.unspecified")),
                })}
                {row.forwardedThinking &&
                  (row.forwardedEffort ||
                    (row.forwardedThinking.mode === "enabled" &&
                      row.forwardedThinking.budgetTokens !== null)) && (
                    <div className="text-xs font-normal text-muted-foreground">
                      {row.forwardedThinking.mode === "enabled" &&
                      row.forwardedThinking.budgetTokens !== null
                        ? t("cockpitEffort.thinkingBudget", {
                            tokens: number.format(
                              row.forwardedThinking.budgetTokens,
                            ),
                          })
                        : t(
                            `cockpitEffort.thinking_${row.forwardedThinking.mode}`,
                          )}
                    </div>
                  )}
                <div className="mt-0.5">
                  <Badge variant="secondary" className="font-normal">
                    {t(
                      row.isSubagent
                        ? "cockpitEffort.subagent"
                        : "cockpitEffort.primary",
                    )}
                  </Badge>
                </div>
              </th>
              <EffortMetric value={number.format(row.requests)} />
              <EffortMetric
                value={percent.format(row.successfulRequests / row.requests)}
                coverage={sampleCoverage(row.successfulRequests, row.requests)}
              />
              <EffortMetric
                value={
                  row.meanCostUsd === null
                    ? unavailable
                    : currency.format(row.meanCostUsd)
                }
                coverage={t("cockpitEffort.pricingCoverage", {
                  measured: number.format(row.pricedRequests),
                  total: number.format(row.requests),
                })}
              />
              <EffortMetric value={duration(row.p95LatencyMs)} />
              <EffortMetric
                value={duration(row.p95FirstVisibleMs)}
                coverage={sampleCoverage(row.firstVisibleSamples, row.requests)}
              />
              <EffortMetric
                value={
                  row.medianVisibleTokensPerSecond === null
                    ? unavailable
                    : number.format(row.medianVisibleTokensPerSecond)
                }
                coverage={sampleCoverage(row.visibleSpeedSamples, row.requests)}
              />
              <EffortMetric
                value={
                  row.medianReasoningTokens === null
                    ? unavailable
                    : number.format(row.medianReasoningTokens)
                }
                coverage={sampleCoverage(
                  row.reasoningTokenSamples,
                  row.requests,
                )}
              />
            </TableRow>
          ))}
        </TableBody>
      </Table>
      <PaginationControls
        page={effortPages.page}
        pageCount={effortPages.pageCount}
        range={effortPages.range}
        onPrev={effortPages.prev}
        onNext={effortPages.next}
        compact
      />
    </div>
  );
}

function LiveEffort({ enabled }: { enabled: boolean }) {
  const { t, i18n } = useTranslation();
  const [windowHours, setWindowHours] = useState<CockpitEffortWindow>(24);
  const [selectedCohortId, setSelectedCohortId] = useState<string>();
  const { data, isFetching, isError, isPending, refetch } = useQuery({
    queryKey: ["cockpit", "reasoning-effort", windowHours],
    queryFn: () => usageApi.getCockpitReasoningEffort(windowHours),
    enabled,
    refetchInterval: enabled ? EFFORT_REFRESH_INTERVAL : false,
    staleTime: EFFORT_REFRESH_INTERVAL,
  });
  const selectedCohort =
    data?.cohorts.find((cohort) => cohortId(cohort) === selectedCohortId) ??
    data?.cohorts[0];
  const number = new Intl.NumberFormat(
    i18n?.resolvedLanguage || i18n?.language,
  );

  return (
    <div className="space-y-3">
      <div className="flex min-w-0 flex-wrap items-end gap-2">
        {data && selectedCohort && (
          <label className="min-w-0 flex-1 basis-64 space-y-1 text-xs text-muted-foreground">
            <span>{t("cockpitEffort.providerModel")}</span>
            <Select
              value={cohortId(selectedCohort)}
              onValueChange={setSelectedCohortId}
            >
              <SelectTrigger
                className="min-w-0 gap-2 text-foreground [&>span]:truncate"
                aria-label={t("cockpitEffort.providerModel")}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent className="max-w-[calc(100vw-2rem)]">
                {data.cohorts.map((cohort) => (
                  <SelectItem key={cohortId(cohort)} value={cohortId(cohort)}>
                    {cohortLabel(cohort)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </label>
        )}
        <label className="space-y-1 text-xs text-muted-foreground">
          <span>{t("cockpitEffort.window")}</span>
          <Select
            value={String(windowHours)}
            onValueChange={(value) =>
              setWindowHours(value === "168" ? 168 : 24)
            }
          >
            <SelectTrigger
              className="gap-2 text-foreground"
              aria-label={t("cockpitEffort.window")}
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {WINDOW_HOURS.map((hours) => (
                <SelectItem key={hours} value={String(hours)}>
                  {t(
                    hours === 24
                      ? "cockpitEffort.lastDay"
                      : "cockpitEffort.lastWeek",
                  )}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </label>
        <Button
          type="button"
          size="icon"
          variant="outline"
          disabled={isFetching}
          onClick={() => void refetch()}
          aria-label={t("common.refresh")}
          title={t("common.refresh")}
        >
          <RefreshCw aria-hidden="true" className="size-4" />
        </Button>
      </div>
      {isPending && (
        <p role="status" className="text-sm text-muted-foreground">
          {t("cockpitEffort.loading")}
        </p>
      )}
      {isError && (
        <p role="alert" className="text-sm text-destructive">
          {t(data ? "cockpitEffort.stale" : "cockpitEffort.unavailable")}
        </p>
      )}
      {data &&
        (selectedCohort ? (
          <>
            <p className="text-xs text-muted-foreground">
              {t(
                data.sampleCapped
                  ? "cockpitEffort.capped"
                  : "cockpitEffort.coverage",
                { total: number.format(data.sampledRequests) },
              )}
            </p>
            <EffortTable cohort={selectedCohort} />
          </>
        ) : (
          <p className="rounded-md border border-dashed px-3 py-2 text-sm text-muted-foreground">
            {t(
              data.sampleCapped
                ? "cockpitEffort.cappedEmpty"
                : "cockpitEffort.empty",
            )}
          </p>
        ))}
      <p className="text-xs leading-relaxed text-muted-foreground">
        {t("cockpitEffort.qualitySource")}
      </p>
    </div>
  );
}

export function CockpitReasoningEffort({
  embedded = false,
}: { embedded?: boolean } = {}) {
  const { t } = useTranslation();
  const titleId = useId();
  const [tab, setTab] = useState("live");

  return (
    <Card
      role="region"
      aria-labelledby={titleId}
      className={
        embedded
          ? "min-w-0 border-0 shadow-none"
          : "h-full min-w-0 border-border shadow-none"
      }
    >
      <CardHeader className="p-4 pr-10">
        <CardTitle
          id={titleId}
          className="flex items-center gap-2 text-sm tracking-normal"
        >
          <BrainCircuit
            className="size-4 shrink-0 text-primary"
            aria-hidden="true"
          />
          {t("cockpitEffort.title")}
        </CardTitle>
      </CardHeader>
      <CardContent className="px-4 pb-4">
        <Tabs value={tab} onValueChange={setTab}>
          <TabsList aria-label={t("cockpitEffort.title")}>
            <TabsTrigger value="live" className="min-w-0">
              {t("cockpitEffort.live")}
            </TabsTrigger>
            <TabsTrigger value="benchmark" className="min-w-0">
              {t("cockpitEffort.scored")}
            </TabsTrigger>
          </TabsList>
          <TabsContent
            value="live"
            forceMount
            hidden={tab !== "live"}
            className="mt-4"
          >
            <LiveEffort enabled={tab === "live"} />
          </TabsContent>
          <TabsContent
            value="benchmark"
            forceMount
            hidden={tab !== "benchmark"}
            className="mt-4"
          >
            <CockpitBenchmark />
          </TabsContent>
        </Tabs>
      </CardContent>
    </Card>
  );
}
