# Reasoning effort benchmark

Use `scripts/compare-reasoning-efforts.mjs` to compare recorded trials for one provider, served model, protocol, service tier, and cache policy. The script reads a JSON file or standard input and prints a JSON summary. It needs no provider connection.

## Collect matched trials

1. Choose a baseline and the effort levels the provider or router exposes. Run every effort on the same task and repeat. Keep the prompt, context, tool permissions, output cap, and model version fixed. Interleave the effort order and record warm and cold cache trials in their own cohorts.
2. Set a pass rule for each case before collecting responses. Use existing regression tests for code changes and a blind rubric with concrete requirements for responses that need human judgment. Keep failed, truncated, and timed-out trials in the results.
3. Measure single-request cost with delegation disabled, then run a cohort with delegation enabled to measure the workflow cost. For workflow trials, include the cost of each related provider attempt, retry, and child call once. Record a child count only when the collector can attribute actual launches to the trial. Use the same task-level pass rule for both cohorts. To measure proactive delegation, keep the prompt neutral about whether it should spawn agents.
4. Record the requested and forwarded effort for each trial. Set `upstreamEffort` to `null` when the collector cannot verify the forwarded value or the trial used multiple forwarded values. The same forwarded effort under two different selections can still have different delegation behavior.

A pilot can use ten representative tasks with three repeats per effort. Include quick edits, fixes with regression tests, and harder tasks that can benefit from delegation. An example single-request case is to give every effort the same failing catalog-selection snippet and require that a valid empty canonical catalog wins over stale legacy rows, while an absent or malformed canonical catalog falls back. Score every answer against those cases. For delegation, use a task with independent checks and record whether each check passed and whether any children launched.

## Run the comparison

Save the following synthetic example as `results.json`. Each `trialId` identifies the same task and repeat across the declared efforts.

```json
{
  "cohort": "example provider / example model / Responses / standard / cold",
  "costSource": "estimated",
  "baselineEffort": "medium",
  "efforts": ["medium", "high"],
  "trials": [
    {
      "trialId": "catalog-empty-1",
      "requestedEffort": "medium",
      "upstreamEffort": "medium",
      "passed": true,
      "costUsd": 0.004,
      "latencyMs": 1500,
      "firstVisibleTokenMs": 500,
      "lastVisibleTokenMs": 1300,
      "visibleOutputTokens": 41,
      "reasoningTokens": 100,
      "subagentCount": 0
    },
    {
      "trialId": "catalog-empty-1",
      "requestedEffort": "high",
      "upstreamEffort": "high",
      "passed": true,
      "costUsd": 0.006,
      "latencyMs": 2200,
      "firstVisibleTokenMs": 1200,
      "lastVisibleTokenMs": 2000,
      "visibleOutputTokens": 41,
      "reasoningTokens": 300,
      "subagentCount": 0
    }
  ]
}
```

```sh
node scripts/compare-reasoning-efforts.mjs results.json
node --test scripts/compare-reasoning-efforts.node-test.mjs
```

For scored task runs, use benchmark mode. Keep provider, served model, protocol,
service tier, and delegation mode fixed within the file. Record each task and
repeat under the same `trialId` for each tested effort. Score every run at task
level with `passed` and an optional `qualityScore` from 0 to 1. Record
`taskLatencyMs` as the task's elapsed wall time, including any concurrent work.

Give each provider call a unique `attemptId` and a `kind` of `parent`, `retry`,
or `child`. Include failed calls and their costs. Record the attempts in order
and label retries made by a Sub-Agent as `child`. The task total counts each
attempt once. The latest measured parent or parent retry supplies visible stream
and reasoning metrics. Record `taskLatencyMs` as the wall-clock duration of the
task across attempts.
Save this synthetic example as `benchmark.json`. Medium fails the check. High
passes after a retry and one child call.

