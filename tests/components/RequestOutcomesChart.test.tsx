import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { RequestOutcomesChart } from "@/components/cockpit/RequestOutcomesChart";
import type { RequestHealthOverview } from "@/types/proxy";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    i18n: { resolvedLanguage: "en" },
    t: (key: string, options?: Record<string, string | number>) =>
      [key, ...Object.values(options ?? {})].join(" "),
  }),
}));

const metrics: NonNullable<RequestHealthOverview["requestLog"]["metrics"]> = {
  windowHours: 24,
  scanLimit: 4096,
  sampleCapped: true,
  logged: 100,
  failed: 10,
  rateLimited: 2,
  serverErrors: 3,
  latencyP95Ms: null,
  firstTokenP95Ms: null,
  recentFailures: [],
};

describe("RequestOutcomesChart", () => {
  it("uses aggregate outcomes for the failure rate and class counts", async () => {
    const user = userEvent.setup();
    const onOpenRequests = vi.fn();
    render(
      <RequestOutcomesChart
        requestLog={{ loggingEnabled: false, metrics }}
        onOpenRequests={onOpenRequests}
        requestDetailsId="failed-request-details"
      />,
    );

    const chart = within(
      screen.getByRole("region", {
        name: "cockpitDashboard.requestOutcomes",
      }),
    );
    const outcomes = [
      ["cockpitDashboard.failureRate", "10%"],
      ["cockpitDashboard.logged", "100"],
      ["cockpitDashboard.succeededRequests", "90"],
      ["cockpitDashboard.failed", "10"],
      ["cockpitDashboard.rateLimited", "2"],
      ["cockpitDashboard.serverErrors", "3"],
      ["cockpitDashboard.otherFailures", "5"],
    ];
    for (const [label, value] of outcomes) {
      const description = chart.getByText(label, { selector: "dt" });
      expect(description.nextElementSibling).toHaveTextContent(
        new RegExp(`^${value}$`),
      );
    }
    expect(
      chart.getByText("cockpitDashboard.proxyCapped 24 4,096"),
    ).toBeVisible();
    expect(chart.getByText("cockpitDashboard.loggingOff")).toBeVisible();
    expect(
      chart.getByText("cockpitDashboard.hourlyVolumeUnavailable"),
    ).toBeVisible();
    expect(chart.queryByRole("figure")).toBeNull();

    const drilldown = chart.getByRole("button", {
      name: "cockpitDashboard.viewFailedRequests",
    });
    expect(drilldown).toHaveAttribute(
      "aria-controls",
      "failed-request-details",
    );
    await user.click(drilldown);
    expect(onOpenRequests).toHaveBeenCalledOnce();
  });

  it("plots recorded volume oldest to newest and reports the exact latest and peak counts", () => {
    const hourlyLogged = Array.from({ length: 24 }, (_, hour) => {
      if (hour === 4) return 25;
      if (hour === 10) return 60;
      if (hour === 23) return 15;
      return 0;
    });
    render(
      <RequestOutcomesChart
        requestLog={{
          loggingEnabled: false,
          metrics: { ...metrics, hourlyLogged },
        }}
        onOpenRequests={vi.fn()}
      />,
    );

    const figure = screen.getByRole("figure", {
      name: "cockpitDashboard.hourlyVolume",
    });
    const chart = within(figure);
    expect(
      chart.getByText("cockpitDashboard.lastHour").nextElementSibling,
    ).toHaveTextContent(/^15$/);
    expect(
      chart.getByText("cockpitDashboard.peakHour").nextElementSibling,
    ).toHaveTextContent(/^60$/);
    const bars = figure.querySelectorAll("span[style]");
    expect(bars).toHaveLength(24);
    expect(bars[0]).toHaveStyle({ height: "0%" });
    expect(bars[10]).toHaveStyle({ height: "100%" });
    expect(bars[23]).toHaveStyle({ height: "25%" });
    expect(
      screen.getByText("cockpitDashboard.proxyCapped 24 4,096"),
    ).toBeVisible();
    expect(screen.getByText("cockpitDashboard.loggingOff")).toBeVisible();
  });

  it("distinguishes empty logs from an unavailable snapshot", () => {
    const onOpenRequests = vi.fn();
    const { rerender } = render(
      <RequestOutcomesChart onOpenRequests={onOpenRequests} />,
    );
    expect(
      screen.getByText("cockpitDashboard.metricUnavailable"),
    ).toBeVisible();

    rerender(
      <RequestOutcomesChart
        requestLog={{
          loggingEnabled: true,
          metrics: {
            ...metrics,
            logged: 0,
            failed: 0,
            rateLimited: 0,
            serverErrors: 0,
            sampleCapped: false,
            hourlyLogged: Array.from({ length: 24 }, () => 0),
          },
        }}
        onOpenRequests={onOpenRequests}
      />,
    );
    expect(screen.getByText("cockpitDashboard.noRequests")).toBeVisible();
    const figure = within(
      screen.getByRole("figure", { name: "cockpitDashboard.hourlyVolume" }),
    );
    expect(
      figure.getByText("cockpitDashboard.lastHour").nextElementSibling,
    ).toHaveTextContent(/^0$/);
    expect(
      figure.getByText("cockpitDashboard.peakHour").nextElementSibling,
    ).toHaveTextContent(/^0$/);
    expect(screen.queryByText("cockpitDashboard.failureRate")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
  });
});
