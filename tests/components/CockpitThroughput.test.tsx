import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ComponentProps, PropsWithChildren } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CockpitDashboard } from "@/components/cockpit/CockpitDashboard";
import { CockpitThroughput } from "@/components/cockpit/CockpitThroughput";
import { useSuspiciousInstructionActivity } from "@/hooks/useSuspiciousInstructionActivity";
import { proxyApi } from "@/lib/api/proxy";
import type {
  RequestHealthDiagnostic,
  RequestHealthOpenAIStatus,
  RequestHealthOverview,
  RequestHealthSnapshot,
  RequestHealthThroughputCohort,
  RequestHealthThroughputMetrics,
  RequestHealthThroughputSignals,
} from "@/types/proxy";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    i18n: { resolvedLanguage: "en" },
    t: (key: string, options?: Record<string, string | number>) =>
      [key, ...Object.values(options ?? {})].join(" "),
  }),
}));

vi.mock("@/lib/api/proxy", () => ({
  proxyApi: { getRequestHealthOpenAIStatus: vi.fn() },
}));

vi.mock("@/hooks/useSuspiciousInstructionActivity", () => ({
  useSuspiciousInstructionActivity: vi.fn(() => []),
}));

const capturedAt = "2026-12-06T03:00:00Z";
const officialCohort: RequestHealthThroughputCohort = {
  scope: {
    appType: "codex",
    providerId: "codex-official",
    providerName: "Codex Official",
    model: "model-a",
    openAiOfficial: true,
  },
  current: {
    sampleCount: 12,
    outputTokensPerSecondP50: 20,
    outputTokensPerSecondMax: 28,
    ttftP50Ms: 1500,
    ttftP95Ms: 1800,
    inputTokensP50: 1600,
  },
  baseline: {
    sampleCount: 30,
    outputTokensPerSecondP50: 40,
    outputTokensPerSecondMax: 55,
    ttftP50Ms: 800,
    ttftP95Ms: 950,
    inputTokensP50: 1000,
  },
  week: {
    sampleCount: 150,
    outputTokensPerSecondP50: 32,
    outputTokensPerSecondMax: 60,
    ttftP50Ms: 950,
    ttftP95Ms: 1200,
    inputTokensP50: 1000,
  },
  comparison: {
    baselineRatio: 0.5,
    weekRatio: 0.625,
    slowdownPercent: 50,
    status: "slower",
  },
  signals: {
    current: { rateLimited: 0, upstreamUnavailable: 0, streamInterrupted: 0 },
    baseline: { rateLimited: 0, upstreamUnavailable: 0, streamInterrupted: 0 },
  },
};

const thirdPartyCohort: RequestHealthThroughputCohort = {
  ...officialCohort,
  scope: {
    appType: "codex",
    providerId: "example-gateway",
    providerName: "Example Gateway",
    model: "model-b",
    openAiOfficial: false,
  },
  current: {
    ...officialCohort.current,
    outputTokensPerSecondP50: 16,
    ttftP50Ms: 840,
    inputTokensP50: 1000,
  },
  comparison: {
    baselineRatio: 0.4,
    weekRatio: 0.5,
    slowdownPercent: 60,
    status: "slower",
  },
  signals: {
    current: { rateLimited: 0, upstreamUnavailable: 0, streamInterrupted: 0 },
    baseline: { rateLimited: 0, upstreamUnavailable: 0, streamInterrupted: 0 },
  },
};

function metrics(
  ...cohorts: RequestHealthThroughputCohort[]
): RequestHealthThroughputMetrics {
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
      current: { scannedRows: 100, sampleCapped: false },
      baseline: { scannedRows: 4096, sampleCapped: true },
      week: { scannedRows: 4096, sampleCapped: true },
    },
    cohorts,
  };
}

