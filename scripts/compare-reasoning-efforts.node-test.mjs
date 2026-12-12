import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  compareReasoningEfforts,
  summarizeReasoningBenchmark,
} from "./compare-reasoning-efforts.mjs";

function matchedResults() {
  return {
    cohort: "synthetic provider / synthetic model",
    costSource: "billed",
    baselineEffort: "medium",
    efforts: ["ultra", "medium"],
    trials: [
      {
        trialId: "routing:1",
        requestedEffort: "medium",
        upstreamEffort: "medium",
        passed: true,
        costUsd: 0.125,
        latencyMs: 700,
        firstVisibleTokenMs: 200,
        lastVisibleTokenMs: 600,
        visibleOutputTokens: 41,
        reasoningTokens: 20,
        subagentCount: 0,
      },
      {
        trialId: "routing:2",
        requestedEffort: "ultra",
        upstreamEffort: "max",
        passed: false,
        costUsd: 0.5,
        latencyMs: 1700,
        firstVisibleTokenMs: 1100,
        lastVisibleTokenMs: 1500,
        visibleOutputTokens: 21,
        reasoningTokens: 500,
      },
      {
        trialId: "routing:2",
        requestedEffort: "medium",
        upstreamEffort: "medium",
        passed: true,
        costUsd: 0.25,
        latencyMs: 850,
        firstVisibleTokenMs: 300,
        lastVisibleTokenMs: 700,
        visibleOutputTokens: 21,
        reasoningTokens: 40,
        subagentCount: 0,
      },
      {
        trialId: "routing:1",
        requestedEffort: "ultra",
        upstreamEffort: "max",
        passed: true,
        costUsd: 0.25,
        latencyMs: 1400,
        firstVisibleTokenMs: 800,
        lastVisibleTokenMs: 1200,
        visibleOutputTokens: 41,
        reasoningTokens: 300,
        subagentCount: 1,
      },
    ],
  };
}

function unpricedResults() {
  return {
    cohort: "synthetic provider / synthetic model",
    costSource: "estimated",
    baselineEffort: "medium",
    efforts: ["medium", "high"],
    trials: [
      {
        trialId: "routing:1",
        requestedEffort: "medium",
        passed: true,
        costUsd: 0,
        latencyMs: 100,
        firstVisibleTokenMs: 90,
        lastVisibleTokenMs: 90,
        visibleOutputTokens: 5,
        reasoningTokens: 0,
      },
      {
        trialId: "routing:1",
        requestedEffort: "high",
        upstreamEffort: null,
        passed: false,
        costUsd: null,
        latencyMs: 300,
        firstVisibleTokenMs: null,
        lastVisibleTokenMs: null,
        visibleOutputTokens: null,
        reasoningTokens: null,
        subagentCount: null,
      },
    ],
  };
}

function scoredBenchmarkResults() {
  return {
    benchmarkId: "quality-pilot-1",
    cohort: "synthetic provider / synthetic model / responses / standard",
    costSource: "estimated",
    baselineEffort: "medium",
    tasks: [
      {
        trialId: "task-1",
        provider: "synthetic-provider",
        model: "synthetic-model",
        requestedEffort: "medium",
        protocol: "responses",
        serviceTier: "standard",
        delegationMode: "enabled",
        passed: true,
        qualityScore: 0.8,
        taskLatencyMs: 1000,
        attempts: [
          {
            attemptId: "task-1-parent",
            kind: "parent",
            upstreamEffort: "medium",
            costUsd: 0.25,
            latencyMs: 1000,
            firstVisibleTokenMs: 200,
            lastVisibleTokenMs: 800,
            visibleOutputTokens: 31,
            reasoningTokens: 100,
          },
        ],
      },
      {
        trialId: "task-1",
        provider: "synthetic-provider",
        model: "synthetic-model",
        requestedEffort: "high",
        protocol: "responses",
        serviceTier: "standard",
        delegationMode: "enabled",
        passed: true,
        qualityScore: 0.95,
        taskLatencyMs: 2200,
        attempts: [
          {
            attemptId: "task-1-high-parent",
            kind: "parent",
            upstreamEffort: "high",
            costUsd: 0.5,
            latencyMs: 1800,
            firstVisibleTokenMs: 500,
            lastVisibleTokenMs: 1300,
            visibleOutputTokens: 31,
            reasoningTokens: 300,
          },
          {
            attemptId: "task-1-high-retry",
            kind: "retry",
            upstreamEffort: "high",
            costUsd: 0.125,
            latencyMs: 300,
          },
          {
            attemptId: "task-1-high-child",
            kind: "child",
            upstreamEffort: "medium",
            costUsd: 0.25,
            latencyMs: 400,
          },
        ],
      },
    ],
  };
}

