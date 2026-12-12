import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import en from "@/i18n/locales/en.json";
import { usageApi } from "@/lib/api/usage";
import type { CockpitEffortReport } from "@/types/proxy";
import { CockpitReasoningEffort } from "./CockpitReasoningEffort";

vi.mock("@/lib/api/usage", () => ({
  usageApi: { getCockpitReasoningEffort: vi.fn() },
}));

vi.mock("./CockpitBenchmark", () => ({
  CockpitBenchmark: () => <div>Scored trial report</div>,
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    i18n: { resolvedLanguage: "en-US" },
    t: (key: string, values?: Record<string, string>) => {
      const [section, name] = key.split(".");
      const entries = en[section as keyof typeof en] as Record<string, string>;
      return (entries?.[name] ?? key).replace(
        /\{\{(\w+)\}\}/g,
        (_, field: string) => values?.[field] ?? "",
      );
    },
  }),
}));

const getEffortReport = vi.mocked(usageApi.getCockpitReasoningEffort);

const sample: CockpitEffortReport = {
  windowHours: 24,
  sampleCapped: true,
  sampledRequests: 6,
  cohorts: [
    {
      providerId: "example-provider",
      providerName: "Example Provider",
      protocol: "responses",
      serviceTier: "fast",
      model: "example-model",
      rows: [
        {
          requestedEffort: "ultra",
          forwardedEffort: "max",
          isSubagent: false,
          requests: 4,
          successfulRequests: 3,
          pricedRequests: 3,
          meanCostUsd: null,
          p95LatencyMs: 1500,
          p95FirstVisibleMs: 500,
          firstVisibleSamples: 3,
          medianVisibleTokensPerSecond: 25.5,
          visibleSpeedSamples: 2,
          medianReasoningTokens: 0,
          reasoningTokenSamples: 1,
        },
        {
          requestedEffort: "high",
          forwardedEffort: null,
          isSubagent: true,
          requests: 1,
          successfulRequests: 0,
          pricedRequests: 1,
          meanCostUsd: 0,
          p95LatencyMs: 230,
          p95FirstVisibleMs: null,
          firstVisibleSamples: 0,
          medianVisibleTokensPerSecond: null,
          visibleSpeedSamples: 0,
          medianReasoningTokens: null,
          reasoningTokenSamples: 0,
        },
      ],
    },
    {
      providerId: "other-provider",
      providerName: null,
      protocol: "chat",
      serviceTier: null,
      model: "other-model",
      rows: [
        {
          requestedEffort: "medium",
          forwardedEffort: "medium",
          isSubagent: false,
          requests: 1,
          successfulRequests: 1,
          pricedRequests: 1,
          meanCostUsd: 0.01,
          p95LatencyMs: 100,
          p95FirstVisibleMs: null,
          firstVisibleSamples: 0,
          medianVisibleTokensPerSecond: null,
          visibleSpeedSamples: 0,
          medianReasoningTokens: null,
          reasoningTokenSamples: 0,
        },
      ],
    },
  ],
};

function renderEffort() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: Infinity } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <CockpitReasoningEffort />
    </QueryClientProvider>,
  );
}

