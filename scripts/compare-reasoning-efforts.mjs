import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

function isLabel(value) {
  return typeof value === "string" && value.trim().length > 0;
}

function isMeasurement(value) {
  return Number.isFinite(value) && value >= 0;
}

function optionalLabel(value, field, row) {
  if (value !== null && value !== undefined && !isLabel(value)) {
    throw new Error(`Benchmark ${row} has an invalid ${field}.`);
  }
  return value ?? null;
}

function readBenchmarkAttempt(attempt, index, taskNumber) {
  const row = `task ${taskNumber}, attempt ${index + 1}`;
  if (!isLabel(attempt?.attemptId)) {
    throw new Error(`Benchmark ${row} requires a unique attempt ID.`);
  }
  const kind = attempt.kind ?? "parent";
  if (!["parent", "retry", "child"].includes(kind)) {
    throw new Error(`Benchmark ${row} has an invalid attempt kind.`);
  }
  const costUsd = attempt.costUsd ?? null;
  if (costUsd !== null && !isMeasurement(costUsd)) {
    throw new Error(`Benchmark ${row} requires a nonnegative cost or null.`);
  }
  const latencyMs = attempt.latencyMs ?? null;
  if (latencyMs !== null && !isMeasurement(latencyMs)) {
    throw new Error(`Benchmark ${row} has invalid latency.`);
  }
  for (const field of ["firstVisibleTokenMs", "lastVisibleTokenMs"]) {
    if (
      attempt[field] !== null &&
      attempt[field] !== undefined &&
      (!isMeasurement(attempt[field]) ||
        (latencyMs !== null && attempt[field] > latencyMs))
    ) {
      throw new Error(`Benchmark ${row} has invalid ${field}.`);
    }
  }
  const firstVisibleTokenMs = attempt.firstVisibleTokenMs ?? null;
  const lastVisibleTokenMs = attempt.lastVisibleTokenMs ?? null;
  if (
    firstVisibleTokenMs !== null &&
    lastVisibleTokenMs !== null &&
    firstVisibleTokenMs > lastVisibleTokenMs
  ) {
    throw new Error(`Benchmark ${row} has invalid visible token timing.`);
  }
  for (const field of ["visibleOutputTokens", "reasoningTokens"]) {
    if (
      attempt[field] !== null &&
      attempt[field] !== undefined &&
      (!Number.isSafeInteger(attempt[field]) || attempt[field] < 0)
    ) {
      throw new Error(`Benchmark ${row} has invalid ${field}.`);
    }
  }
  const visibleOutputTokens = attempt.visibleOutputTokens ?? null;
  const visibleDurationMs =
    attempt.visibleDurationMs ??
    (firstVisibleTokenMs !== null && lastVisibleTokenMs !== null
      ? lastVisibleTokenMs - firstVisibleTokenMs
      : null);
  if (visibleDurationMs !== null && !isMeasurement(visibleDurationMs)) {
    throw new Error(`Benchmark ${row} has invalid visibleDurationMs.`);
  }
  const visibleTokensPerSecond =
    visibleOutputTokens !== null &&
    visibleOutputTokens > 1 &&
    visibleDurationMs > 0
      ? ((visibleOutputTokens - 1) * 1000) / visibleDurationMs
      : null;
  return {
    attemptId: attempt.attemptId,
    kind,
    upstreamEffort: optionalLabel(
      attempt.upstreamEffort,
      "upstream effort",
      row,
    ),
    costUsd,
    firstVisibleTokenMs,
    visibleTokensPerSecond,
    reasoningTokens: attempt.reasoningTokens ?? null,
  };
}