```json
{
  "benchmarkId": "catalog-selection-pilot-1",
  "cohort": "provider / model / responses / standard",
  "costSource": "estimated",
  "baselineEffort": "medium",
  "tasks": [
    {
      "trialId": "catalog-empty-1",
      "provider": "provider",
      "model": "model",
      "requestedEffort": "medium",
      "protocol": "responses",
      "serviceTier": "standard",
      "delegationMode": "enabled",
      "passed": false,
      "qualityScore": 0.5,
      "taskLatencyMs": 900,
      "attempts": [
        {
          "attemptId": "catalog-empty-1-medium-parent",
          "kind": "parent",
          "upstreamEffort": "medium",
          "costUsd": 0.002
        }
      ]
    },
    {
      "trialId": "catalog-empty-1",
      "provider": "provider",
      "model": "model",
      "requestedEffort": "high",
      "protocol": "responses",
      "serviceTier": "standard",
      "delegationMode": "enabled",
      "passed": true,
      "qualityScore": 0.9,
      "taskLatencyMs": 2000,
      "attempts": [
        {
          "attemptId": "catalog-empty-1-high-parent",
          "kind": "parent",
          "upstreamEffort": "high",
          "costUsd": 0.004,
          "latencyMs": 1500,
          "firstVisibleTokenMs": 500,
          "lastVisibleTokenMs": 1300,
          "visibleOutputTokens": 41,
          "reasoningTokens": 300
        },
        {
          "attemptId": "catalog-empty-1-high-retry",
          "kind": "retry",
          "upstreamEffort": "high",
          "costUsd": 0.001
        },
        {
          "attemptId": "catalog-empty-1-high-child",
          "kind": "child",
          "upstreamEffort": "medium",
          "costUsd": 0.001,
          "latencyMs": 400
        }
      ]
    }
  ]
}
```

```sh
node scripts/compare-reasoning-efforts.mjs --benchmark benchmark.json > benchmark-summary.json
```

In **Cockpit → Reasoning effort → Scored trials**, choose **Import report** and
select `benchmark-summary.json`. The report uses `schemaVersion: 1` with one row
per requested effort. The `quality` object contains pass count, pass rate, and
the mean score and coverage for trials with optional rubric scores.
The `cost` object includes pricing coverage, cost per task, cost per passing
task, and the change from the baseline. `delegation` reports child and retry
counts. Missing prices remain unknown, and the script rejects repeated attempt
IDs. In the example, High costs $0.006 per passing task. Medium costs $0.002
and records zero passing tasks.

Choose `billed` for provider-reported charges and `estimated` for costs calculated from usage and pricing. Use `null` for unknown costs and reserve `0` for a known zero charge. Use measurements and redacted labels as input. The summary reports mean cost change relative to the baseline and cost per pass, which divides the total including failures by the number of passing trials. It suppresses cost comparisons where the required coverage or denominator is missing.

Measure `latencyMs` from trial start to completion or failure. On streams, `firstVisibleTokenMs` and `lastVisibleTokenMs` are elapsed times to the first and last visible answer text. Count visible answer tokens using a consistent tokenizer or a provider metric with the same definition. Omit unavailable stream measurements or use `null`. The script estimates visible generation speed as `(visibleOutputTokens - 1) × 1000 / (lastVisibleTokenMs - firstVisibleTokenMs)` and reports observed sample counts and nearest-rank percentiles. Record provider-reported reasoning tokens separately where available. In the example, High’s mean cost is 50% higher and both efforts generate 50 visible tokens per second after first text, while High takes 700 ms longer to begin streaming.

## Use the results in Cockpit

Live requests shows recent Codex proxy traffic by provider, model, protocol, and service tier. It shows requested and forwarded effort, estimated price coverage, parent and child requests, first visible text, and throughput when the provider reports a usable visible token count. The view offers 24-hour and 7-day windows using up to 2,000 recent request log rows.

Scored trials shows pass rate, cost per pass, cost uplift, time to first visible text, task latency, and median visible tokens/sec. Blank targets use the available baseline metrics. Set a minimum pass rate, maximum p95 task latency, or minimum visible generation speed to find the lowest measured cost per pass that meets those requirements. Collect more cases when the paired quality or cost differences are inconclusive.

Source tests use synthetic data. For the live pilot, collect matched trials from the same provider and model with delegation disabled, then repeat on tasks with parallel subtasks and delegation enabled. Host-mediated provider reports can supply billed cost. The Cockpit live view uses estimates from locally configured prices.
