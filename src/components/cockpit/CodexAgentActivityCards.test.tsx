import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { CodexAgentActivityStatus } from "@/lib/api/codexAgentActivity";
import type { RequestHealthOverview } from "@/types/proxy";
import { CodexSubAgentActivityCard } from "./CodexAgentActivityCards";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) => key,
    i18n: { language: "en" },
  }),
}));

const activity: CodexAgentActivityStatus = {
  enabled: true,
  hooksConfigured: true,
  windowHours: 24,
  lastHookAt: null,
  agentsStarted: 0,
  agentsWithStop: 0,
  spawnCalls: 0,
  historyForkRequests: 0,
  appBuildRequests: 0,
  sharedCleanupRequests: 0,
  recentAgents: [],
  recentFlags: [],
  scratch: {
    started: 0,
    removed: 0,
    alreadyAbsent: 0,
    failed: 0,
    unconfirmed: 0,
    previousRemoved: 0,
  },
  scratchCommand: null,
};

const overview = {
  capturedAt: "2026-12-18T12:00:00Z",
  runtime: {
    capturedAt: "2026-12-18T12:00:00Z",
    startedAt: "2026-12-18T11:00:00Z",
    retainedRequests: 4,
    limit: 512,
    sampleCapped: false,
    diagnosticsEnabled: false,
    cohorts: {
      subAgent: {
        requests: 4,
        upstreamSuccesses: 4,
        upstream429s: 0,
        upstreamResponses: 4,
        capacityEvents: 0,
        admissionObservedRequests: 4,
        queueWaitP95Ms: 0,
        admissionAcquisitions: 4,
        admissionReacquisitions: 2,
      },
    },
  },
  contextIntegrity: {
    markedChildren: 4,
    scopeObservedRequests: 4,
    ownThreadRequests: 3,
    legacyScopeRequests: 0,
    missingOrAmbiguousRequests: 1,
    historyObservedRequests: 4,
    restoredItems: 0,
    enrichedItems: 2,
    duplicateObservedRequests: 4,
    exactDuplicatesDropped: 3,
    taskObservedRequests: null,
    tasksForwarded: null,
  },
} as RequestHealthOverview;

function mount(data = activity, health?: RequestHealthOverview) {
  const client = new QueryClient();
  return render(
    <QueryClientProvider client={client}>
      <CodexSubAgentActivityCard
        activity={{ data, isPending: false, isError: false, isFetching: false }}
        overview={health}
      />
    </QueryClientProvider>,
  );
}

function metricValue(label: string) {
  const term = screen.getByText("cockpitDashboard.agentActivity." + label);
  return within(term.parentElement!).getByRole("definition");
}

describe("CodexSubAgentActivityCard", () => {
  it("shows proxy counters and actual context checks while activity hooks are off", () => {
    mount({ ...activity, enabled: false, hooksConfigured: false }, overview);

    expect(
      screen.getByText("cockpitDashboard.agentActivity.disabled"),
    ).toBeVisible();
    expect(metricValue("requests")).toHaveTextContent("4");
    expect(metricValue("upstreamSuccesses")).toHaveTextContent("4");
    expect(metricValue("observedRateLimited")).toHaveTextContent("0 / 4");
    expect(metricValue("capacityEvents")).toHaveTextContent("0");
    expect(metricValue("admissionAcquisitions")).toHaveTextContent("4");
    expect(metricValue("admissionReacquisitions")).toHaveTextContent("2");
    expect(metricValue("restoredItems")).toHaveTextContent("0");
    expect(metricValue("tasksForwarded")).toHaveTextContent(
      "cockpitDashboard.metricUnavailable",
    );
    expect(
      screen.getByText("cockpitDashboard.agentActivity.diagnosticsOff"),
    ).toBeVisible();
    expect(
      screen.queryByText("cockpitDashboard.agentActivity.started"),
    ).toBeNull();
  });

  it("shows observed response counts and independent transport counters", () => {
    mount(activity, {
      ...overview,
      runtime: {
        ...overview.runtime!,
        cohorts: {
          ...overview.runtime!.cohorts,
          subAgent: {
            ...overview.runtime!.cohorts.subAgent,
            upstreamSuccesses: 5,
            upstream429s: 2,
            upstreamResponses: 7,
            capacityEvents: 3,
            admissionAcquisitions: 8,
            admissionReacquisitions: 6,
          },
        },
      },
    });

    expect(metricValue("requests")).toHaveTextContent(/^4$/);
    expect(metricValue("upstreamSuccesses")).toHaveTextContent(/^5$/);
    expect(metricValue("observedRateLimited")).toHaveTextContent(/^2 \/ 7$/);
    expect(metricValue("capacityEvents")).toHaveTextContent(/^3$/);
    expect(metricValue("admissionAcquisitions")).toHaveTextContent(/^8$/);
    expect(metricValue("admissionReacquisitions")).toHaveTextContent(/^6$/);
  });

  it.each([undefined, null, 0])(
    "keeps the observed rate-limit ratio unavailable with %s responses",
    (upstreamResponses) => {
      mount(activity, {
        ...overview,
        runtime: {
          ...overview.runtime!,
          cohorts: {
            ...overview.runtime!.cohorts,
            subAgent: {
              ...overview.runtime!.cohorts.subAgent,
              upstreamResponses,
            },
          },
        },
      });

      expect(metricValue("observedRateLimited")).toHaveTextContent(
        "cockpitDashboard.metricUnavailable",
      );
    },
  );

  it("keeps absent and empty telemetry unavailable", () => {
    const view = mount(activity);
    expect(
      screen.getByText("cockpitDashboard.agentActivity.transportUnavailable"),
    ).toBeVisible();
    expect(
      screen.getByText("cockpitDashboard.agentActivity.contextUnavailable"),
    ).toBeVisible();
    expect(
      screen.queryByText("cockpitDashboard.agentActivity.requests"),
    ).toBeNull();
    view.unmount();

    mount(activity, {
      ...overview,
      runtime: {
        ...overview.runtime!,
        retainedRequests: 0,
        cohorts: {
          ...overview.runtime!.cohorts,
          subAgent: { ...overview.runtime!.cohorts.subAgent, requests: null },
        },
      },
      contextIntegrity: { ...overview.contextIntegrity!, markedChildren: 0 },
    });
    expect(
      screen.getByText("cockpitDashboard.agentActivity.transportUnavailable"),
    ).toBeVisible();
    expect(
      screen.getByText("cockpitDashboard.agentActivity.contextUnavailable"),
    ).toBeVisible();
    expect(
      screen.queryByText("cockpitDashboard.agentActivity.restoredItems"),
    ).toBeNull();
  });

  it("preserves unavailable fields within observed samples", () => {
    mount(activity, {
      ...overview,
      runtime: {
        ...overview.runtime!,
        cohorts: {
          ...overview.runtime!.cohorts,
          subAgent: {
            ...overview.runtime!.cohorts.subAgent,
            queueWaitP95Ms: null,
          },
        },
      },
    });
    expect(metricValue("queueWaitP95")).toHaveTextContent(
      "cockpitDashboard.metricUnavailable",
    );
  });
});