function summarizeBenchmarkGroup(tasks) {
  const [
    { provider, model, requestedEffort, protocol, serviceTier, delegationMode },
  ] = tasks;
  const attempts = tasks.flatMap((task) => task.attempts);
  const allCosts = attempts.map(({ costUsd }) => costUsd);
  const pricedTasks = tasks.filter((task) =>
    task.attempts.every(({ costUsd }) => costUsd !== null),
  );
  const totalUsd = allCosts.every((cost) => cost !== null)
    ? allCosts.reduce((total, cost) => total + cost, 0)
    : null;
  const passes = tasks.filter(({ passed }) => passed).length;
  const qualityScores = tasks
    .map(({ qualityScore }) => qualityScore)
    .filter((score) => score !== null);
  const observedStreams = tasks.map(({ attempts }) =>
    attempts.findLast(
      (attempt) =>
        attempt.kind !== "child" &&
        (attempt.firstVisibleTokenMs !== null ||
          attempt.visibleTokensPerSecond !== null ||
          attempt.reasoningTokens !== null),
    ),
  );
  const taskLatency = tasks.map(({ taskLatencyMs }) => taskLatencyMs);
  const firstVisible = observedStreams.map(
    (attempt) => attempt?.firstVisibleTokenMs ?? null,
  );
  const speed = observedStreams.map(
    (attempt) => attempt?.visibleTokensPerSecond ?? null,
  );
  const reasoning = observedStreams.map(
    (attempt) => attempt?.reasoningTokens ?? null,
  );
  const upstreamEfforts = new Map();
  for (const { kind, upstreamEffort } of attempts) {
    if (kind === "child") continue;
    upstreamEfforts.set(
      upstreamEffort,
      (upstreamEfforts.get(upstreamEffort) ?? 0) + 1,
    );
  }
  return {
    provider,
    model,
    requestedEffort,
    protocol,
    serviceTier,
    delegationMode,
    upstreamEfforts: Array.from(upstreamEfforts, ([effort, count]) => ({
      effort,
      attempts: count,
    })),
    tasks: tasks.length,
    attempts: attempts.length,
    quality: {
      scoredTasks: tasks.length,
      rubricScores: qualityScores.length,
      meanScore:
        qualityScores.length > 0
          ? qualityScores.reduce((sum, score) => sum + score, 0) /
            qualityScores.length
          : null,
      passed: passes,
      passRate: passes / tasks.length,
    },
    cost: {
      pricedTasks: pricedTasks.length,
      totalUsd,
      meanUsdPerTask: totalUsd === null ? null : totalUsd / tasks.length,
      perPassUsd: totalUsd === null || passes === 0 ? null : totalUsd / passes,
    },
    latencyMs: summarizeMeasurements(taskLatency),
    firstVisibleTokenMs: summarizeMeasurements(firstVisible),
    visibleTokensPerSecond: summarizeMeasurements(speed),
    reasoningTokens: summarizeMeasurements(reasoning),
    delegation: {
      tasksWithChildren: tasks.filter((task) =>
        task.attempts.some(({ kind }) => kind === "child"),
      ).length,
      childAttempts: attempts.filter(({ kind }) => kind === "child").length,
      retryAttempts: attempts.filter(({ kind }) => kind === "retry").length,
    },
  };
}

/**
 * Summarize scored benchmark tasks for import into Cockpit.
 * Each attempt ID is counted once, so retries and child calls contribute to
 * task cost without duplicate rows. Quality is scored at task level.
 */