function overviewWithThroughput(
  ...cohorts: RequestHealthThroughputCohort[]
): RequestHealthOverview {
  return {
    capturedAt,
    throughput: metrics(...cohorts),
    requestLog: { loggingEnabled: true, metrics: null },
    retries: null,
    lifecycle: {
      history: null,
      recovery: {
        owner: "rust",
        enabled: false,
        restartAttempts: null,
        windowMinutes: 30,
      },
    },
  };
}

const operationalStatus: RequestHealthOpenAIStatus = {
  checkedAt: capturedAt,
  sourceAvailable: true,
  codexApi: "operational",
  responses: "operational",
  incidentHistoryCheckedAt: capturedAt,
  incidentHistoryAvailable: true,
  incidents: [],
};

const matchingDiagnostic: RequestHealthDiagnostic = {
  generatedAt: "2026-12-06T02:59:30Z",
  traceId: "example-trace",
  sessionId: "example-session",
  appType: "codex",
  providerId: "codex-official",
  providerName: "Codex Official",
  model: "model-a",
  endpoint: "/v1/responses",
  clientRequestBytes: 420_000,
  originalBytes: 420_000,
  optimizedBytes: 420_000,
  bytesRemoved: 0,
  thresholdBytes: 393_216,
  thresholdExceeded: true,
  estimatedInputTokens: 105_000,
  maxInputTokens: 200_000,
  tokenLimitExceeded: false,
  blocked: false,
  itemCount: 1,
  largestItemBytes: 420_000,
  largestItemCategory: "message",
  mediaBytes: 0,
  mediaItems: 0,
  mediaDominated: false,
  dominantCategory: "message",
  recommendedAction: "",
  optimizationMode: "safe",
  optimizationApplied: false,
  compactionRequest: false,
  compactionRecommended: false,
  sessionClientProvided: true,
  findings: [
    {
      code: "responses_field_type",
      severity: "warning",
      count: 1,
      detail: "Unexpected field type",
    },
  ],
  breakdown: [],
};

const diagnosticSnapshot: RequestHealthSnapshot = {
  config: {
    enabled: true,
    optimizationMode: "safe",
    largeRequestThresholdBytes: 393_216,
    maxCodexInputTokens: 200_000,
    reviewTimeoutSeconds: 60,
    reviewMode: "first_large_request",
    summarizeAndRestartEnabled: true,
    windowsNotificationsEnabled: true,
    windowsNotificationSnoozeHours: 4,
    windowsNotificationsSnoozedUntilMs: null,
  },
  diagnostics: [
    matchingDiagnostic,
    { ...matchingDiagnostic, providerId: "another-route" },
    { ...matchingDiagnostic, model: "another-model" },
    { ...matchingDiagnostic, appType: "claude" },
    { ...matchingDiagnostic, generatedAt: "2026-12-06T02:58:59Z" },
    { ...matchingDiagnostic, generatedAt: "2026-12-06T03:00:01Z" },
  ],
};

type ThroughputProps = ComponentProps<typeof CockpitThroughput>;

function throughput(props?: Partial<ThroughputProps>) {
  return (
    <CockpitThroughput
      metrics={metrics(officialCohort)}
      capturedAt={capturedAt}
      overviewFresh
      observationsFresh
      {...props}
    />
  );
}

function renderThroughput(props?: Partial<ThroughputProps>) {
  return render(throughput(props));
}

type DashboardProps = ComponentProps<typeof CockpitDashboard>;

function dashboard(props?: Partial<DashboardProps>) {
  return (
    <CockpitDashboard
      overviewRefreshing={false}
      overviewFailed={false}
      observationsRefreshing={false}
      observationsFailed={false}
      {...props}
    />
  );
}

function renderDashboard(props?: Partial<DashboardProps>) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(dashboard(props), {
    wrapper: ({ children }: PropsWithChildren) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    ),
  });
}

beforeEach(() => {
  vi.mocked(proxyApi.getRequestHealthOpenAIStatus)
    .mockReset()
    .mockResolvedValue(operationalStatus);
  vi.mocked(useSuspiciousInstructionActivity).mockReset().mockReturnValue([]);
});

