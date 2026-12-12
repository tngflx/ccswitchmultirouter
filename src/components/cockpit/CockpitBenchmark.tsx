import { useRef, useState, type ChangeEvent } from "react";
import { FileUp } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import {
  lowestCostEffort,
  MAX_BENCHMARK_REPORT_BYTES,
  readBenchmarkReport,
  type CockpitBenchmarkReport,
} from "./cockpitBenchmarkReport";

const STORAGE_KEY = "cockpit-scored-effort-report";
const EMPTY_TARGETS = { passRate: "", duration: "", speed: "" };

function loadReport() {
  try {
    return readBenchmarkReport(localStorage.getItem(STORAGE_KEY) ?? "");
  } catch {
    return null;
  }
}

function storeReport(report: CockpitBenchmarkReport | null) {
  try {
    if (report) localStorage.setItem(STORAGE_KEY, JSON.stringify(report));
    else localStorage.removeItem(STORAGE_KEY);
  } catch {
    // Keep the report usable in this view if browser storage is unavailable.
  }
}

function readTargets(
  report: CockpitBenchmarkReport,
  fields: typeof EMPTY_TARGETS,
) {
  const baseline = report.cohorts.find(
    (row) => row.requestedEffort === report.baselineEffort,
  );
  if (!baseline) return null;
  const minPassRate =
    fields.passRate === ""
      ? baseline.quality.passRate
      : Number(fields.passRate) / 100;
  const maxP95LatencyMs =
    fields.duration === ""
      ? baseline.latencyMs.p95
      : Number(fields.duration) * 1000;
  const minVisibleSpeed =
    fields.speed === ""
      ? baseline.visibleTokensPerSecond.p50
      : Number(fields.speed);
  if (
    !Number.isFinite(minPassRate) ||
    minPassRate < 0 ||
    minPassRate > 1 ||
    (maxP95LatencyMs !== null &&
      (!Number.isFinite(maxP95LatencyMs) || maxP95LatencyMs < 0)) ||
    (minVisibleSpeed !== null &&
      (!Number.isFinite(minVisibleSpeed) || minVisibleSpeed < 0))
  )
    return null;
  return {
    minPassRate,
    maxP95LatencyMs,
    minVisibleSpeed: minVisibleSpeed === 0 ? null : minVisibleSpeed,
  };
}

export function CockpitBenchmark() {
  const { t } = useTranslation();
  const [report, setReport] = useState(loadReport);
  const [fields, setFields] = useState(EMPTY_TARGETS);
  const [importError, setImportError] = useState(false);
  const fileInput = useRef<HTMLInputElement>(null);
  const readId = useRef(0);

  function updateReport(nextReport: CockpitBenchmarkReport | null) {
    setReport(nextReport);
    setFields(EMPTY_TARGETS);
    setImportError(false);
    storeReport(nextReport);
  }

  async function importReport(event: ChangeEvent<HTMLInputElement>) {
    const input = event.currentTarget;
    const file = input.files?.[0];
    input.value = "";
    if (!file) return;
    const id = ++readId.current;
    let nextReport = null;
    try {
      if (file.size <= MAX_BENCHMARK_REPORT_BYTES)
        nextReport = readBenchmarkReport(await file.text());
    } catch {
      // Use the localized error without including untrusted file content.
    }
    if (id !== readId.current) return;
    if (nextReport) updateReport(nextReport);
    else setImportError(true);
  }

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-xs text-muted-foreground">
          {t("cockpitBenchmark.description")}
        </p>
        <div className="flex items-center gap-2">
          <input
            ref={fileInput}
            type="file"
            accept=".json,application/json"
            className="sr-only"
            tabIndex={-1}
            aria-label={t("cockpitBenchmark.reportFile")}
            onChange={(event) => void importReport(event)}
          />
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => fileInput.current?.click()}
          >
            <FileUp className="size-3.5" aria-hidden />
            {t("cockpitBenchmark.import")}
          </Button>
          {report && (
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => {
                readId.current += 1;
                updateReport(null);
              }}
            >
              {t("cockpitBenchmark.clear")}
            </Button>
          )}
        </div>
      </div>
      {importError && (
        <p role="alert" className="text-xs text-destructive">
          {t("cockpitBenchmark.invalidReport")}
        </p>
      )}
      {report ? (
        <BenchmarkResults
          report={report}
          fields={fields}
          onFieldsChange={setFields}
        />
      ) : (
        <div className="space-y-2 rounded-md border border-dashed px-3 py-3 text-xs text-muted-foreground">
          <p>{t("cockpitBenchmark.empty")}</p>
          <code className="block break-all text-foreground">
            node scripts/compare-reasoning-efforts.mjs --benchmark
            benchmark.json
          </code>
        </div>
      )}
    </div>
  );
}