test("compares cost and quality across matched trials with equal visible generation speed", () => {
  const input = matchedResults();
  const report = compareReasoningEfforts(input);
  assert.equal(report.cohort, input.cohort);
  assert.equal(report.costSource, "billed");
  assert.equal(report.baselineEffort, "medium");
  assert.equal(report.matchedTrials, 2);
  const [ultra, medium] = report.efforts;
  assert.equal(ultra.requestedEffort, "ultra");
  assert.deepEqual(ultra.upstreamEfforts, [{ effort: "max", trials: 2 }]);
  assert.equal(ultra.trials, 2);
  assert.equal(ultra.passes, 1);
  assert.equal(ultra.passRate, 0.5);
  assert.deepEqual(ultra.cost, {
    pricedTrials: 2,
    totalUsd: 0.75,
    meanUsd: 0.375,
    perPassUsd: 0.75,
    meanChangePct: 100,
  });
  assert.deepEqual(ultra.reasoningTokens, { samples: 2, p50: 300, p95: 500 });
  assert.deepEqual(ultra.subagents, { samples: 1, trialsWithSubagents: 1 });
  assert.deepEqual(ultra.latencyMs, { samples: 2, p50: 1400, p95: 1700 });
  assert.deepEqual(ultra.firstVisibleTokenMs, {
    samples: 2,
    p50: 800,
    p95: 1100,
  });
  assert.deepEqual(ultra.visibleTokensPerSecond, {
    samples: 2,
    p50: 50,
    p95: 100,
  });

  assert.equal(medium.requestedEffort, "medium");
  assert.equal(medium.passRate, 1);
  assert.deepEqual(medium.cost, {
    pricedTrials: 2,
    totalUsd: 0.375,
    meanUsd: 0.1875,
    perPassUsd: 0.1875,
    meanChangePct: 0,
  });
  assert.deepEqual(medium.reasoningTokens, { samples: 2, p50: 20, p95: 40 });
  assert.deepEqual(medium.subagents, { samples: 2, trialsWithSubagents: 0 });
  assert.deepEqual(medium.visibleTokensPerSecond, ultra.visibleTokensPerSecond);
});

test("distinguishes measured zero cost and tokens from missing observations", () => {
  const report = compareReasoningEfforts(unpricedResults());
  const [medium, high] = report.efforts;
  assert.equal(report.costSource, "estimated");
  assert.deepEqual(medium.cost, {
    pricedTrials: 1,
    totalUsd: 0,
    meanUsd: 0,
    perPassUsd: 0,
    meanChangePct: null,
  });
  assert.deepEqual(high.cost, {
    pricedTrials: 0,
    totalUsd: null,
    meanUsd: null,
    perPassUsd: null,
    meanChangePct: null,
  });
  assert.equal(high.passRate, 0);
  assert.deepEqual(high.upstreamEfforts, [{ effort: null, trials: 1 }]);
  assert.deepEqual(medium.reasoningTokens, { samples: 1, p50: 0, p95: 0 });
  const noSamples = { samples: 0, p50: null, p95: null };
  assert.deepEqual(high.reasoningTokens, noSamples);
  assert.deepEqual(high.firstVisibleTokenMs, noSamples);
  assert.deepEqual(medium.visibleTokensPerSecond, noSamples);
  assert.deepEqual(high.visibleTokensPerSecond, noSamples);
});

test("reports cost coverage for partly priced trials and retains each quality result", () => {
  const input = matchedResults();
  input.trials[1].costUsd = null;
  const [ultra] = compareReasoningEfforts(input).efforts;
  assert.equal(ultra.passRate, 0.5);
  assert.deepEqual(ultra.cost, {
    pricedTrials: 1,
    totalUsd: null,
    meanUsd: null,
    perPassUsd: null,
    meanChangePct: null,
  });
});

test("calculates fully priced failed trials without dividing by zero passes", () => {
  const input = unpricedResults();
  input.trials[1].costUsd = 0.25;
  const [, high] = compareReasoningEfforts(input).efforts;
  assert.deepEqual(high.cost, {
    pricedTrials: 1,
    totalUsd: 0.25,
    meanUsd: 0.25,
    perPassUsd: null,
    meanChangePct: null,
  });
});