export function summarizeReasoningBenchmark(input) {
  const {
    cohort,
    costSource,
    baselineEffort,
    tasks,
    benchmarkId = null,
  } = input ?? {};
  if (!isLabel(cohort) || !["billed", "estimated"].includes(costSource)) {
    throw new Error(
      "Supply a cohort label and a billed or estimated cost source.",
    );
  }
  if (!isLabel(baselineEffort)) {
    throw new Error("Supply a baseline effort for scored benchmark tasks.");
  }
  if (!Array.isArray(tasks) || tasks.length === 0) {
    throw new Error("Supply scored benchmark tasks.");
  }
  if (benchmarkId !== null && !isLabel(benchmarkId)) {
    throw new Error("Benchmark ID must be a non-empty label or null.");
  }
  const seenAttemptIds = new Set();
  const efforts = new Map();
  let cohortIdentity;
  for (const [index, task] of tasks.entries()) {
    const row = index + 1;
    if (!isLabel(task?.trialId)) {
      throw new Error(`Benchmark task ${row} requires a trial ID.`);
    }
    for (const field of ["provider", "model", "requestedEffort", "protocol"]) {
      if (!isLabel(task[field])) {
        throw new Error(`Benchmark task ${row} requires ${field}.`);
      }
    }
    const serviceTier = optionalLabel(task.serviceTier, "service tier", row);
    const delegationMode = task.delegationMode;
    if (!["disabled", "enabled"].includes(delegationMode)) {
      throw new Error(
        `Benchmark task ${row} requires an enabled or disabled delegation mode.`,
      );
    }
    const identity = JSON.stringify([
      task.provider,
      task.model,
      task.protocol,
      serviceTier,
      delegationMode,
    ]);
    if (cohortIdentity !== undefined && identity !== cohortIdentity) {
      throw new Error(
        "Use one provider, model, protocol, service tier, and delegation mode per benchmark report.",
      );
    }
    cohortIdentity = identity;
    if (typeof task.passed !== "boolean") {
      throw new Error(`Benchmark task ${row} requires a pass or fail result.`);
    }
    const qualityScore = task.qualityScore ?? null;
    if (
      qualityScore !== null &&
      (!Number.isFinite(qualityScore) || qualityScore < 0 || qualityScore > 1)
    ) {
      throw new Error(`Benchmark task ${row} has an invalid quality score.`);
    }
    if (!Array.isArray(task.attempts) || task.attempts.length === 0) {
      throw new Error(`Benchmark task ${row} requires attempts.`);
    }
    const attempts = task.attempts.map((attempt, attemptIndex) => {
      const parsed = readBenchmarkAttempt(attempt, attemptIndex, row);
      if (seenAttemptIds.has(parsed.attemptId)) {
        throw new Error(`Benchmark task ${row} repeats an attempt ID.`);
      }
      if (delegationMode === "disabled" && parsed.kind === "child") {
        throw new Error(
          `Benchmark task ${row} has a child attempt with delegation disabled.`,
        );
      }
      seenAttemptIds.add(parsed.attemptId);
      return parsed;
    });
    if (!attempts.some(({ kind }) => kind === "parent")) {
      throw new Error(`Benchmark task ${row} requires a parent attempt.`);
    }
    const taskLatencyMs = task.taskLatencyMs ?? null;
    if (taskLatencyMs !== null && !isMeasurement(taskLatencyMs)) {
      throw new Error(`Benchmark task ${row} has invalid task latency.`);
    }
    if (!efforts.has(task.requestedEffort)) {
      efforts.set(task.requestedEffort, new Map());
    }
    const effortTrials = efforts.get(task.requestedEffort);
    if (effortTrials.has(task.trialId)) {
      throw new Error(
        `Benchmark task ${row} repeats an effort and trial ID pair.`,
      );
    }
    effortTrials.set(task.trialId, {
      provider: task.provider,
      model: task.model,
      requestedEffort: task.requestedEffort,
      protocol: task.protocol,
      serviceTier,
      delegationMode,
      passed: task.passed,
      qualityScore,
      taskLatencyMs,
      attempts,
    });
  }
  const baselineTrials = efforts.get(baselineEffort);
  if (!baselineTrials || efforts.size < 2) {
    throw new Error(
      "Include the baseline effort and at least one comparison effort.",
    );
  }
  const trialIds = [...baselineTrials.keys()];
  const baseline = summarizeBenchmarkGroup([...baselineTrials.values()]);
  const baselineMean = baseline.cost.meanUsdPerTask;
  const cohorts = [];
  for (const [effort, effortTrials] of efforts) {
    if (
      effortTrials.size !== baselineTrials.size ||
      !trialIds.every((trialId) => effortTrials.has(trialId))
    ) {
      throw new Error(
        "Every effort must have a complete set of matched trial IDs.",
      );
    }
    const summary =
      effort === baselineEffort
        ? baseline
        : summarizeBenchmarkGroup([...effortTrials.values()]);
    const mean = summary.cost.meanUsdPerTask;
    summary.cost.meanChangePct =
      baselineMean > 0 && mean !== null
        ? ((mean - baselineMean) / baselineMean) * 100
        : null;
    cohorts.push(summary);
  }
  return {
    schemaVersion: 1,
    benchmarkId,
    cohort,
    costSource,
    baselineEffort,
    matchedTasks: baselineTrials.size,
    attemptCount: seenAttemptIds.size,
    cohorts,
  };
}