function BenchmarkResults({
  report,
  fields,
  onFieldsChange,
}: {
  report: CockpitBenchmarkReport;
  fields: typeof EMPTY_TARGETS;
  onFieldsChange: (fields: typeof EMPTY_TARGETS) => void;
}) {
  const { t, i18n } = useTranslation();
  const locale = i18n?.resolvedLanguage || i18n?.language;
  const number = new Intl.NumberFormat(locale, { maximumFractionDigits: 2 });
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 1,
  });
  const signedPercent = new Intl.NumberFormat(locale, {
    style: "percent",
    signDisplay: "exceptZero",
    maximumFractionDigits: 1,
  });
  const currency = new Intl.NumberFormat(locale, {
    style: "currency",
    currency: "USD",
    maximumFractionDigits: 8,
  });
  const targets = readTargets(report, fields);
  const defaults = readTargets(report, EMPTY_TARGETS);
  const best = targets ? lowestCostEffort(report, targets) : null;
  const { provider, model, protocol, serviceTier, delegationMode } =
    report.cohorts[0];
  const unavailable = t("cockpitDashboard.metricUnavailable");
  const money = (value: number | null) =>
    value === null ? unavailable : currency.format(value);
  const seconds = (value: number | null) =>
    value === null
      ? unavailable
      : t("cockpitBenchmark.seconds", { value: number.format(value / 1000) });
  const headers = [
    "effort",
    "passRate",
    "costPerPass",
    "meanCost",
    "p95Duration",
    "p95FirstText",
    "medianSpeed",
    "delegation",
  ] as const;

  return (
    <div className="space-y-3">
      <div className="space-y-1">
        <h5 className="break-words text-sm font-semibold">{report.cohort}</h5>
        <p className="break-words text-xs text-muted-foreground">
          {[provider, model, protocol, serviceTier].filter(Boolean).join(" · ")}{" "}
          · {t("cockpitBenchmark.matchedTasks", { count: report.matchedTasks })}{" "}
          · {t(`cockpitBenchmark.${report.costSource}`)} ·{" "}
          {t(`cockpitBenchmark.delegation_${delegationMode}`)}
        </p>
      </div>
      <fieldset className="space-y-2 rounded-md border px-3 pb-3">
        <legend className="px-1 text-xs font-medium">
          {t("cockpitBenchmark.targets")}
        </legend>
        <div className="grid gap-2 sm:grid-cols-3">
          {(
            [
              {
                key: "passRate",
                label: "minPassRate",
                max: 100,
                fallback: defaults
                  ? number.format(defaults.minPassRate * 100)
                  : undefined,
              },
              {
                key: "duration",
                label: "maxDuration",
                fallback:
                  defaults?.maxP95LatencyMs == null
                    ? undefined
                    : number.format(defaults.maxP95LatencyMs / 1000),
              },
              {
                key: "speed",
                label: "minSpeed",
                fallback:
                  defaults?.minVisibleSpeed == null
                    ? undefined
                    : number.format(defaults.minVisibleSpeed),
              },
            ] as const
          ).map(({ key, label, fallback, ...constraints }) => (
            <label
              key={key}
              className="space-y-1 text-xs text-muted-foreground"
            >
              <span>{t(`cockpitBenchmark.${label}`)}</span>
              <Input
                type="number"
                min={0}
                step="any"
                {...constraints}
                value={fields[key]}
                placeholder={fallback}
                onChange={(event) =>
                  onFieldsChange({ ...fields, [key]: event.target.value })
                }
              />
            </label>
          ))}
        </div>
        <p className="text-xs text-muted-foreground">
          {t("cockpitBenchmark.targetDefaults", {
            effort: report.baselineEffort,
          })}
        </p>
        <p aria-live="polite" className="text-sm font-medium">
          {best
            ? t("cockpitBenchmark.lowestCost", {
                effort: best.effort,
                cost: money(best.costPerPass),
              })
            : t(
                targets
                  ? "cockpitBenchmark.noMatch"
                  : "cockpitBenchmark.invalidTargets",
              )}
        </p>
      </fieldset>
      <div className="rounded-md border">
        <Table className="text-xs tabular-nums">
          <TableCaption className="sr-only">
            {t("cockpitBenchmark.comparison")}
          </TableCaption>
          <TableHeader>
            <TableRow>
              {headers.map((header) => (
                <TableHead
                  key={header}
                  scope="col"
                  className="h-auto px-2 py-2"
                >
                  {t(`cockpitBenchmark.${header}`)}
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {report.cohorts.map((row) => (
              <TableRow
                key={row.requestedEffort}
                data-state={
                  best?.effort === row.requestedEffort ? "selected" : undefined
                }
              >
                <th scope="row" className="p-2 text-left align-top font-normal">
                  <div className="flex flex-wrap items-center gap-1.5 font-medium">
                    {row.requestedEffort}
                    {row.requestedEffort === report.baselineEffort && (
                      <Badge variant="outline">
                        {t("cockpitBenchmark.baseline")}
                      </Badge>
                    )}
                  </div>
                  <div className="mt-0.5 text-muted-foreground">
                    {t("cockpitBenchmark.forwarded", {
                      efforts: row.upstreamEfforts
                        .map(({ effort }) => effort ?? unavailable)
                        .join(", "),
                    })}
                  </div>
                </th>
                <TableCell className="whitespace-nowrap p-2 align-top">
                  {percent.format(row.quality.passRate)}
                  <div className="text-muted-foreground">
                    {number.format(row.quality.passed)} /{" "}
                    {number.format(row.quality.scoredTasks)}
                  </div>
                  {row.quality.meanScore !== null && (
                    <div className="text-muted-foreground">
                      {t("cockpitBenchmark.rubric", {
                        value: percent.format(row.quality.meanScore),
                        count: row.quality.rubricScores,
                      })}
                    </div>
                  )}
                </TableCell>
                <TableCell className="whitespace-nowrap p-2 align-top">
                  {money(row.cost.perPassUsd)}
                </TableCell>
                <TableCell className="whitespace-nowrap p-2 align-top">
                  {money(row.cost.meanUsdPerTask)}
                  <div className="text-muted-foreground">
                    {row.cost.meanChangePct !== null
                      ? signedPercent.format(row.cost.meanChangePct / 100)
                      : t("cockpitBenchmark.priced", {
                          priced: row.cost.pricedTasks,
                          total: row.tasks,
                        })}
                  </div>
                </TableCell>
                <TableCell className="whitespace-nowrap p-2 align-top">
                  {seconds(row.latencyMs.p95)}
                  <div className="text-muted-foreground">
                    {t("cockpitBenchmark.samples", {
                      count: row.latencyMs.samples,
                    })}
                  </div>
                </TableCell>
                <TableCell className="whitespace-nowrap p-2 align-top">
                  {seconds(row.firstVisibleTokenMs.p95)}
                  <div className="text-muted-foreground">
                    {t("cockpitBenchmark.samples", {
                      count: row.firstVisibleTokenMs.samples,
                    })}
                  </div>
                </TableCell>
                <TableCell className="whitespace-nowrap p-2 align-top">
                  {row.visibleTokensPerSecond.p50 === null
                    ? unavailable
                    : number.format(row.visibleTokensPerSecond.p50)}
                  <div className="text-muted-foreground">
                    {t("cockpitBenchmark.samples", {
                      count: row.visibleTokensPerSecond.samples,
                    })}
                  </div>
                </TableCell>
                <TableCell className="p-2 align-top">
                  {t("cockpitBenchmark.tasksWithChildren", {
                    tasks: row.delegation.tasksWithChildren,
                    total: row.tasks,
                  })}
                  <div className="text-muted-foreground">
                    {t("cockpitBenchmark.retries", {
                      count: row.delegation.retryAttempts,
                    })}
                  </div>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <p className="text-xs text-muted-foreground">
        {t("cockpitBenchmark.timingScope")}
      </p>
    </div>
  );
}