test("rejects incomplete, duplicate, and undeclared effort observations", () => {
  const input = matchedResults();
  assert.throws(
    () => compareReasoningEfforts({ ...input, trials: input.trials.slice(1) }),
    /matched trial IDs/i,
  );
  const [trial, ...remainingTrials] = input.trials;
  assert.throws(
    () =>
      compareReasoningEfforts({
        ...input,
        trials: [{ ...trial, trialId: "unmatched:1" }, ...remainingTrials],
      }),
    /matched trial IDs/i,
  );
  assert.throws(
    () =>
      compareReasoningEfforts({ ...input, trials: [...input.trials, trial] }),
    /duplicat/i,
  );
  assert.throws(
    () =>
      compareReasoningEfforts({
        ...input,
        trials: [{ ...trial, requestedEffort: "high" }, ...remainingTrials],
      }),
    /undeclared effort/i,
  );
});

test("rejects invalid costs, grades, token counts, and timing", () => {
  const input = matchedResults();
  const [trial, ...remainingTrials] = input.trials;
  const invalidMeasurements = [
    [{ costUsd: undefined }, /cost/i],
    [{ costUsd: -1 }, /cost/i],
    [{ costUsd: "0.125" }, /cost/i],
    [{ passed: "true" }, /pass or fail/i],
    [{ reasoningTokens: 1.5 }, /counts/i],
    [{ subagentCount: -1 }, /counts/i],
    [{ latencyMs: -1 }, /latency/i],
    [{ firstVisibleTokenMs: 650 }, /timing/i],
    [{ lastVisibleTokenMs: 701 }, /timing/i],
  ];
  for (const [replacement, expectedError] of invalidMeasurements) {
    assert.throws(
      () =>
        compareReasoningEfforts({
          ...input,
          trials: [{ ...trial, ...replacement }, ...remainingTrials],
        }),
      expectedError,
    );
  }
});

const cli = fileURLToPath(
  new URL("./compare-reasoning-efforts.mjs", import.meta.url),
);