function readTrial(trial, index) {
  const row = index + 1;
  if (!isLabel(trial?.trialId) || !isLabel(trial.requestedEffort)) {
    throw new Error(`Trial ${row} requires a trial ID and requested effort.`);
  }
  const {
    trialId,
    requestedEffort,
    upstreamEffort = null,
    passed,
    costUsd,
    latencyMs,
    firstVisibleTokenMs = null,
    lastVisibleTokenMs = null,
    visibleOutputTokens = null,
    reasoningTokens = null,
    subagentCount = null,
  } = trial;

  if (upstreamEffort !== null && !isLabel(upstreamEffort)) {
    throw new Error(`Trial ${row} has an invalid upstream effort.`);
  }
  if (typeof passed !== "boolean") {
    throw new Error(`Trial ${row} requires a pass or fail result.`);
  }
  if (costUsd !== null && !isMeasurement(costUsd)) {
    throw new Error(`Trial ${row} requires a nonnegative cost or null.`);
  }
  if (
    !isMeasurement(latencyMs) ||
    [firstVisibleTokenMs, lastVisibleTokenMs].some(
      (time) => time !== null && (!isMeasurement(time) || time > latencyMs),
    ) ||
    (firstVisibleTokenMs !== null &&
      lastVisibleTokenMs !== null &&
      firstVisibleTokenMs > lastVisibleTokenMs)
  ) {
    throw new Error(
      `Trial ${row} has invalid latency or visible token timing.`,
    );
  }
  if (
    [visibleOutputTokens, reasoningTokens, subagentCount].some(
      (count) => count !== null && (!Number.isSafeInteger(count) || count < 0),
    )
  ) {
    throw new Error(`Trial ${row} has invalid token or Sub-Agent counts.`);
  }

  const visibleTokensPerSecond =
    visibleOutputTokens > 1 &&
    firstVisibleTokenMs !== null &&
    lastVisibleTokenMs !== null &&
    lastVisibleTokenMs > firstVisibleTokenMs
      ? ((visibleOutputTokens - 1) * 1000) /
        (lastVisibleTokenMs - firstVisibleTokenMs)
      : null;

  return {
    trialId,
    requestedEffort,
    upstreamEffort,
    passed,
    costUsd,
    latencyMs,
    firstVisibleTokenMs,
    visibleTokensPerSecond,
    reasoningTokens,
    subagentCount,
  };
}

function summarizeMeasurements(values) {
  const sorted = values.filter(isMeasurement).sort((a, b) => a - b);
  const samples = sorted.length;
  return {
    samples,
    p50: sorted[Math.ceil(samples * 0.5) - 1] ?? null,
    p95: sorted[Math.ceil(samples * 0.95) - 1] ?? null,
  };
}

function summarizeEffort(requestedEffort, trials) {
  const passes = trials.filter(({ passed }) => passed).length;
  const costs = trials.map(({ costUsd }) => costUsd).filter(isMeasurement);
  const totalUsd =
    costs.length === trials.length
      ? costs.reduce((total, cost) => total + cost, 0)
      : null;
  const upstreamEfforts = new Map();
  for (const { upstreamEffort } of trials) {
    upstreamEfforts.set(
      upstreamEffort,
      (upstreamEfforts.get(upstreamEffort) ?? 0) + 1,
    );
  }

  return {
    requestedEffort,
    upstreamEfforts: Array.from(upstreamEfforts, ([effort, count]) => ({
      effort,
      trials: count,
    })),
    trials: trials.length,
    passes,
    passRate: passes / trials.length,
    cost: {
      pricedTrials: costs.length,
      totalUsd,
      meanUsd: totalUsd === null ? null : totalUsd / trials.length,
      perPassUsd: totalUsd === null || passes === 0 ? null : totalUsd / passes,
    },
    latencyMs: summarizeMeasurements(trials.map(({ latencyMs }) => latencyMs)),
    firstVisibleTokenMs: summarizeMeasurements(
      trials.map(({ firstVisibleTokenMs }) => firstVisibleTokenMs),
    ),
    visibleTokensPerSecond: summarizeMeasurements(
      trials.map(({ visibleTokensPerSecond }) => visibleTokensPerSecond),
    ),
    reasoningTokens: summarizeMeasurements(
      trials.map(({ reasoningTokens }) => reasoningTokens),
    ),
    subagents: {
      samples: trials.filter(({ subagentCount }) => subagentCount !== null)
        .length,
      trialsWithSubagents: trials.filter(
        ({ subagentCount }) => subagentCount > 0,
      ).length,
    },
  };
}

