import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type {
  RequestHealthOverview,
  RequestHealthThroughputMetrics,
} from "@/types/proxy";
import { CockpitSummary, type CockpitDetailTarget } from "./CockpitSummary";
import { headlineThroughputCohort } from "./CockpitThroughput";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: Record<string, string | number>) =>
      values ? `${key} ${Object.values(values).join(" ")}` : key,
    i18n: { resolvedLanguage: "en" },
  }),
}));

function throughputFixture(): RequestHealthThroughputMetrics {
  const window = (sampleCount: number, rate: number) => ({
    sampleCount,
    outputTokensPerSecondP50: rate,
    outputTokensPerSecondMax: rate + 6,
    ttftP50Ms: 120,
    ttftP95Ms: 220,
    inputTokensP50: 1000,
  });
  return {
    currentMinutes: 1,
    baselineHours: 24,
    weekHours: 168,
    scanLimit: 4096,
    minimumSamples: 10,
    slowdownThresholdPercent: 25,
    minimumOutputTokens: 8,
    minimumOutputDurationMs: 100,
    coverage: {
      current: { scannedRows: 30, sampleCapped: false },
      baseline: { scannedRows: 100, sampleCapped: false },
      week: { scannedRows: 200, sampleCapped: false },
    },
    cohorts: [
      {
        scope: {
          appType: "codex",
          providerId: "provider-slow",
          providerName: "Slow provider",
          model: "slow-model",
          openAiOfficial: false,
        },
        current: window(3, 4),
        baseline: window(12, 12),
        week: window(15, 14),
        comparison: {
          baselineRatio: 0.33,
          weekRatio: 0.29,
          slowdownPercent: 67,
          status: "slower",
        },
        signals: {
          current: {
            rateLimited: 2,
            upstreamUnavailable: 0,
            streamInterrupted: 0,
          },
          baseline: {
            rateLimited: 0,
            upstreamUnavailable: 0,
            streamInterrupted: 0,
          },
        },
      },
      {
        scope: {
          appType: "codex",
          providerId: "provider-fast",
          providerName: "Fast provider",
          model: "fast-model",
          openAiOfficial: false,
        },
        current: window(12, 42),
        baseline: window(11, 40),
        week: window(14, 41),
        comparison: {
          baselineRatio: 1.05,
          weekRatio: 1.02,
          slowdownPercent: null,
          status: "within_baseline",
        },
        signals: {
          current: {
            rateLimited: 0,
            upstreamUnavailable: 0,
            streamInterrupted: 0,
          },
          baseline: {
            rateLimited: 0,
            upstreamUnavailable: 0,
            streamInterrupted: 0,
          },
        },
      },
    ],
  };
}

function overviewFixture(): RequestHealthOverview {
  return {
    capturedAt: "2026-12-07T08:30:00Z",
    throughput: throughputFixture(),
    requestLog: {
      loggingEnabled: true,
      metrics: {
        windowHours: 1,
        scanLimit: 4096,
        sampleCapped: false,
        logged: 12,
        failed: 0,
        rateLimited: 0,
        serverErrors: 0,
        latencyP95Ms: 500,
        firstTokenP95Ms: 120,
        recentFailures: [],
      },
    },
    retries: {
      streamScheduled: 0,
      streamDispatched: 0,
      streamExhausted: 0,
      transportRetries: 0,
      latestAt: null,
    },
    lifecycle: {
      history: null,
      recovery: {
        owner: "rust",
        enabled: true,
        restartAttempts: 0,
        windowMinutes: 10,
      },
    },
  };
}

describe("CockpitSummary throughput headline", () => {
  it("uses the most represented cohort instead of the most slowed cohort", () => {
    const metrics = throughputFixture();

    expect(headlineThroughputCohort(metrics)?.scope.providerId).toBe(
      "provider-fast",
    );
  });

  it("labels the headline window and shows its provider and model scope", () => {
    const open = vi.fn<(target: CockpitDetailTarget) => void>();
    render(
      <CockpitSummary
        overview={overviewFixture()}
        onOpen={open}
        controls={{ throughput: "throughput-details" }}
      />,
    );

    expect(
      screen.getByRole("button", {
        name: /requestHealthThroughput\.observedOutputRate requestHealthThroughput\.currentMinute/,
      }),
    ).toBeVisible();
    expect(screen.getByText(/Fast provider · fast-model/)).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.tokensPerSecond 42"),
    ).toBeVisible();
    expect(
      screen.getByText(
        /requestHealthThroughput\.highestObservedShort.*requestHealthThroughput\.tokensPerSecond 48/,
      ),
    ).toBeVisible();
    expect(
      screen.getByText(/cockpitDashboard\.slowerCohorts · 1/),
    ).toBeVisible();
    expect(screen.queryByText(/Slow provider · slow-model/)).toBeNull();
  });
});