afterEach(() => vi.restoreAllMocks());

function withSignals(
  cohort: RequestHealthThroughputCohort,
  current: Partial<RequestHealthThroughputSignals>,
  baseline: Partial<RequestHealthThroughputSignals> = {},
): RequestHealthThroughputCohort {
  const empty: RequestHealthThroughputSignals = {
    rateLimited: 0,
    upstreamUnavailable: 0,
    streamInterrupted: 0,
  };
  return {
    ...cohort,
    signals: {
      current: { ...empty, ...current },
      baseline: { ...empty, ...baseline },
    },
  };
}

describe("CockpitThroughput", () => {
  it("exposes the agent scope filter and reports the selected scope", async () => {
    const onAgentScopeChange = vi.fn();
    renderThroughput({ agentScope: "main", onAgentScopeChange });
    const scope = screen.getByRole("group", {
      name: "cockpitDashboard.agentActivity.scope",
    });

    expect(
      within(scope).getByRole("button", {
        name: "cockpitDashboard.agentActivity.scopeAll",
      }),
    ).toHaveAttribute("aria-pressed", "false");
    expect(
      within(scope).getByRole("button", {
        name: "cockpitDashboard.agentActivity.scopeMain",
      }),
    ).toHaveAttribute("aria-pressed", "true");

    await userEvent.setup().click(
      within(scope).getByRole("button", {
        name: "cockpitDashboard.agentActivity.scopeSubAgent",
      }),
    );
    expect(onAgentScopeChange).toHaveBeenCalledWith("subagent");
  });

  it("shows measured output rates and sample counts next to both baselines", () => {
    renderThroughput({ metrics: metrics(thirdPartyCohort) });
    const chart = within(
      screen.getByRole("region", { name: "requestHealthThroughput.title" }),
    );

    expect(
      chart.getByText("requestHealthThroughput.currentMinute"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.baseline 24"),
    ).toBeVisible();
    expect(chart.getByText("requestHealthThroughput.week 7")).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.tokensPerSecond 16"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.tokensPerSecond 40"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.tokensPerSecond 32"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.highestRate"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.tokensPerSecond 28"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.tokensPerSecond 55"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.tokensPerSecond 60"),
    ).toBeVisible();
    expect(chart.getByText("12")).toBeVisible();
    expect(chart.getByText("30")).toBeVisible();
    expect(chart.getByText("150")).toBeVisible();
    expect(
      screen.getByText(/requestHealthThroughput\.capped.*4,?096/),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.outputHint"),
    ).toBeVisible();
    expect(
      screen.queryByText("requestHealthThroughput.firstEventHint"),
    ).toBeNull();
  });

  it("offers the one-hour window when the default minute has no samples", async () => {
    const onThroughputMinutesChange = vi.fn();
    const { rerender } = renderThroughput({
      metrics: metrics(),
      onThroughputMinutesChange,
    });
    const window = within(
      screen.getByRole("group", {
        name: "requestHealthThroughput.currentWindow",
      }),
    );
    const minute = window.getByRole("button", {
      name: "requestHealthThroughput.currentMinute",
    });
    const hour = window.getByRole("button", {
      name: "requestHealthThroughput.currentHour",
    });
    expect(minute).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByText("requestHealthThroughput.noSamples")).toBeVisible();

    await userEvent.setup().click(hour);
    expect(onThroughputMinutesChange).toHaveBeenCalledWith(60);
    rerender(
      throughput({
        metrics: { ...metrics(officialCohort), currentMinutes: 60 },
        throughputMinutes: 60,
        onThroughputMinutesChange,
      }),
    );
    expect(hour).toHaveAttribute("aria-pressed", "true");
    expect(minute).toHaveAttribute("aria-pressed", "false");
    const chart = within(
      screen.getByRole("region", { name: "requestHealthThroughput.title" }),
    );
    expect(
      chart.getByText("requestHealthThroughput.currentHour"),
    ).toBeVisible();
    expect(
      chart.getByText("requestHealthThroughput.baseline 24"),
    ).toBeVisible();
    expect(chart.getByText("requestHealthThroughput.week 7")).toBeVisible();
  });

  it("makes the comparison containing the weekly baseline reachable by keyboard", async () => {
    renderThroughput({ metrics: metrics(thirdPartyCohort) });
    const comparison = screen.getByRole("region", {
      name: "requestHealthThroughput.title",
    });
    const user = userEvent.setup();
    await user.tab();
    await user.tab();
    expect(comparison).toHaveFocus();
    expect(
      within(comparison).getByRole("rowheader", {
        name: "requestHealthThroughput.week 7",
      }),
    ).toBeVisible();
    const details = screen.getByText(
      "requestHealthThroughput.measurementDetails",
    );
    await user.click(details);
    expect(
      screen.getByText("requestHealthThroughput.medianFirstEvent"),
    ).toBeVisible();
  });

  it("focuses the timeline and scopes its rows to matching slowdown findings", async () => {
    vi.spyOn(Date, "now").mockReturnValue(Date.parse(capturedAt) + 1000);
    const otherRequests = diagnosticSnapshot.diagnostics
      .slice(1)
      .map((entry, index) => ({
        ...entry,
        providerName: `Excluded request ${index + 1}`,
        traceId: `excluded-trace-${index + 1}`,
      }));
    const matchingAtWindowStart = {
      ...matchingDiagnostic,
      generatedAt: "2026-12-06T02:59:00Z",
      providerName: "At start of window",
      traceId: "start-of-window",
      thresholdExceeded: false,
    };
    const unrelatedFinding = {
      ...matchingDiagnostic,
      providerName: "Unrelated warning",
      traceId: "unrelated-warning",
      thresholdExceeded: false,
      findings: [
        {
          code: "responses_unverified_extension",
          severity: "warning",
          count: 1,
          detail: "Unverified extension",
        },
      ],
    };
    renderDashboard({
      overview: overviewWithThroughput(officialCohort),
      snapshot: {
        ...diagnosticSnapshot,
        diagnostics: [
          matchingDiagnostic,
          matchingAtWindowStart,
          unrelatedFinding,
          ...otherRequests,
        ],
      },
    });

    const inspect = screen.getByRole("button", {
      name: "requestHealthThroughput.inspectFindings",
    });
    const heading = screen.getByRole("heading", {
      name: "settings.requestHealth.timeline",
    });
    const timeline = within(heading.closest("section")!);
    expect(inspect).toHaveAttribute(
      "aria-controls",
      heading.closest("section")?.id,
    );
    expect(
      timeline.getAllByRole("button", { name: /Excluded request/ }),
    ).toHaveLength(5);

    const user = userEvent.setup();
    inspect.focus();
    await user.keyboard("{Enter}");
    expect(heading).toHaveFocus();
    expect(
      timeline.getByRole("button", { name: /Codex Official/ }),
    ).toBeVisible();
    const startOfWindow = timeline.getByRole("button", {
      name: /At start of window/,
    });
    expect(startOfWindow).toBeVisible();
    expect(
      timeline.queryByRole("button", {
        name: /Excluded request|Unrelated warning/,
      }),
    ).toBeNull();
    await user.click(startOfWindow);
    expect(timeline.getByText("start-of-window")).toBeVisible();

    const search = timeline.getByRole("searchbox");
    await user.type(search, "start-of-window");
    expect(
      timeline.queryByRole("button", { name: /Codex Official/ }),
    ).toBeNull();
    expect(
      timeline.getByRole("button", { name: /At start of window/ }),
    ).toBeVisible();

    await user.click(
      timeline.getByRole("button", {
        name: "cockpitDashboard.clearFindingScope",
      }),
    );
    expect(heading).toHaveFocus();
    expect(
      timeline.getAllByRole("button", { name: /Excluded request/ }),
    ).toHaveLength(5);
    expect(
      timeline.getByRole("button", { name: /Unrelated warning/ }),
    ).toBeVisible();
  });

  it("does not offer finding triage from an aged overview capture", () => {
    vi.spyOn(Date, "now").mockReturnValue(Date.parse(capturedAt) + 120_000);
    renderDashboard({
      overview: overviewWithThroughput(officialCohort),
      snapshot: diagnosticSnapshot,
    });

    expect(screen.getByText("cockpitDashboard.stale")).toBeVisible();
    expect(
      screen.queryByRole("button", {
        name: "requestHealthThroughput.inspectFindings",
      }),
    ).toBeNull();
  });

  it("distinguishes unavailable metrics from an empty or insufficient sample", () => {
    const { rerender } = renderThroughput({ metrics: null });
    expect(
      screen.getByText("requestHealthThroughput.unavailable"),
    ).toBeVisible();

    rerender(throughput({ metrics: metrics() }));
    expect(screen.getByText("requestHealthThroughput.noSamples")).toBeVisible();

    rerender(
      throughput({
        metrics: metrics({
          ...officialCohort,
          current: { ...officialCohort.current, sampleCount: 4 },
          comparison: {
            baselineRatio: null,
            weekRatio: null,
            slowdownPercent: null,
            status: "insufficient_data",
          },
        }),
      }),
    );
    expect(
      screen.getByText("requestHealthThroughput.insufficient 10"),
    ).toBeVisible();

    rerender(
      throughput({
        metrics: metrics({
          ...officialCohort,
          current: {
            ...officialCohort.current,
            outputTokensPerSecondP50: 39,
          },
          comparison: {
            baselineRatio: 0.975,
            weekRatio: 1.21875,
            slowdownPercent: 2.5,
            status: "within_baseline",
          },
        }),
      }),
    );
    expect(screen.getByText(/requestHealthThroughput\.within/)).toBeVisible();
  });

  it("starts with the largest slowdown and preserves a manually selected cohort on refresh", async () => {
    const { rerender } = renderThroughput({
      metrics: metrics(officialCohort, thirdPartyCohort),
    });
    const picker = screen.getByRole("combobox", {
      name: "requestHealthThroughput.cohort",
    });
    const slowest = within(picker).getByRole("option", {
      name: /Example Gateway/,
    });
    expect(picker).toHaveValue(slowest.getAttribute("value"));
    const option = within(picker).getByRole("option", {
      name: /Codex Official/,
    });
    await userEvent.setup().selectOptions(picker, option);

    expect(
      screen.getByText("requestHealthThroughput.tokensPerSecond 20"),
    ).toBeVisible();
    rerender(
      throughput({
        metrics: metrics({ ...thirdPartyCohort }, { ...officialCohort }),
      }),
    );
    expect(picker).toHaveValue(option.getAttribute("value"));
  });

  it("shows local slowdown findings only while request observations are fresh", () => {
    const { rerender } = renderThroughput({ snapshot: diagnosticSnapshot });

    expect(
      screen.getByText("requestHealthThroughput.firstEventHint"),
    ).toBeVisible();
    expect(screen.getByText("requestHealthThroughput.inputHint")).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.payloadHint 1"),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.schemaHint 1"),
    ).toBeVisible();

    rerender(
      throughput({ snapshot: diagnosticSnapshot, observationsFresh: false }),
    );
    expect(
      screen.queryByText(/requestHealthThroughput\.payloadHint/),
    ).toBeNull();
    expect(
      screen.queryByText(/requestHealthThroughput\.schemaHint/),
    ).toBeNull();
    expect(
      screen.getByText("requestHealthThroughput.firstEventHint"),
    ).toBeVisible();
  });

  it.each(["localQueue", "protocolMismatch"] as const)(
    "identifies %s separately from provider rate limits",
    (signal) => {
      renderThroughput({
        metrics: metrics(withSignals(officialCohort, { [signal]: 5 })),
      });
      const status = screen.getByRole("status");
      expect(status).toHaveTextContent(`requestHealthThroughput.${signal}Cause`);
      expect(status).toHaveTextContent(`requestHealthThroughput.${signal}Hint 5`);
      expect(status).not.toHaveTextContent("requestHealthThroughput.rateLimitCause");
    },
  );

  it("shows a rate-limit cause with current and baseline response counts", () => {
    renderThroughput({
      metrics: metrics(
        withSignals(officialCohort, { rateLimited: 7 }, { rateLimited: 2 }),
      ),
    });

    const status = screen.getByRole("status");
    expect(status).toHaveTextContent("requestHealthThroughput.rateLimitCause");
    expect(status).toHaveClass("border-amber-500/30");
    expect(
      screen.getByText("requestHealthThroughput.rateLimitHint 7"),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.signalCounts 7 0 0"),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.signalBaseline 24 2 0 0"),
    ).toBeVisible();
  });

  it("prefers an upstream outage over interrupted streams when both are logged", () => {
    renderThroughput({
      metrics: metrics(
        withSignals(officialCohort, {
          upstreamUnavailable: 4,
          streamInterrupted: 2,
        }),
      ),
    });

    const status = screen.getByRole("status");
    expect(status).toHaveTextContent("requestHealthThroughput.upstreamCause");
    expect(status).toHaveClass("border-red-500/25");
    expect(
      screen.getByText("requestHealthThroughput.upstreamHint 4"),
    ).toBeVisible();
    expect(
      screen.queryByText("requestHealthThroughput.streamHint 2"),
    ).toBeNull();
  });

  it("reports interrupted streams when only 424 responses are logged", () => {
    renderThroughput({
      metrics: metrics(withSignals(officialCohort, { streamInterrupted: 3 })),
    });
    expect(screen.getByRole("status")).toHaveTextContent(
      "requestHealthThroughput.streamCause",
    );
    expect(
      screen.getByText("requestHealthThroughput.streamHint 3"),
    ).toBeVisible();
  });

  it("uses the delayed-start hint when a slowdown has no error responses", () => {
    renderThroughput({ metrics: metrics(officialCohort) });
    expect(screen.getByRole("status")).toHaveTextContent(
      "requestHealthThroughput.delayedCause",
    );
    expect(
      screen.getByText("requestHealthThroughput.delayedHint"),
    ).toBeVisible();
  });

  it("uses the unknown hint when first event is stable and no errors were logged", () => {
    renderThroughput({
      metrics: metrics({
        ...officialCohort,
        current: { ...officialCohort.current, ttftP50Ms: 800 },
      }),
    });
    expect(screen.getByRole("status")).toHaveTextContent(
      "requestHealthThroughput.unknownCause",
    );
    expect(
      screen.getByText("requestHealthThroughput.unknownHint"),
    ).toBeVisible();
  });

  it("does not show a cause badge for a healthy cohort or a stale overview", () => {
    const healthy = {
      ...officialCohort,
      comparison: {
        ...officialCohort.comparison,
        status: "within_baseline" as const,
      },
    };
    const { rerender } = renderThroughput({
      metrics: metrics(withSignals(healthy, { rateLimited: 3 })),
    });
    expect(screen.queryByRole("status")).toBeNull();

    rerender(
      throughput({
        metrics: metrics(withSignals(officialCohort, { rateLimited: 3 })),
        overviewFresh: false,
      }),
    );
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("shows a tripwire badge only for hits on the selected cohort", () => {
    vi.mocked(useSuspiciousInstructionActivity).mockReturnValue([
      {
        timestamp: capturedAt,
        providerId: "codex-official",
        model: "model-a",
        flags: 5,
      },
      {
        timestamp: capturedAt,
        providerId: "another-provider",
        model: "model-a",
        flags: 1,
      },
    ]);
    renderThroughput({
      metrics: metrics({
        ...officialCohort,
        comparison: {
          ...officialCohort.comparison,
          status: "within_baseline" as const,
        },
      }),
    });

    const status = screen.getByRole("status");
    expect(status).toHaveClass("border-red-500/25");
    expect(status).toHaveTextContent(
      "requestHealthThroughput.instructionTripwireTitle",
    );
    expect(
      screen.getByText(/requestHealthThroughput\.instructionTripwireHint.*1/),
    ).toBeVisible();
    expect(
      screen.getByText(
        /requestHealthThroughput\.instructionTripwireCategories/,
      ),
    ).toBeVisible();
  });
});