test("CLI reads JSON from stdin and emits the same summary as the API", () => {
  const input = unpricedResults();
  const result = spawnSync(process.execPath, [cli, "-"], {
    encoding: "utf8",
    input: `\uFEFF${JSON.stringify(input)}`,
    windowsHide: true,
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(JSON.parse(result.stdout), compareReasoningEfforts(input));
});

test("CLI reports malformed JSON without echoing its contents", () => {
  const result = spawnSync(process.execPath, [cli, "-"], {
    encoding: "utf8",
    input: "SYNTHETIC_INPUT_MARKER",
    windowsHide: true,
  });
  assert.ifError(result.error);
  assert.equal(result.status, 1);
  assert.equal(result.stdout, "");
  assert.match(result.stderr, /^Could not read results JSON\.\r?\n$/u);
});

test("summarizes scored task quality and deduplicates retry and child costs", () => {
  const report = summarizeReasoningBenchmark(scoredBenchmarkResults());
  assert.equal(report.schemaVersion, 1);
  assert.equal(report.matchedTasks, 1);
  assert.equal(report.attemptCount, 4);
  const medium = report.cohorts.find(
    ({ requestedEffort }) => requestedEffort === "medium",
  );
  const high = report.cohorts.find(
    ({ requestedEffort }) => requestedEffort === "high",
  );
  assert.equal(medium.cost.totalUsd, 0.25);
  assert.equal(medium.quality.meanScore, 0.8);
  assert.equal(medium.quality.passRate, 1);
  assert.equal(high.cost.totalUsd, 0.875);
  assert.equal(high.cost.meanChangePct, 250);
  assert.equal(high.cost.perPassUsd, 0.875);
  assert.equal(high.quality.meanScore, 0.95);
  assert.equal(high.delegation.childAttempts, 1);
  assert.equal(high.delegation.retryAttempts, 1);
  assert.equal(high.delegationMode, "enabled");
  assert.equal(high.latencyMs.p50, 2200);
  assert.equal(high.firstVisibleTokenMs.p50, 500);
  assert.equal(high.visibleTokensPerSecond.p50, 37.5);
  assert.deepEqual(high.upstreamEfforts, [{ effort: "high", attempts: 2 }]);
});

test("benchmark CLI emits a Cockpit-importable scored summary", () => {
  const result = spawnSync(process.execPath, [cli, "--benchmark", "-"], {
    encoding: "utf8",
    input: JSON.stringify(scoredBenchmarkResults()),
    windowsHide: true,
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  const output = JSON.parse(result.stdout);
  assert.equal(output.schemaVersion, 1);
  assert.equal(output.cohorts.length, 2);
  assert.equal(output.cohorts[1].quality.scoredTasks, 1);
});

test("rejects duplicate benchmark attempt IDs and missing baseline efforts", () => {
  const input = scoredBenchmarkResults();
  input.tasks[1].attempts[1].attemptId = "task-1-parent";
  assert.throws(
    () => summarizeReasoningBenchmark(input),
    /repeats an attempt ID/i,
  );
  const missingBaseline = scoredBenchmarkResults();
  missingBaseline.baselineEffort = "ultra";
  assert.throws(
    () => summarizeReasoningBenchmark(missingBaseline),
    /include the baseline effort/i,
  );
});

test("requires matching effort trials and a fixed cohort", () => {
  const input = scoredBenchmarkResults();
  input.tasks[1].trialId = "task-2";
  assert.throws(() => summarizeReasoningBenchmark(input), /matched trial IDs/i);
  const mixedCohort = scoredBenchmarkResults();
  mixedCohort.tasks[1].serviceTier = "priority";
  assert.throws(
    () => summarizeReasoningBenchmark(mixedCohort),
    /one provider/i,
  );
  const mixedDelegation = scoredBenchmarkResults();
  mixedDelegation.tasks[1].delegationMode = "disabled";
  assert.throws(
    () => summarizeReasoningBenchmark(mixedDelegation),
    /delegation mode per benchmark/i,
  );
});

test("carries failed tasks and suppresses incomplete cost and timing data", () => {
  const input = scoredBenchmarkResults();
  const highTask = input.tasks[1];
  highTask.passed = false;
  highTask.taskLatencyMs = null;
  const failedReport = summarizeReasoningBenchmark(input);
  assert.equal(failedReport.cohorts[1].quality.passRate, 0);
  assert.equal(failedReport.cohorts[1].cost.totalUsd, 0.875);
  assert.equal(failedReport.cohorts[1].cost.perPassUsd, null);
  assert.equal(failedReport.cohorts[1].latencyMs.samples, 0);
  highTask.attempts[2].costUsd = null;
  const incompleteReport = summarizeReasoningBenchmark(input);
  assert.equal(incompleteReport.cohorts[1].cost.pricedTasks, 0);
  assert.equal(incompleteReport.cohorts[1].cost.totalUsd, null);
  assert.equal(incompleteReport.cohorts[1].cost.meanChangePct, null);
});

test("scores pass-only tasks and uses the latest measured parent stream", () => {
  const input = scoredBenchmarkResults();
  const high = input.tasks[1];
  delete high.qualityScore;
  high.attempts[1].latencyMs = 800;
  high.attempts[1].firstVisibleTokenMs = 250;
  high.attempts[1].lastVisibleTokenMs = 750;
  high.attempts[1].visibleOutputTokens = 26;
  const [, row] = summarizeReasoningBenchmark(input).cohorts;
  assert.deepEqual(row.quality, {
    scoredTasks: 1,
    rubricScores: 0,
    meanScore: null,
    passed: 1,
    passRate: 1,
  });
  assert.deepEqual(row.firstVisibleTokenMs, { samples: 1, p50: 250, p95: 250 });
  assert.deepEqual(row.visibleTokensPerSecond, {
    samples: 1,
    p50: 50,
    p95: 50,
  });
});

test("keeps visible speed measured independently of first-visible timing", () => {
  const input = scoredBenchmarkResults();
  const parent = input.tasks[1].attempts[0];
  delete parent.firstVisibleTokenMs;
  delete parent.lastVisibleTokenMs;
  delete parent.reasoningTokens;
  parent.visibleDurationMs = 800;
  parent.visibleOutputTokens = 41;

  const [, high] = summarizeReasoningBenchmark(input).cohorts;
  assert.deepEqual(high.firstVisibleTokenMs, {
    samples: 0,
    p50: null,
    p95: null,
  });
  assert.deepEqual(high.visibleTokensPerSecond, {
    samples: 1,
    p50: 50,
    p95: 50,
  });
});
