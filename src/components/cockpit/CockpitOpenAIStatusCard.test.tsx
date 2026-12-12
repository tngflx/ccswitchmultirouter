import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { proxyApi } from "@/lib/api/proxy";
import { settingsApi } from "@/lib/api/settings";
import type { RequestHealthOpenAIStatus } from "@/types/proxy";
import { CockpitOpenAIStatusCard } from "./CockpitOpenAIStatusCard";

vi.mock("@/lib/api/proxy", () => ({
  proxyApi: { getRequestHealthOpenAIStatus: vi.fn() },
}));
vi.mock("@/lib/api/settings", () => ({
  settingsApi: { openExternal: vi.fn() },
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    i18n: { resolvedLanguage: "en" },
    t: (key: string, values?: Record<string, string | number>) =>
      [key, ...Object.values(values ?? {})].join(" "),
  }),
}));

const report: RequestHealthOpenAIStatus = {
  checkedAt: "2026-12-07T12:00:00Z",
  sourceAvailable: true,
  codexApi: "operational",
  responses: "degraded",
  incidentHistoryCheckedAt: "2026-12-07T11:59:00Z",
  incidentHistoryAvailable: true,
  incidents: [
    {
      id: "openSample",
      title: "Example Responses API incident",
      reportedAt: "2026-12-07T11:15:00Z",
      resolvedAt: null,
      status: "monitoring",
    },
    {
      id: "resolvedSample",
      title: "Example Codex incident",
      reportedAt: "2026-12-06T10:15:00Z",
      resolvedAt: "2026-12-06T11:00:00Z",
      status: "resolved",
    },
  ],
};

const fetchStatus = vi.mocked(proxyApi.getRequestHealthOpenAIStatus);
const openExternal = vi.mocked(settingsApi.openExternal);

function renderCard() {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <CockpitOpenAIStatusCard
        windows={[
          {
            title: "Last hour",
            startMs: Date.parse("2026-12-07T11:00:00Z"),
            endMs: Date.parse("2026-12-07T12:00:00Z"),
          },
        ]}
      />
    </QueryClientProvider>,
  );
}

describe("Cockpit OpenAI Status", () => {
  beforeEach(() => {
    fetchStatus.mockReset().mockResolvedValue(report);
    openExternal.mockReset().mockResolvedValue(undefined);
  });

  it("shows component status, the published report chart, and overlap on open reports", async () => {
    renderCard();

    expect(screen.getByRole("status")).toHaveTextContent("publicLoading");
    expect(
      await screen.findByText("requestHealthThroughput.statusSummary.degraded"),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.states.operational"),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.states.degraded"),
    ).toBeVisible();

    const chart = screen.getByRole("figure", {
      name: "requestHealthThroughput.incidentActivity",
    });
    expect(within(chart).getAllByRole("listitem")).toHaveLength(7);
    expect(
      within(chart).getByTitle("requestHealthThroughput.incidentDay Dec 7 1"),
    ).toBeVisible();
    expect(
      within(chart).getByTitle("requestHealthThroughput.incidentDay Dec 6 1"),
    ).toBeVisible();
    expect(
      within(chart).getByTitle("requestHealthThroughput.incidentDay Dec 5 0"),
    ).toBeVisible();
    expect(
      screen.getByText("requestHealthThroughput.incidentOverlap Last hour"),
    ).toBeVisible();
    expect(
      screen.getByText(/requestHealthThroughput.incidentChecked/),
    ).toHaveAttribute("datetime", report.incidentHistoryCheckedAt);

    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: report.incidents[0].title }));
    expect(openExternal).toHaveBeenCalledWith(
      "https://status.openai.com/incidents/openSample",
    );
  });

  it("shows available incident history when component status is unavailable", async () => {
    fetchStatus.mockResolvedValue({ ...report, sourceAvailable: false });
    renderCard();

    expect(
      await screen.findByText("requestHealthThroughput.publicUnavailable"),
    ).toBeVisible();
    expect(
      screen.getAllByText("requestHealthThroughput.states.unknown"),
    ).toHaveLength(2);
    expect(
      screen.getByRole("button", { name: report.incidents[0].title }),
    ).toBeVisible();
  });

  it("keeps the official links when history is unavailable", async () => {
    fetchStatus.mockResolvedValue({
      ...report,
      incidentHistoryAvailable: false,
      incidents: [],
    });
    renderCard();
    expect(
      await screen.findByText("requestHealthThroughput.incidentUnavailable"),
    ).toBeVisible();
    expect(screen.queryByRole("figure")).toBeNull();
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", {
        name: "requestHealthThroughput.openStatus",
      }),
    );
    await user.click(
      screen.getByRole("button", {
        name: "requestHealthThroughput.incidentHistory",
      }),
    );
    expect(openExternal.mock.calls).toEqual([
      ["https://status.openai.com/"],
      ["https://status.openai.com/history"],
    ]);
  });

  it("keeps incident overlap within the measured window boundaries", async () => {
    fetchStatus.mockResolvedValue({
      ...report,
      incidents: [
        {
          ...report.incidents[1],
          reportedAt: "2026-12-07T10:15:00Z",
          resolvedAt: "2026-12-07T11:00:00Z",
        },
        { ...report.incidents[0], reportedAt: "2026-12-07T12:00:00Z" },
      ],
    });
    renderCard();
    const incidents = await screen.findByRole("list", {
      name: "requestHealthThroughput.incidentTitle",
    });
    expect(within(incidents).getAllByRole("listitem")).toHaveLength(2);
    expect(
      within(incidents).queryByText(/requestHealthThroughput\.incidentOverlap/),
    ).toBeNull();
  });

  it("can refresh the card and retains the previous check after a failed request", async () => {
    fetchStatus
      .mockResolvedValueOnce(report)
      .mockRejectedValueOnce(new Error("Unavailable"));
    renderCard();
    await screen.findByText("requestHealthThroughput.statusSummary.degraded");

    await userEvent.setup().click(
      screen.getByRole("button", {
        name: "requestHealthThroughput.refreshStatus",
      }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "requestHealthThroughput.statusRefreshFailed",
    );
    expect(fetchStatus).toHaveBeenCalledTimes(2);
    expect(
      screen.getByRole("button", { name: report.incidents[0].title }),
    ).toBeVisible();
  });
});