describe("CockpitDashboard OpenAI status", () => {
  it("automatically loads public status in its full-width compatibility card without a local overview", async () => {
    renderDashboard({ overviewFailed: true });

    const cards = within(
      screen.getByRole("region", { name: "cockpitDashboard.cards" }),
    );
    const compatibilityCard = cards
      .getByRole("button", {
        name: "cockpitDashboard.moveCard cockpitDashboard.sections.compatibility",
      })
      .closest<HTMLElement>('[role="listitem"]')!;
    expect(compatibilityCard).toHaveClass("col-span-full");
    const status = within(compatibilityCard);
    expect(
      status.getByRole("heading", {
        name: "requestHealthThroughput.publicTitle",
      }),
    ).toBeVisible();
    expect(
      status.getByRole("button", {
        name: "cockpitDashboard.moveCard cockpitDashboard.sections.compatibility",
      }),
    ).toBeVisible();
    await waitFor(() =>
      expect(proxyApi.getRequestHealthOpenAIStatus).toHaveBeenCalledOnce(),
    );
  });

  it("labels incident overlap only when a fresh overview has an official cohort", async () => {
    const now = vi
      .spyOn(Date, "now")
      .mockReturnValue(Date.parse(capturedAt) + 1000);
    vi.mocked(proxyApi.getRequestHealthOpenAIStatus).mockResolvedValue({
      ...operationalStatus,
      incidents: [
        {
          id: "officialSample",
          title: "Codex report during the observed hour",
          status: "resolved",
          reportedAt: "2026-12-06T02:10:00Z",
          resolvedAt: "2026-12-06T02:15:00Z",
        },
      ],
    });
    const freshOverview = overviewWithThroughput(
      officialCohort,
      thirdPartyCohort,
    );
    const { rerender } = renderDashboard({ overview: freshOverview });

    const overlap = /requestHealthThroughput\.incidentOverlap/;
    expect(await screen.findByText(overlap)).toHaveTextContent(
      "requestHealthThroughput.baseline 24",
    );
    expect(screen.getByText(overlap)).not.toHaveTextContent(
      "requestHealthThroughput.currentMinute",
    );

    rerender(
      dashboard({
        overview: {
          ...freshOverview,
          throughput: {
            ...metrics(officialCohort, thirdPartyCohort),
            currentMinutes: 60,
          },
        },
      }),
    );
    expect(screen.getByText(overlap)).toHaveTextContent(
      "requestHealthThroughput.currentHour",
    );

    rerender(dashboard({ overview: overviewWithThroughput(thirdPartyCohort) }));
    expect(screen.queryByText(overlap)).toBeNull();
    expect(
      screen.getByText("Codex report during the observed hour"),
    ).toBeVisible();

    now.mockReturnValue(Date.parse(capturedAt) + 120_000);
    rerender(dashboard({ overview: freshOverview }));
    expect(screen.queryByText(overlap)).toBeNull();
    expect(
      screen.getByText("Codex report during the observed hour"),
    ).toBeVisible();
  });
});