describe("CockpitReasoningEffort", () => {
  beforeEach(() => {
    getEffortReport.mockReset();
  });

  it("shows covered metrics with the exact requested and forwarded efforts", async () => {
    getEffortReport.mockResolvedValue(sample);
    renderEffort();

    expect(screen.getByRole("status")).toHaveTextContent("Loading");
    const table = await screen.findByRole("table", {
      name: "Example Provider · example-model · Responses · fast",
    });
    expect(
      screen.getByText(/Scan limited to recent records/),
    ).toHaveTextContent("6");
    expect(
      within(table).getByRole("columnheader", { name: "Successful requests" }),
    ).toBeVisible();
    expect(screen.getByText(/task pass rates/)).toBeVisible();
    const main = within(table).getByRole("row", { name: /ultra → max/ });
    expect(within(main).getByText("75%")).toBeVisible();
    expect(within(main).getByText("3 / 4 priced")).toBeVisible();
    expect(within(main).getByLabelText("Unavailable")).toBeVisible();
    expect(within(main).getByText("1,500 ms")).toBeVisible();
    expect(within(main).getByText("500 ms")).toBeVisible();
    expect(within(main).getByText("25.5")).toBeVisible();
    expect(within(main).getByText("1 / 4")).toBeVisible();

    const child = within(table).getByRole("row", {
      name: /high → Unspecified/,
    });
    expect(within(child).getByText("Sub-Agent")).toBeVisible();
    expect(within(child).getByText("$0.00")).toBeVisible();
    expect(within(child).getByText("1 / 1 priced")).toBeVisible();
  });

  it("filters by provider, model and protocol and remembers the selection across tabs", async () => {
    getEffortReport.mockResolvedValue(sample);
    renderEffort();
    const user = userEvent.setup();

    await user.click(
      await screen.findByRole("combobox", {
        name: "Provider, model, and protocol",
      }),
    );
    await user.click(
      screen.getByRole("option", {
        name: "other-provider · other-model · Chat Completions",
      }),
    );
    expect(screen.getByRole("table", { name: /other-model/ })).toBeVisible();
    expect(screen.queryByRole("row", { name: /ultra → max/ })).toBeNull();

    await user.click(screen.getByRole("tab", { name: "Scored trials" }));
    expect(screen.getByRole("tabpanel")).toHaveTextContent(
      "Scored trial report",
    );
    expect(screen.queryByRole("table")).toBeNull();

    await user.click(screen.getByRole("tab", { name: "Live requests" }));
    expect(screen.getByRole("table", { name: /other-model/ })).toBeVisible();
    expect(getEffortReport).toHaveBeenCalledTimes(1);
    expect(getEffortReport).toHaveBeenCalledWith(24);
  });

  it("shows explicit thinking controls alongside named wire effort", async () => {
    const cohort = sample.cohorts[0];
    const row = cohort.rows[0];
    getEffortReport.mockResolvedValue({
      ...sample,
      cohorts: [
        {
          ...cohort,
          protocol: "anthropic",
          rows: [
            {
              ...row,
              forwardedThinking: { mode: "enabled", budgetTokens: 4096 },
            },
            {
              ...row,
              forwardedEffort: null,
              forwardedThinking: { mode: "disabled" },
            },
            { ...row, forwardedEffort: null, forwardedThinking: null },
          ],
        },
      ],
    });
    renderEffort();

    const budget = await screen.findByRole("row", {
      name: /ultra → max.*4,096 token budget/,
    });
    expect(budget).toBeVisible();
    expect(
      screen.getByRole("row", { name: /ultra → Thinking disabled/ }),
    ).toBeVisible();
    expect(
      screen.getByRole("row", { name: /ultra → Unspecified/ }),
    ).toBeVisible();
  });

  it("loads a different time range and reports when no rows have telemetry", async () => {
    getEffortReport.mockResolvedValueOnce(sample).mockResolvedValueOnce({
      windowHours: 168,
      sampledRequests: 0,
      sampleCapped: false,
      cohorts: [],
    });
    renderEffort();
    const user = userEvent.setup();

    await screen.findByRole("table");
    await user.click(screen.getByRole("combobox", { name: "Time range" }));
    await user.click(screen.getByRole("option", { name: "Last 7 days" }));
    expect(
      await screen.findByText(
        /No Codex requests with reasoning-effort telemetry/,
      ),
    ).toBeVisible();
    expect(getEffortReport).toHaveBeenLastCalledWith(168);
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("keeps loaded rows visible when a manual refresh fails", async () => {
    getEffortReport
      .mockResolvedValueOnce(sample)
      .mockRejectedValueOnce(new Error("unavailable"));
    renderEffort();

    await screen.findByRole("table");
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Refresh" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Showing the last loaded",
    );
    expect(screen.getByRole("table")).toBeVisible();
  });
});
