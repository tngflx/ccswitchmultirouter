import { z } from "zod";

const count = z.int().nonnegative();
const measurement = z.number().nonnegative();
const label = z.string().trim().min(1).max(256);

const percentiles = z
  .object({
    samples: count,
    p50: measurement.nullable(),
    p95: measurement.nullable(),
  })
  .refine(({ samples, p50, p95 }) =>
    samples === 0
      ? p50 === null && p95 === null
      : p50 !== null && p95 !== null && p95 >= p50,
  );

const row = z.object({
  provider: label,
  model: label,
  protocol: label,
  serviceTier: label.nullable(),
  delegationMode: z.enum(["disabled", "enabled"]),
  requestedEffort: label,
  upstreamEfforts: z
    .array(z.object({ effort: label.nullable(), attempts: count.positive() }))
    .min(1),
  tasks: count.positive(),
  attempts: count.positive(),
  quality: z.object({
    scoredTasks: count.positive(),
    rubricScores: count,
    meanScore: z.number().min(0).max(1).nullable(),
    passed: count,
    passRate: z.number().min(0).max(1),
  }),
  cost: z.object({
    pricedTasks: count,
    meanUsdPerTask: measurement.nullable(),
    perPassUsd: measurement.nullable(),
    meanChangePct: z.number().min(-100).nullable(),
  }),
  latencyMs: percentiles,
  firstVisibleTokenMs: percentiles,
  visibleTokensPerSecond: percentiles,
  delegation: z.object({
    tasksWithChildren: count,
    childAttempts: count,
    retryAttempts: count,
  }),
});

const report = z
  .object({
    schemaVersion: z.literal(1),
    cohort: label,
    costSource: z.enum(["billed", "estimated"]),
    baselineEffort: label,
    matchedTasks: count.positive(),
    cohorts: z.array(row).min(2).max(32),
  })
  .refine(({ baselineEffort, matchedTasks, cohorts }) => {
    const first = cohorts[0];
    const efforts = new Set(
      cohorts.map(({ requestedEffort }) => requestedEffort),
    );
    return (
      efforts.size === cohorts.length &&
      efforts.has(baselineEffort) &&
      cohorts.every(
        ({
          provider,
          model,
          protocol,
          serviceTier,
          delegationMode,
          tasks,
          attempts,
          quality,
          cost,
          latencyMs,
          firstVisibleTokenMs,
          visibleTokensPerSecond,
          delegation,
        }) =>
          provider === first.provider &&
          model === first.model &&
          protocol === first.protocol &&
          serviceTier === first.serviceTier &&
          delegationMode === first.delegationMode &&
          tasks === matchedTasks &&
          attempts >= tasks &&
          quality.scoredTasks === tasks &&
          quality.rubricScores <= tasks &&
          (quality.meanScore !== null) === quality.rubricScores > 0 &&
          quality.passed <= tasks &&
          quality.passRate === quality.passed / tasks &&
          cost.pricedTasks <= tasks &&
          (cost.meanUsdPerTask !== null) === (cost.pricedTasks === tasks) &&
          (cost.perPassUsd !== null) ===
            (cost.pricedTasks === tasks && quality.passed > 0) &&
          latencyMs.samples <= tasks &&
          firstVisibleTokenMs.samples <= tasks &&
          visibleTokensPerSecond.samples <= tasks &&
          delegation.tasksWithChildren <= tasks &&
          delegation.childAttempts <= attempts &&
          delegation.retryAttempts <= attempts,
      )
    );
  });

export type CockpitBenchmarkReport = z.infer<typeof report>;

export const MAX_BENCHMARK_REPORT_BYTES = 256 * 1024;

export function readBenchmarkReport(
  source: string,
): CockpitBenchmarkReport | null {
  if (source.length > MAX_BENCHMARK_REPORT_BYTES) return null;
  try {
    const result = report.safeParse(JSON.parse(source.replace(/^\uFEFF/u, "")));
    return result.success ? result.data : null;
  } catch {
    return null;
  }
}

export function lowestCostEffort(
  report: CockpitBenchmarkReport,
  targets: {
    minPassRate: number;
    maxP95LatencyMs: number | null;
    minVisibleSpeed: number | null;
  },
) {
  let best: {
    effort: string;
    costPerPass: number;
    p95LatencyMs: number | null;
  } | null = null;
  for (const row of report.cohorts) {
    const costPerPass = row.cost.perPassUsd;
    const p95LatencyMs = row.latencyMs.p95;
    const medianSpeed = row.visibleTokensPerSecond.p50;
    if (
      costPerPass === null ||
      (targets.maxP95LatencyMs !== null &&
        (p95LatencyMs === null || p95LatencyMs > targets.maxP95LatencyMs)) ||
      (targets.minVisibleSpeed !== null &&
        (medianSpeed === null || medianSpeed < targets.minVisibleSpeed)) ||
      row.quality.passRate < targets.minPassRate
    )
      continue;

    if (
      best === null ||
      costPerPass < best.costPerPass ||
      (costPerPass === best.costPerPass &&
        (p95LatencyMs ?? Infinity) < (best.p95LatencyMs ?? Infinity))
    ) {
      best = { effort: row.requestedEffort, costPerPass, p95LatencyMs };
    }
  }
  return best;
}