export function compareReasoningEfforts(input) {
  const { cohort, costSource, baselineEffort, efforts, trials } = input ?? {};
  if (!isLabel(cohort) || !["billed", "estimated"].includes(costSource)) {
    throw new Error(
      "Supply a cohort label and a billed or estimated cost source.",
    );
  }
  if (
    !Array.isArray(efforts) ||
    efforts.length < 2 ||
    !efforts.every(isLabel) ||
    new Set(efforts).size !== efforts.length ||
    !efforts.includes(baselineEffort)
  ) {
    throw new Error(
      "Supply at least two distinct efforts including the baseline.",
    );
  }
  if (!Array.isArray(trials) || trials.length === 0) {
    throw new Error("Supply recorded trials for each declared effort.");
  }

  const byEffort = new Map(efforts.map((effort) => [effort, new Map()]));
  const trialIds = new Set();
  for (const [index, inputTrial] of trials.entries()) {
    const trial = readTrial(inputTrial, index);
    const effortTrials = byEffort.get(trial.requestedEffort);
    if (!effortTrials)
      throw new Error(`Trial ${index + 1} uses an undeclared effort.`);
    if (effortTrials.has(trial.trialId)) {
      throw new Error(
        `Trial ${index + 1} duplicates an effort and trial ID pair.`,
      );
    }
    effortTrials.set(trial.trialId, trial);
    trialIds.add(trial.trialId);
  }

  const summaries = [];
  for (const [effort, effortTrials] of byEffort) {
    if (effortTrials.size !== trialIds.size) {
      throw new Error(
        "Every effort must have a complete set of matched trial IDs.",
      );
    }
    summaries.push(summarizeEffort(effort, [...effortTrials.values()]));
  }
  const baselineMean = summaries.find(
    ({ requestedEffort }) => requestedEffort === baselineEffort,
  ).cost.meanUsd;
  for (const { cost } of summaries) {
    cost.meanChangePct =
      baselineMean > 0 && cost.meanUsd !== null
        ? ((cost.meanUsd - baselineMean) / baselineMean) * 100
        : null;
  }

  return {
    cohort,
    costSource,
    baselineEffort,
    matchedTrials: trialIds.size,
    efforts: summaries,
  };
}

function run(args) {
  const usage =
    "Usage: node scripts/compare-reasoning-efforts.mjs [--benchmark] <results.json|->";
  if (args.length === 1 && args[0] === "--help") {
    console.log(usage);
    return;
  }
  const benchmarkMode = args[0] === "--benchmark";
  const sourceArg = benchmarkMode ? args[1] : args[0];
  if (args.length !== (benchmarkMode ? 2 : 1)) throw new Error(usage);

  let input;
  try {
    const source = readFileSync(sourceArg === "-" ? 0 : sourceArg, "utf8");
    input = JSON.parse(source.replace(/^\uFEFF/u, ""));
  } catch {
    throw new Error("Could not read results JSON.");
  }
  const output = benchmarkMode
    ? summarizeReasoningBenchmark(input)
    : compareReasoningEfforts(input);
  console.log(JSON.stringify(output, null, 2));
}

if (
  process.argv[1] &&
  pathToFileURL(resolve(process.argv[1])).href === import.meta.url
) {
  try {
    run(process.argv.slice(2));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
