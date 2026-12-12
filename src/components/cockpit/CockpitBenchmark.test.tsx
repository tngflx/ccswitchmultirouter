import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CockpitBenchmark } from "./CockpitBenchmark";
import { readBenchmarkReport } from "./cockpitBenchmarkReport";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    i18n: { language: "en" },
    t: (key: string, values?: { effort?: string }) =>
      values?.effort ? `${key} ${values.effort}` : key,
  }),
}));

const noSamples = { samples: 0, p50: null, p95: null };

function sampleReport() {
  const medium = {
    provider: "example-provider",
    model: "example-model",
    protocol: "responses",
    serviceTier: "standard",
    delegationMode: "disabled",
    requestedEffort: "medium",
    upstreamEfforts: [{ effort: "medium", attempts: 2 }],
    tasks: 2,
    attempts: 2,
    quality: {
      scoredTasks: 2,
      rubricScores: 0,
      meanScore: null,
      passed: 1,
      passRate: 0.5,
    },
    cost: {
      pricedTasks: 2,
      meanUsdPerTask: 0.005,
      perPassUsd: 0.01,
      meanChangePct: 0,
    },
    latencyMs: { samples: 2, p50: 1200, p95: 1300 },
    firstVisibleTokenMs: { samples: 2, p50: 300, p95: 400 },
    visibleTokensPerSecond: { samples: 2, p50: 50, p95: 55 },
    delegation: { tasksWithChildren: 0, childAttempts: 0, retryAttempts: 0 },
  };
  return {
    schemaVersion: 1,
    cohort: "Catalog pilot",
    costSource: "estimated",
    baselineEffort: "medium",
    matchedTasks: 2,
    cohorts: [
      medium,
      {
        ...medium,
        requestedEffort: "high",
        upstreamEfforts: [{ effort: "high", attempts: 2 }],
        quality: {
          scoredTasks: 2,
          rubricScores: 2,
          meanScore: 0.95,
          passed: 2,
          passRate: 1,
        },
        cost: {
          pricedTasks: 2,
          meanUsdPerTask: 0.015,
          perPassUsd: 0.015,
          meanChangePct: 200,
        },
        visibleTokensPerSecond: { samples: 2, p50: 60, p95: 65 },
      },
    ],
  };
}

function upload(source: string) {
  const file = new File([source], "report.json", { type: "application/json" });
  Object.defineProperty(file, "text", { value: async () => source });
  fireEvent.change(screen.getByLabelText("cockpitBenchmark.reportFile"), {
    target: { files: [file] },
  });
}

afterEach(() => {
  localStorage.removeItem("cockpit-scored-effort-report");
});

describe("CockpitBenchmark", () => {
  it("selects the cheapest passing effort and responds to quality and speed targets", async () => {
    render(<CockpitBenchmark />);
    upload(JSON.stringify(sampleReport()));

    expect(
      await screen.findByText("cockpitBenchmark.lowestCost medium"),
    ).toBeVisible();
    expect(
      screen.getByRole("table", { name: "cockpitBenchmark.comparison" }),
    ).toBeVisible();
    fireEvent.change(screen.getByLabelText("cockpitBenchmark.minPassRate"), {
      target: { value: "90" },
    });
    expect(screen.getByText("cockpitBenchmark.lowestCost high")).toBeVisible();
    fireEvent.change(screen.getByLabelText("cockpitBenchmark.minSpeed"), {
      target: { value: "70" },
    });
    expect(screen.getByText("cockpitBenchmark.noMatch")).toBeVisible();
    fireEvent.change(screen.getByLabelText("cockpitBenchmark.minPassRate"), {
      target: { value: "150" },
    });
    expect(screen.getByText("cockpitBenchmark.invalidTargets")).toBeVisible();
  });

  it("keeps the prior report after invalid input and restores it until cleared", async () => {
    const view = render(<CockpitBenchmark />);
    upload(JSON.stringify(sampleReport()));
    expect(
      await screen.findByRole("heading", { name: "Catalog pilot" }),
    ).toBeVisible();
    upload("malformed report");
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "cockpitBenchmark.invalidReport",
    );
    expect(
      screen.getByRole("heading", { name: "Catalog pilot" }),
    ).toBeVisible();

    view.unmount();
    render(<CockpitBenchmark />);
    expect(
      screen.getByRole("heading", { name: "Catalog pilot" }),
    ).toBeVisible();
    fireEvent.click(
      screen.getByRole("button", { name: "cockpitBenchmark.clear" }),
    );
    expect(screen.getByText("cockpitBenchmark.empty")).toBeVisible();
    expect(localStorage.getItem("cockpit-scored-effort-report")).toBeNull();
  });

  it("does not recommend a row with unknown speed against a speed target", async () => {
    const report = sampleReport();
    render(<CockpitBenchmark />);
    upload(
      JSON.stringify({
        ...report,
        cohorts: [
          report.cohorts[0],
          { ...report.cohorts[1], visibleTokensPerSecond: noSamples },
        ],
      }),
    );
    expect(
      await screen.findByText("cockpitBenchmark.lowestCost medium"),
    ).toBeVisible();
    fireEvent.change(screen.getByLabelText("cockpitBenchmark.minPassRate"), {
      target: { value: "90" },
    });
    expect(screen.getByText("cockpitBenchmark.noMatch")).toBeVisible();
  });

  it("rejects mixed cohorts and cost claims with partial price coverage", () => {
    const report = sampleReport();
    const [medium, high] = report.cohorts;
    expect(
      readBenchmarkReport(
        JSON.stringify({
          ...report,
          cohorts: [medium, { ...high, model: "different-model" }],
        }),
      ),
    ).toBeNull();
    expect(
      readBenchmarkReport(
        JSON.stringify({
          ...report,
          cohorts: [
            medium,
            { ...high, cost: { ...high.cost, pricedTasks: 1 } },
          ],
        }),
      ),
    ).toBeNull();
  });

  it("accepts measured visible speed when first-visible timing is unavailable", async () => {
    const report = sampleReport();
    const [medium, high] = report.cohorts;
    render(<CockpitBenchmark />);
    upload(
      JSON.stringify({
        ...report,
        cohorts: [medium, { ...high, firstVisibleTokenMs: noSamples }],
      }),
    );

    expect(await screen.findByRole("row", { name: /high.*60/ })).toBeVisible();
    expect(screen.queryByRole("alert")).toBeNull();
  });
});
