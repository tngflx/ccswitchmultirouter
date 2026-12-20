import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { COCKPIT_CARD_ORDER_KEY } from "@/components/cockpit/CockpitCardLayout";
import { RequestHealthPanel } from "@/components/settings/RequestHealthPanel";
import { useRequestHealthOverview } from "@/hooks/useRequestHealthDiagnostics";
import en from "@/i18n/locales/en.json";
import { proxyApi } from "@/lib/api/proxy";
import { settingsApi } from "@/lib/api/settings";
import type {
  RequestHealthConfig,
  RequestHealthDiagnostic,
  RequestHealthOverview,
  RequestHealthSnapshot,
} from "@/types/proxy";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { code?: number; card?: string }) => {
      const [section, field, name] = key.split(".");
      if (section === "cockpitDashboard") {
        switch (field) {
          case "statusCode":
          case "recordedStatusCode":
          case "upstreamStatusCode":
            return en.cockpitDashboard[field].replace(
              "{{code}}",
              String(values?.code),
            );
          case "failureCategories":
          case "failureSources": {
            const labels: Record<string, string> = en.cockpitDashboard[field];
            return labels[name] ?? key;
          }
          case "failureCode":
          case "failureTraceId":
            return en.cockpitDashboard[field];
        }
      }
      if (key === "cockpitDashboard.moveCard") return `${key} ${values?.card}`;
      return key;
    },
  }),
}));

const toastMock = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
}));

vi.mock("sonner", () => ({ toast: toastMock }));

vi.mock("@/lib/api/settings", () => ({
  settingsApi: {
    get: vi.fn(),
    save: vi.fn(),
    saveRequestHealthConfig: vi.fn(),
    setRequestHealthEnabled: vi.fn(),
  },
}));

vi.mock("@/lib/api/proxy", () => ({
  proxyApi: { checkOpenAIResponsesContract: vi.fn() },
}));

vi.mock("@/hooks/useRequestHealthDiagnostics", () => ({
  useRequestHealthOverview: vi.fn(),
}));

vi.mock("@/components/cockpit/CockpitReasoningEffort", () => ({
  CockpitReasoningEffort: () => <h4>Reasoning effort</h4>,
}));

vi.mock("@/components/cockpit/CockpitOpenAIStatusCard", () => ({
  CockpitOpenAIStatusCard: () => <h4>requestHealthThroughput.publicTitle</h4>,
}));

const snapshot: RequestHealthSnapshot = {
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
  contract: {
    version: 1,
    source:
      "https://developers.openai.com/api/reference/resources/responses/methods/create.md",
    verifiedAt: "2026-10-08",
    coverage:
      "Conservative Responses create field types and selected replay invariants",
    declarationsSha256: "a".repeat(64),
    status: "not_checked",
    checkedAt: null,
    changedSections: [],
    error: null,
  },
  diagnostics: [
    {
      generatedAt: "2026-09-01T00:34:31+08:00",
      traceId: "trace-large-request",
      sessionId: "session-1",
      appType: "codex",
      providerId: "router",
      providerName: "Codex MultiRouter",
      model: "gpt-5.6-sol",
      endpoint: "/v1/responses",
      clientRequestBytes: 1_430_000,
      originalBytes: 1_430_000,
      optimizedBytes: 1_430_000,
      bytesRemoved: 0,
      thresholdBytes: 393_216,
      thresholdExceeded: true,
      estimatedInputTokens: 357_500,
      maxInputTokens: 200_000,
      tokenLimitExceeded: true,
      blocked: false,
      itemCount: 350,
      largestItemBytes: 248_581,
      largestItemCategory: "message",
      mediaBytes: 0,
      mediaItems: 0,
      mediaDominated: false,
      dominantCategory: "tool_calls",
      recommendedAction: "summarize_and_restart",
      optimizationMode: "safe",
      optimizationApplied: false,
      compactionRequest: true,
      compactionRecommended: true,
      sessionClientProvided: true,
      findings: [],
      breakdown: [],
    },
  ],
};

const overview = {
  capturedAt: "2026-12-06T03:00:00Z",
  requestLog: {
    loggingEnabled: false,
    metrics: {
      windowHours: 24,
      scanLimit: 4096,
      sampleCapped: true,
      logged: 4096,
      failed: 3,
      rateLimited: 1,
      serverErrors: 1,
      latencyP95Ms: 400,
      firstTokenP95Ms: null,
      recentFailures: [
        {
          requestId: "safe-test-request",
          sessionId: "session-test-1234",
          sessionTitle: "Router diagnosis session",
          providerId: "route-router-test",
          providerName: "Sublyx",
          model: "gpt-6.3-astra",
          requestModel: "gpt-6.3-astra",
          category: "upstream",
          firstTokenMs: 12000,
          durationMs: 3000,
          inputTokens: 4200,
          outputTokens: 18,
          error: "Upstream HTTP 502: bad gateway",
          appType: "codex",
          at: "2026-12-06T02:59:00Z",
          statusCode: 200,
          recordedError: true,
          streaming: true,
          latencyMs: 400,
        },
      ],
    },
  },
  retries: null,
  lifecycle: {
    history: {
      starts: 3,
      runtimeReady: 2,
      uncleanExits: 1,
      forcedExits: 0,
      latestStartAt: "2026-12-06T01:59:00Z",
      latestReadyAt: "2026-12-06T01:59:01Z",
      latestStartupMs: 1000,
      recentEvents: [
        { at: "2026-12-06T01:59:01Z", kind: "runtime_ready", durationMs: 1000 },
      ],
      oldestAt: "2026-12-05T10:00:00Z",
      historyTruncated: false,
    },
    recovery: {
      owner: "pnpm-dev",
      enabled: true,
      restartAttempts: null,
      windowMinutes: 30,
    },
  },
} satisfies RequestHealthOverview;

describe("RequestHealthPanel", () => {
  afterEach(() => window.localStorage.removeItem(COCKPIT_CARD_ORDER_KEY));

  beforeEach(() => {
    vi.mocked(useRequestHealthOverview).mockReset().mockReturnValue({
      data: undefined,
      isRefreshing: false,
      failed: false,
      refresh: vi.fn(),
    });
    vi.mocked(settingsApi.get).mockReset();
    vi.mocked(settingsApi.save).mockReset();
    vi.mocked(settingsApi.saveRequestHealthConfig).mockReset();
    vi.mocked(settingsApi.setRequestHealthEnabled)
      .mockReset()
      .mockImplementation(async (enabled) => ({ ...snapshot.config, enabled }));
    vi.mocked(proxyApi.checkOpenAIResponsesContract).mockReset();
    toastMock.success.mockReset();
    toastMock.error.mockReset();
  });

  function openDrilldown(title: string) {
    fireEvent.click(screen.getByText(title, { selector: "summary" }));
  }

  it.each([
    { layout: "the default order", savedOrder: null },
    { layout: "an existing order", savedOrder: ["timeline", "openai-status"] },
  ])(
    "shows one request contract inside the compatibility card in $layout",
    ({ savedOrder }) => {
      if (savedOrder) {
        window.localStorage.setItem(
          COCKPIT_CARD_ORDER_KEY,
          JSON.stringify(savedOrder),
        );
      }
      render(
        <RequestHealthPanel
          mode="status"
          snapshot={snapshot}
          isRefreshing={false}
          onRefresh={vi.fn()}
        />,
      );

      const title = "settings.requestHealth.contractTitle";
      openDrilldown(title);
      const cards = within(
        screen.getByRole("region", { name: "cockpitDashboard.cards" }),
      );
      expect(cards.getByRole("region", { name: title })).toBeVisible();
      expect(screen.getAllByRole("heading", { name: title })).toHaveLength(1);
      const handles = cards.getAllByRole("button", {
        name: /^cockpitDashboard\.moveCard /,
      });
      expect(
        handles.some((handle) =>
          handle
            .getAttribute("aria-label")
            ?.includes(
              "cockpitDashboard.moveCard cockpitDashboard.sections.compatibility",
            ),
        ),
      ).toBe(true);
      expect(
        handles.some((handle) =>
          handle
            .getAttribute("aria-label")
            ?.includes(
              "cockpitDashboard.moveCard settings.requestHealth.contractTitle",
            ),
        ),
      ).toBe(false);
    },
  );

  it("distinguishes a loading report from an unavailable report", () => {
    const onRefresh = vi.fn();
    const { rerender } = render(
      <RequestHealthPanel mode="status" isRefreshing onRefresh={onRefresh} />,
    );
    openDrilldown("settings.requestHealth.contractTitle");
    const card = within(
      screen.getByRole("region", {
        name: "settings.requestHealth.contractTitle",
      }),
    );
    expect(card.getByRole("status")).toHaveTextContent(
      "settings.requestHealth.contractLoading",
    );
    expect(
      card.queryByText("settings.requestHealth.contractStatusNotChecked"),
    ).not.toBeInTheDocument();

    rerender(
      <RequestHealthPanel
        mode="status"
        isRefreshing={false}
        onRefresh={onRefresh}
      />,
    );
    expect(card.getByRole("status")).toHaveTextContent(
      "settings.requestHealth.contractUnavailable",
    );
  });

  it("keeps the dashboard refresh disabled while watchdog diagnostics are loading", () => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        watchdogLoading
        onRefresh={vi.fn()}
      />,
    );

    expect(
      screen.getByRole("button", { name: "settings.requestHealth.refresh" }),
    ).toBeDisabled();
  });

  it("renders the latest diagnostic and controls", () => {
    render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");

    expect(
      screen.getByText("Codex MultiRouter · gpt-5.6-sol"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("settings.requestHealth.reviewMode"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("settings.requestHealth.historyWarning"),
    ).toBeInTheDocument();
  });

  it("renders final-wire contract findings using the existing diagnostics surface", () => {
    const withContractFinding: RequestHealthSnapshot = {
      ...snapshot,
      diagnostics: [
        {
          ...snapshot.diagnostics[0],
          findings: [
            {
              code: "responses_field_type",
              severity: "error",
              count: 1,
              detail:
                "Contract v1: wrong field type at model; values are redacted",
            },
          ],
        },
      ],
    };
    render(
      <RequestHealthPanel
        snapshot={withContractFinding}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");
    expect(screen.getByText("responses_field_type")).toBeInTheDocument();
    expect(screen.getByText(/wrong field type at model/)).toBeInTheDocument();
  });

  it.each(["schema", "tokens", "blocked"] as const)(
    "never labels a request healthy when it has a %s error",
    (kind) => {
      render(
        <RequestHealthPanel
          mode="status"
          snapshot={{
            ...snapshot,
            diagnostics: [
              {
                ...snapshot.diagnostics[0],
                thresholdExceeded: false,
                tokenLimitExceeded: kind === "tokens",
                blocked: kind === "blocked",
                findings:
                  kind === "schema"
                    ? [
                        {
                          code: "responses_field_type",
                          severity: "error",
                          count: 1,
                          detail: "Wrong field type at model; values redacted",
                        },
                      ]
                    : [],
              },
            ],
          }}
          isRefreshing={false}
          onRefresh={vi.fn()}
        />,
      );
      openDrilldown("settings.requestHealth.timeline");

      expect(
        screen.getByRole("img", {
          name: "settings.requestHealth.severityError",
        }),
      ).toBeInTheDocument();
      expect(
        screen.queryByRole("img", {
          name: "settings.requestHealth.severityHealthy",
        }),
      ).not.toBeInTheDocument();
      if (kind === "schema") {
        expect(
          screen.getByText("responses_field_type").parentElement,
        ).toHaveClass("text-red-800");
      }
    },
  );

  it("renders informational findings without reporting warnings or a healthy status", () => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          diagnostics: [
            {
              ...snapshot.diagnostics[0],
              thresholdExceeded: false,
              tokenLimitExceeded: false,
              findings: [
                {
                  code: "metadata_removed",
                  severity: "info",
                  count: 1,
                  detail: "Removed a known request metadata field",
                },
              ],
            },
          ],
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");

    expect(
      screen.getByRole("img", {
        name: "settings.requestHealth.severityInfo",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("settings.requestHealth.historyWarning"),
    ).not.toBeInTheDocument();
    expect(screen.getByText("metadata_removed").parentElement).toHaveClass(
      "text-muted-foreground",
    );
  });

  it("renders a growth anomaly with warning severity and its diagnostic detail", () => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          diagnostics: [
            {
              ...snapshot.diagnostics[0],
              thresholdExceeded: false,
              tokenLimitExceeded: false,
              findings: [],
              anomaly: {
                code: "sustained_growth",
                severity: "warning",
                count: 1,
                detail: "Input size grew across recent requests",
              },
            },
          ],
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");

    expect(
      screen.getByRole("img", {
        name: "settings.requestHealth.severityWarning",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("sustained_growth").parentElement).toHaveClass(
      "text-amber-700",
    );
    expect(
      screen.getByText(/Input size grew across recent requests/),
    ).toBeInTheDocument();
  });

  it.each(["sustained_request_growth", "sustained_uncached_input_growth"])(
    "shows request-size guidance for the %s anomaly instead of claiming the payload is invalid",
    (code) => {
      render(
        <RequestHealthPanel
          mode="status"
          snapshot={{
            ...snapshot,
            diagnostics: [
              {
                ...snapshot.diagnostics[0],
                thresholdExceeded: false,
                tokenLimitExceeded: false,
                findings: [],
                anomaly: {
                  code,
                  severity: "warning",
                  count: 3,
                  detail: "Three large requests grew before upstream dispatch",
                },
              },
            ],
          }}
          isRefreshing={false}
          onRefresh={vi.fn()}
        />,
      );

      expect(
        screen.getByText("settings.requestHealth.findingHelp.size"),
      ).toBeInTheDocument();
      expect(
        screen.queryByText("settings.requestHealth.findingHelp.general"),
      ).not.toBeInTheDocument();
    },
  );

  it("keeps diagnostics active when review mode is Never prompt", () => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          config: { ...snapshot.config, reviewMode: "off" },
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");

    expect(
      screen.getByRole("heading", { name: "settings.requestHealth.timeline" }),
    ).toBeInTheDocument();
    expect(
      screen.getByText("settings.requestHealth.historyWarning"),
    ).toBeInTheDocument();
  });

  it("preserves unsaved edits when a diagnostics refresh returns", async () => {
    const user = userEvent.setup();
    const { rerender } = render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    const mode = screen.getByRole("combobox", {
      name: "settings.requestHealth.mode",
    });
    await user.selectOptions(mode, "diagnose");

    rerender(
      <RequestHealthPanel
        mode="settings"
        snapshot={{
          ...snapshot,
          config: { ...snapshot.config, maxCodexInputTokens: 300_000 },
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );

    expect(mode).toHaveValue("diagnose");
    expect(
      screen.getByRole("spinbutton", {
        name: "settings.requestHealth.maxInputTokens",
      }),
    ).toHaveValue(300_000);
  });

  it.each([true, false])(
    "uses saved diagnostics enabled=%s while the master switch is pending",
    async (enabled) => {
      const user = userEvent.setup();
      render(
        <RequestHealthPanel
          snapshot={{
            ...snapshot,
            config: { ...snapshot.config, enabled },
          }}
          isRefreshing={false}
          onRefresh={vi.fn()}
          onSetEnabled={() => new Promise(() => {})}
        />,
      );
      const toggle = screen.getByRole("checkbox", {
        name: "settings.requestHealth.enabled",
      });
      if (enabled) {
        expect(toggle).toBeChecked();
      } else {
        expect(toggle).not.toBeChecked();
      }

      await user.click(toggle);
      if (enabled) {
        openDrilldown("settings.requestHealth.timeline");
        expect(
          screen.getByRole("heading", {
            name: "settings.requestHealth.timeline",
          }),
        ).toBeInTheDocument();
      } else {
        openDrilldown("settings.requestHealth.timeline");
        expect(
          screen.queryByText("Codex MultiRouter · gpt-5.6-sol"),
        ).not.toBeInTheDocument();
        expect(screen.getByText("cockpitDashboard.advisoryOff")).toBeVisible();
      }
    },
  );

  it("persists the master switch immediately without publishing other drafts", async () => {
    const user = userEvent.setup();
    let finishSave!: (config: RequestHealthConfig) => void;
    vi.mocked(settingsApi.setRequestHealthEnabled).mockImplementation(
      () =>
        new Promise((resolve) => {
          finishSave = resolve;
        }),
    );
    const onSaved = vi.fn();
    render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={onSaved}
      />,
    );
    const threshold = screen.getByRole("spinbutton", {
      name: "settings.requestHealth.threshold",
    });
    await user.clear(threshold);
    const enabled = screen.getByRole("checkbox", {
      name: "settings.requestHealth.enabled",
    });
    await user.click(enabled);

    expect(settingsApi.setRequestHealthEnabled).toHaveBeenCalledWith(false);
    expect(settingsApi.saveRequestHealthConfig).not.toHaveBeenCalled();
    expect(enabled).not.toBeChecked();
    expect(enabled).toBeDisabled();
    expect(enabled).toHaveAttribute("aria-busy", "true");
    expect(toastMock.success).not.toHaveBeenCalled();
    expect(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    ).toBeDisabled();
    const mode = screen.getByRole("combobox", {
      name: "settings.requestHealth.mode",
    });
    await user.selectOptions(mode, "diagnose");

    const canonical = { ...snapshot.config, enabled: false };
    await act(async () => finishSave(canonical));

    expect(enabled).not.toBeDisabled();
    expect(enabled).not.toBeChecked();
    expect(mode).toHaveValue("diagnose");
    expect(threshold).toHaveValue(null);
    expect(threshold).toHaveAttribute("aria-invalid", "true");
    expect(onSaved).toHaveBeenCalledWith(canonical);
    expect(
      screen.getByText("settings.requestHealth.savedPendingEdits"),
    ).toBeInTheDocument();
  });

  it("rolls back a failed master switch save without losing other drafts", async () => {
    const user = userEvent.setup();
    const onSetEnabled = vi.fn().mockRejectedValue(new Error("save failed"));
    const onSaved = vi.fn();
    render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSetEnabled={onSetEnabled}
        onSaved={onSaved}
      />,
    );
    const mode = screen.getByRole("combobox", {
      name: "settings.requestHealth.mode",
    });
    await user.selectOptions(mode, "diagnose");
    const enabled = screen.getByRole("checkbox", {
      name: "settings.requestHealth.enabled",
    });
    await user.click(enabled);
    await screen.findByText("save failed");

    expect(onSetEnabled).toHaveBeenCalledWith(false);
    expect(settingsApi.setRequestHealthEnabled).not.toHaveBeenCalled();
    expect(settingsApi.saveRequestHealthConfig).not.toHaveBeenCalled();
    expect(enabled).toBeChecked();
    expect(enabled).not.toBeDisabled();
    expect(mode).toHaveValue("diagnose");
    expect(onSaved).not.toHaveBeenCalled();
    expect(toastMock.success).not.toHaveBeenCalled();
    expect(toastMock.error).toHaveBeenCalledWith("save failed", {
      closeButton: true,
    });
  });

  it.each([
    ["settings.requestHealth.threshold", "12"],
    ["settings.requestHealth.maxInputTokens", "0"],
    ["settings.requestHealth.reviewTimeout", "600"],
    ["settings.requestHealth.threshold", ""],
  ])("does not silently save an invalid %s input", async (name, value) => {
    const user = userEvent.setup();
    const { rerender } = render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    const input = screen.getByRole("spinbutton", { name });
    await user.clear(input);
    if (value) await user.type(input, value);
    rerender(
      <RequestHealthPanel
        mode="settings"
        snapshot={{ ...snapshot, config: { ...snapshot.config } }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );

    expect(input).toHaveAttribute("aria-invalid", "true");
    const save = screen.getByRole("button", {
      name: "settings.requestHealth.save",
    });
    expect(save).toBeDisabled();
    await user.click(save);
    expect(settingsApi.saveRequestHealthConfig).not.toHaveBeenCalled();
    expect(toastMock.success).not.toHaveBeenCalled();
  });

  it("offers retry after settings fail to load", async () => {
    const user = userEvent.setup();
    const onRefresh = vi.fn();
    render(
      <RequestHealthPanel
        mode="settings"
        loadError="offline"
        isRefreshing={false}
        onRefresh={onRefresh}
      />,
    );

    expect(
      screen.getByText("settings.requestHealth.loadFailed"),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", {
        name: "settings.requestHealth.retry",
      }),
    );
    expect(onRefresh).toHaveBeenCalledOnce();
  });

  it("uses canonical saved settings without discarding edits made during the save", async () => {
    const user = userEvent.setup();
    let finishSave!: (config: RequestHealthConfig) => void;
    const onSaved = vi.fn();
    vi.mocked(settingsApi.saveRequestHealthConfig).mockImplementation(
      () =>
        new Promise((resolve) => {
          finishSave = resolve;
        }),
    );
    render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={onSaved}
      />,
    );
    await user.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );
    const mode = screen.getByRole("combobox", {
      name: "settings.requestHealth.mode",
    });
    await user.selectOptions(mode, "diagnose");

    const canonicalConfig = {
      ...snapshot.config,
      largeRequestThresholdBytes: 512 * 1024,
      windowsNotificationsSnoozedUntilMs: 123_456,
    };
    await act(async () => finishSave(canonicalConfig));

    expect(onSaved).toHaveBeenCalledWith(canonicalConfig);
    expect(mode).toHaveValue("diagnose");
    expect(
      screen.getByRole("spinbutton", {
        name: "settings.requestHealth.threshold",
      }),
    ).toHaveValue(512);
    expect(settingsApi.get).not.toHaveBeenCalled();
    expect(settingsApi.save).not.toHaveBeenCalled();
  });

  it("keeps settings mode focused on configuration instead of live diagnostics", () => {
    render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );

    expect(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("heading", {
        name: "settings.tabRequestHealthSettings",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", {
        name: "settings.requestHealth.refresh",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("settings.requestHealth.contractTitle"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("settings.requestHealth.timeline"),
    ).not.toBeInTheDocument();
  });

  it("keeps status mode focused on diagnostics instead of editable settings", () => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");
    openDrilldown("settings.requestHealth.contractTitle");

    expect(
      screen.getByRole("button", { name: "settings.requestHealth.refresh" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "settings.requestHealth.save" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("checkbox", {
        name: "settings.requestHealth.enabled",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("heading", {
        name: "settings.requestHealth.contractTitle",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("heading", { name: "settings.requestHealth.timeline" }),
    ).toBeInTheDocument();
  });

  it("hides stale diagnostics while request health advisories are disabled", () => {
    const disabledSnapshot: RequestHealthSnapshot = {
      ...snapshot,
      config: {
        ...snapshot.config,
        enabled: false,
      },
    };

    render(
      <RequestHealthPanel
        snapshot={disabledSnapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");

    expect(
      screen.queryByText("settings.requestHealth.historyWarning"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Codex MultiRouter · gpt-5.6-sol"),
    ).not.toBeInTheDocument();
    expect(screen.queryByRole("searchbox")).not.toBeInTheDocument();
    expect(
      screen.getByText("cockpitDashboard.advisoryOff"),
    ).toBeInTheDocument();
  });

  it("shows the cockpit readings together and opens their matching evidence", async () => {
    window.localStorage.setItem(
      COCKPIT_CARD_ORDER_KEY,
      JSON.stringify(["timeline", "lifecycle", "request-log"]),
    );
    vi.mocked(useRequestHealthOverview).mockReturnValue({
      data: {
        ...overview,
        retries: {
          streamScheduled: 5,
          streamDispatched: 4,
          streamExhausted: 1,
          transportRetries: 2,
          latestAt: null,
        },
      },
      isRefreshing: false,
      failed: false,
      refresh: vi.fn(),
    });
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );

    const summary = within(
      screen.getByRole("region", { name: "cockpitDashboard.summary" }),
    );
    expect(summary.getAllByRole("button")).toHaveLength(4);
    expect(
      summary.getByRole("button", { name: /cockpitDashboard.failed 3/ }),
    ).toBeVisible();
    expect(
      summary.getByRole("button", {
        name: /cockpitDashboard.streamDispatched 4/,
      }),
    ).toBeVisible();
    expect(
      summary.getByRole("button", { name: /cockpitDashboard.starts 3/ }),
    ).toBeVisible();
    expect(
      screen.getByRole("region", { name: "cockpitDashboard.requestOutcomes" }),
    ).toBeVisible();

    const cards = within(
      screen.getByRole("region", { name: "cockpitDashboard.cards" }),
    );
    const listitems = cards.getAllByRole("listitem");
    const contractCard = listitems.find((item) =>
      within(item).queryByRole("heading", {
        name: "settings.requestHealth.contractTitle",
      }),
    );
    expect(contractCard).toBeDefined();
    openDrilldown("settings.requestHealth.timeline");
    fireEvent.click(
      screen.getByRole("button", { name: /cockpitDashboard.requestFindings/ }),
    );
    const requestsCard = listitems.find((item) =>
      within(item).queryByRole("heading", {
        name: "cockpitDashboard.sections.requests",
      }),
    );
    expect(requestsCard).toBeDefined();
    expect(
      within(requestsCard!).getByRole("heading", {
        name: "settings.requestHealth.timeline",
      }),
    ).toBeVisible();
    const publicStatusCard = listitems.find((item) =>
      within(item).queryByRole("button", {
        name: "cockpitDashboard.moveCard cockpitDashboard.sections.compatibility",
      }),
    );
    expect(publicStatusCard).toBeDefined();

    const user = userEvent.setup();
    await user.click(
      summary.getByRole("button", { name: /cockpitDashboard.failed 3/ }),
    );
    expect(
      screen.getByRole("heading", { name: "cockpitDashboard.proxyTitle" }),
    ).toHaveFocus();
    await user.click(
      summary.getByRole("button", { name: /cockpitDashboard.starts 3/ }),
    );
    expect(
      screen.getByRole("heading", { name: "cockpitDashboard.lifecycleTitle" }),
    ).toHaveFocus();
    await user.click(
      screen.getByRole("button", {
        name: /cockpitDashboard.requestFindings/,
      }),
    );
    expect(
      screen.getByRole("heading", { name: "settings.requestHealth.timeline" }),
    ).toHaveFocus();
  });

  it("renders failures with a 2xx status, lifecycle and stale metrics even when Request Health is off", async () => {
    const refreshOverview = vi.fn();
    const refreshObservations = vi.fn();
    vi.mocked(useRequestHealthOverview).mockReturnValue({
      data: overview,
      isRefreshing: false,
      failed: true,
      refresh: refreshOverview,
    });
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          config: { ...snapshot.config, enabled: false },
        }}
        isRefreshing={false}
        onRefresh={refreshObservations}
      />,
    );
    openDrilldown("cockpitDashboard.proxyTitle");
    openDrilldown("cockpitDashboard.lifecycleTitle");
    openDrilldown("cockpitDashboard.retryTitle");
    openDrilldown("settings.requestHealth.timeline");

    expect(screen.getByRole("alert")).toHaveTextContent(
      "cockpitDashboard.stale",
    );
    expect(screen.getByText("cockpitDashboard.capturedAt")).toBeVisible();
    const requestOutcomes = within(
      screen.getByRole("region", { name: "cockpitDashboard.requestOutcomes" }),
    );
    expect(
      requestOutcomes.getByText("cockpitDashboard.proxyCapped"),
    ).toBeVisible();
    expect(
      requestOutcomes.getByText("cockpitDashboard.loggingOff"),
    ).toBeVisible();
    expect(screen.getByText("HTTP 200")).toBeVisible();
    expect(screen.getByText("cockpitDashboard.recordedError")).toBeVisible();
    expect(screen.getByText("safe-test-request")).toBeVisible();
    expect(screen.getByText("Router diagnosis session")).toBeVisible();
    expect(screen.getByText("Upstream HTTP 502: bad gateway")).toBeVisible();
    expect(screen.getByText("Upstream error")).toBeVisible();
    expect(screen.getByText("Sublyx")).toBeVisible();
    expect(screen.getByText("gpt-6.3-astra")).toBeVisible();
    expect(screen.queryByText("usage.unavailable")).toBeNull();
    expect(
      screen.getByText("cockpitDashboard.event.runtime_ready"),
    ).toBeVisible();
    expect(screen.getByText("cockpitDashboard.retryOff")).toBeVisible();
    expect(screen.getByText("cockpitDashboard.advisoryOff")).toBeVisible();

    await userEvent.click(
      screen.getByRole("button", { name: "settings.requestHealth.refresh" }),
    );
    expect(refreshOverview).toHaveBeenCalledOnce();
    expect(refreshObservations).toHaveBeenCalledOnce();
  });

  it("shows capacity and transport failures with their actual sources and keeps legacy stream rows readable", () => {
    const metrics = overview.requestLog.metrics;
    const failure = metrics.recentFailures[0];
    const traceId = "a5b3c20b-881b-4e16-a4ab-39e5cf48e26f";
    vi.mocked(useRequestHealthOverview).mockReturnValue({
      data: {
        ...overview,
        requestLog: {
          ...overview.requestLog,
          metrics: {
            ...metrics,
            recentFailures: [
              {
                ...failure,
                requestId: "test-capacity",
                category: "capacity",
                statusCode: 502,
                failureSource: "upstream_sse",
                failureCode: "gateway_concurrency_limit",
                upstreamStatus: 200,
                traceId,
                error: "The upstream model is overloaded",
              },
              {
                ...failure,
                requestId: "test-transport",
                category: "transport",
                statusCode: 502,
                failureSource: "transport",
                error: "The upstream connection closed",
              },
              {
                ...failure,
                requestId: "test-legacy-stream",
                category: "stream",
                statusCode: 502,
                error: "Stream decode failed",
              },
            ],
          },
        },
      },
      isRefreshing: false,
      failed: false,
      refresh: vi.fn(),
    });
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("cockpitDashboard.proxyTitle");

    const capacity = within(screen.getByText("test-capacity").closest("li")!);
    expect(capacity.getByText("Upstream at capacity")).toBeVisible();
    expect(capacity.getByText("Upstream SSE event")).toBeVisible();
    expect(capacity.getByText("Recorded HTTP 502")).toBeVisible();
    expect(capacity.getByText("Upstream HTTP 200")).toBeVisible();
    expect(capacity.getByText("Error code")).toHaveTextContent(
      "gateway_concurrency_limit",
    );
    expect(capacity.getByText("Router trace")).toHaveTextContent(traceId);

    const transport = within(screen.getByText("test-transport").closest("li")!);
    expect(transport.getByText("Transport failure")).toBeVisible();
    expect(transport.getByText("Network transport")).toBeVisible();
    expect(transport.getByText("Recorded HTTP 502")).toBeVisible();
    expect(transport.queryByText(/Upstream HTTP/)).toBeNull();

    const legacy = within(
      screen.getByText("test-legacy-stream").closest("li")!,
    );
    expect(legacy.getByText("Stream / decode failure")).toBeVisible();
    expect(legacy.getByText("Stream decode failed")).toBeVisible();
    expect(legacy.getByText("HTTP 502")).toBeVisible();
    expect(
      legacy.queryByText(/Upstream HTTP|Router trace|Error code/),
    ).toBeNull();
  });

  it("shows provider capacity errors and live admission pressure before local queue timeouts", () => {
    vi.mocked(useRequestHealthOverview).mockReturnValue({
      data: {
        ...overview,
        requestLog: {
          ...overview.requestLog,
          metrics: { ...overview.requestLog.metrics, capacityErrors: 3 },
        },
        admission: {
          routes: 1,
          active: 2,
          effectiveLimit: 2,
          ceiling: 4,
          waiting: 5,
          oldestWaitMs: 185_000,
          waitBudgetMs: 240_000,
          nearTimeout: true,
          coolingRoutes: 1,
          maxCooldownRemainingMs: 42_000,
          probeUps: 2,
          capacityDowngrades: 1,
        },
      },
      isRefreshing: false,
      failed: false,
      refresh: vi.fn(),
    });
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("cockpitDashboard.proxyTitle");

    const metricValue = (label: string) =>
      screen.getByText(label, { selector: "dt" }).nextElementSibling;
    expect(screen.getByText("cockpitDashboard.admissionTitle")).toBeVisible();
    expect(metricValue("cockpitDashboard.capacityErrors")).toHaveTextContent(
      /^3$/,
    );
    expect(metricValue("cockpitDashboard.admissionSlots")).toHaveTextContent(
      "2 / 2",
    );
    expect(metricValue("cockpitDashboard.admissionWaiting")).toHaveTextContent(
      /^5$/,
    );
    expect(
      metricValue("cockpitDashboard.admissionOldestWait"),
    ).toHaveTextContent("cockpitDashboard.milliseconds");
    expect(
      metricValue("cockpitDashboard.admissionWaitBudget"),
    ).toHaveTextContent("cockpitDashboard.milliseconds");
    expect(metricValue("cockpitDashboard.admissionCooldown")).toHaveTextContent(
      "cockpitDashboard.milliseconds",
    );
    expect(metricValue("cockpitDashboard.admissionProbeUps")).toHaveTextContent(
      /^2$/,
    );
    expect(
      metricValue("cockpitDashboard.admissionDowngrades"),
    ).toHaveTextContent(/^1$/);
    expect(
      screen.getByText("cockpitDashboard.admissionNearTimeout"),
    ).toBeVisible();
  });

  it("shows an empty live admission state before any route gate exists", () => {
    vi.mocked(useRequestHealthOverview).mockReturnValue({
      data: {
        ...overview,
        admission: {
          routes: 0,
          active: 0,
          effectiveLimit: 0,
          ceiling: 0,
          waiting: 0,
          oldestWaitMs: null,
          waitBudgetMs: 0,
          nearTimeout: false,
          coolingRoutes: 0,
          maxCooldownRemainingMs: null,
          probeUps: 0,
          capacityDowngrades: 0,
        },
      },
      isRefreshing: false,
      failed: false,
      refresh: vi.fn(),
    });
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("cockpitDashboard.proxyTitle");

    expect(
      screen.getByText("cockpitDashboard.admissionNoRoutes"),
    ).toBeVisible();
  });

  it.each([0, 2])(
    "shows %i unavailable usage records separately from failures",
    (usageUnavailable) => {
      vi.mocked(useRequestHealthOverview).mockReturnValue({
        data: {
          ...overview,
          requestLog: {
            ...overview.requestLog,
            metrics: { ...overview.requestLog.metrics, usageUnavailable },
          },
        },
        isRefreshing: false,
        failed: false,
        refresh: vi.fn(),
      });
      render(
        <RequestHealthPanel
          mode="status"
          snapshot={snapshot}
          isRefreshing={false}
          onRefresh={vi.fn()}
        />,
      );
      openDrilldown("cockpitDashboard.proxyTitle");

      const usageLabel = screen.getByText("usage.unavailable", {
        selector: "dt",
      });
      expect(usageLabel.nextElementSibling).toHaveTextContent(
        String(usageUnavailable),
      );
      const metrics = within(usageLabel.closest("dl")!);
      expect(
        metrics.getByText("cockpitDashboard.failed", { selector: "dt" })
          .nextElementSibling,
      ).toHaveTextContent(/^3$/);
    },
  );

  it("filters retained abnormal requests beyond the short timeline and expands their findings", async () => {
    const recent = snapshot.diagnostics[0];
    const older: RequestHealthDiagnostic = {
      ...recent,
      traceId: "older-trace",
      providerName: "Older provider",
      tokenLimitExceeded: false,
      findings: [
        {
          code: "large_history_item",
          severity: "warning",
          detail: "Older payload detail",
          count: 1,
        },
      ],
    };
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          diagnostics: [
            ...Array.from({ length: 15 }, (_, index) => ({
              ...recent,
              traceId: `test-trace-${index}`,
            })),
            older,
          ],
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");
    const user = userEvent.setup();
    expect(screen.queryByRole("button", { name: /Older provider/ })).toBeNull();
    await user.selectOptions(
      screen.getByRole("combobox", { name: "cockpitDashboard.severity" }),
      "warning",
    );
    const row = screen.getByRole("button", { name: /Older provider/ });
    expect(row).toHaveAttribute("aria-expanded", "false");
    await user.type(screen.getByRole("searchbox"), "older-trace");
    expect(row).toBeVisible();
    await user.click(row);
    expect(row).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("Older payload detail")).toBeVisible();
    expect(screen.getByText("older-trace")).toBeVisible();
    await user.type(screen.getByRole("searchbox"), "-no-match");
    expect(screen.getByText("cockpitDashboard.noFilterMatches")).toBeVisible();
  });

  it("uses one timeline for healthy requests and abnormal request details", async () => {
    const abnormal = snapshot.diagnostics[0];
    const healthy = {
      ...abnormal,
      traceId: "healthy-trace",
      providerName: "Healthy route",
      thresholdExceeded: false,
      tokenLimitExceeded: false,
      blocked: false,
      findings: [],
    };
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{ ...snapshot, diagnostics: [abnormal, healthy] }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");
    expect(
      screen.getByRole("heading", { name: "settings.requestHealth.timeline" }),
    ).toBeVisible();
    expect(screen.getByText("Codex MultiRouter · gpt-5.6-sol")).toBeVisible();
    expect(screen.getByRole("button", { name: /Healthy route/ })).toBeVisible();

    const user = userEvent.setup();
    await user.selectOptions(
      screen.getByRole("combobox", { name: "cockpitDashboard.severity" }),
      "abnormal",
    );
    expect(screen.queryByRole("button", { name: /Healthy route/ })).toBeNull();
    expect(screen.getByText("Codex MultiRouter · gpt-5.6-sol")).toBeVisible();
  });

  it("shows unavailable data instead of empty history when both initial reads fail", () => {
    vi.mocked(useRequestHealthOverview).mockReturnValue({
      data: undefined,
      isRefreshing: false,
      failed: true,
      refresh: vi.fn(),
    });
    render(
      <RequestHealthPanel
        mode="status"
        isRefreshing={false}
        loadError="detail that should stay out of the cockpit"
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");
    expect(screen.getByText("cockpitDashboard.unavailable")).toBeVisible();
    expect(
      screen.getByText("cockpitDashboard.advisoryUnavailable"),
    ).toBeVisible();
    expect(screen.queryByText("cockpitDashboard.noObservations")).toBeNull();
    expect(screen.queryByText(/detail that should stay/)).toBeNull();
  });

  it("keeps diagnostics visible when only Windows notifications are disabled", () => {
    const notificationsOffSnapshot: RequestHealthSnapshot = {
      ...snapshot,
      config: {
        ...snapshot.config,
        windowsNotificationsEnabled: false,
      },
    };

    render(
      <RequestHealthPanel
        snapshot={notificationsOffSnapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");

    expect(
      screen.getAllByText("Codex MultiRouter · gpt-5.6-sol").length,
    ).toBeGreaterThan(0);
    expect(
      screen.getByText("settings.requestHealth.historyWarning"),
    ).toBeInTheDocument();
  });

  it("persists an updated Windows notification setting", async () => {
    const user = userEvent.setup();
    vi.mocked(settingsApi.saveRequestHealthConfig).mockImplementation(
      async (config) => config,
    );

    const withNotificationsOff = {
      ...snapshot,
      config: { ...snapshot.config, windowsNotificationsEnabled: false },
    };
    render(
      <RequestHealthPanel
        snapshot={withNotificationsOff}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );

    await user.click(
      screen.getByRole("checkbox", {
        name: "settings.requestHealth.windowsNotificationsEnabled",
      }),
    );
    await user.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );

    await waitFor(() =>
      expect(settingsApi.saveRequestHealthConfig).toHaveBeenCalledWith(
        expect.objectContaining({
          windowsNotificationsEnabled: true,
        }),
      ),
    );
    expect(toastMock.success).toHaveBeenCalledWith(
      "settings.requestHealth.saved",
      { closeButton: true },
    );
  });

  it("reports a failed direct save instead of silently treating it as success", async () => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    vi.mocked(settingsApi.saveRequestHealthConfig).mockRejectedValue(
      new Error("disk full"),
    );

    render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={onSaved}
      />,
    );

    await user.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );

    await waitFor(() =>
      expect(toastMock.error).toHaveBeenCalledWith("disk full", {
        closeButton: true,
      }),
    );
    expect(screen.getByText("disk full")).toBeInTheDocument();
    expect(onSaved).not.toHaveBeenCalled();
    expect(toastMock.success).not.toHaveBeenCalled();
    expect(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    ).toBeEnabled();
  });

  it.each([
    true,
    false,
    { settingsSaved: true },
    { settingsSaved: false },
    null,
    undefined,
    {},
  ])("rejects an unsuccessful or malformed save result: %j", async (result) => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    vi.mocked(settingsApi.saveRequestHealthConfig).mockResolvedValue(
      result as never,
    );

    render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={onSaved}
      />,
    );

    await user.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );

    await waitFor(() =>
      expect(toastMock.error).toHaveBeenCalledWith(
        "settings.saveFailedGeneric",
        { closeButton: true },
      ),
    );
    expect(screen.getByText("settings.saveFailedGeneric")).toBeInTheDocument();
    expect(onSaved).not.toHaveBeenCalled();
    expect(toastMock.success).not.toHaveBeenCalled();
  });

  it("saves edited fields only through the dedicated request-health command", async () => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    vi.mocked(settingsApi.saveRequestHealthConfig).mockImplementation(
      async (config) => config,
    );
    const { unmount } = render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={onSaved}
      />,
    );
    await user.selectOptions(
      screen.getByRole("combobox", { name: "settings.requestHealth.mode" }),
      "diagnose",
    );
    await user.selectOptions(
      screen.getByRole("combobox", {
        name: "settings.requestHealth.reviewMode",
      }),
      "sustained_growth",
    );
    const threshold = screen.getByRole("spinbutton", {
      name: "settings.requestHealth.threshold",
    });
    await user.clear(threshold);
    await user.type(threshold, "512");
    const tokens = screen.getByRole("spinbutton", {
      name: "settings.requestHealth.maxInputTokens",
    });
    await user.clear(tokens);
    await user.type(tokens, "100000");
    const timeout = screen.getByRole("spinbutton", {
      name: "settings.requestHealth.reviewTimeout",
    });
    await user.clear(timeout);
    await user.type(timeout, "90");
    await user.click(
      screen.getByRole("checkbox", {
        name: "settings.requestHealth.summarizeAndRestartEnabled",
      }),
    );
    await user.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );
    const config = {
      ...snapshot.config,
      optimizationMode: "diagnose",
      reviewMode: "sustained_growth",
      largeRequestThresholdBytes: 512 * 1024,
      maxCodexInputTokens: 100000,
      reviewTimeoutSeconds: 90,
      summarizeAndRestartEnabled: false,
    };
    await waitFor(() => expect(onSaved).toHaveBeenCalledWith(config));
    expect(settingsApi.saveRequestHealthConfig).toHaveBeenCalledTimes(1);
    expect(settingsApi.saveRequestHealthConfig).toHaveBeenCalledWith(config);
    expect(settingsApi.get).not.toHaveBeenCalled();
    expect(settingsApi.save).not.toHaveBeenCalled();
    expect(toastMock.success).toHaveBeenCalledOnce();
    expect(toastMock.error).not.toHaveBeenCalled();
    unmount();
    render(
      <RequestHealthPanel
        snapshot={{ ...snapshot, config: onSaved.mock.calls[0][0] }}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );
    expect(
      screen.getByRole("spinbutton", {
        name: "settings.requestHealth.threshold",
      }),
    ).toHaveValue(512);
    expect(
      screen.getByRole("combobox", { name: "settings.requestHealth.mode" }),
    ).toHaveValue("diagnose");
  });

  it("reports a failed shared save and permits a successful retry", async () => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    const onSaveConfig = vi
      .fn()
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(snapshot.config);
    render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={onSaved}
        onSaveConfig={onSaveConfig}
      />,
    );
    const save = screen.getByRole("button", {
      name: "settings.requestHealth.save",
    });
    await user.click(save);
    await waitFor(() => expect(toastMock.error).toHaveBeenCalledOnce());
    expect(onSaved).not.toHaveBeenCalled();
    expect(toastMock.success).not.toHaveBeenCalled();
    expect(save).toBeEnabled();
    await user.click(save);
    await waitFor(() => expect(onSaved).toHaveBeenCalledWith(snapshot.config));
    expect(toastMock.success).toHaveBeenCalledOnce();
    expect(settingsApi.save).not.toHaveBeenCalled();
  });

  it("points settings users to schema diagnostics without mixing the status and settings surfaces", () => {
    render(
      <RequestHealthPanel
        mode="settings"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    expect(
      screen.getByText("settings.requestHealth.statusLocation"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("settings.requestHealth.contractTitle"),
    ).not.toBeInTheDocument();
    expect(proxyApi.checkOpenAIResponsesContract).not.toHaveBeenCalled();
  });

  it("explains contract drift with bounded public declaration details and safe next steps", () => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          contract: {
            ...snapshot.contract!,
            status: "drift_detected",
            changedSections: ["declarations"],
            declarationChanges: {
              addedCount: 1,
              removedCount: 1,
              added: ["10:url: optional string or null"],
              removed: ["10:url: string"],
            },
          },
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.contractTitle");
    expect(
      screen.getByText("settings.requestHealth.contractDriftHelp"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("+ 10:url: optional string or null"),
    ).toBeInTheDocument();
    expect(screen.getByText("- 10:url: string")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /auto.?fix|refresh.*baseline/i }),
    ).not.toBeInTheDocument();
  });

  it.each([
    ["responses_field_type", "schema"],
    ["undeclared_tool_choice", "tools"],
    ["orphaned_tool_output", "history"],
    ["responses_unverified_extension", "extension"],
    ["codex_input_token_limit", "size"],
    ["future_finding", "general"],
  ])("shows actionable, non-destructive help for %s", (code, help) => {
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          diagnostics: [
            {
              ...snapshot.diagnostics[0],
              findings: [
                {
                  code,
                  severity: "warning",
                  count: 1,
                  detail: "Values are redacted",
                },
              ],
            },
          ],
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.timeline");
    expect(
      screen.getByText(`settings.requestHealth.findingHelp.${help}`),
    ).toBeInTheDocument();
  });

  it("checks the official contract from the in-app panel and renders drift", async () => {
    const user = userEvent.setup();
    vi.mocked(proxyApi.checkOpenAIResponsesContract).mockResolvedValue({
      ...snapshot.contract!,
      status: "drift_detected",
      checkedAt: "2026-10-09T00:00:00Z",
      changedSections: ["top-level fields", "tool types"],
    });

    render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaved={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.contractTitle");

    await user.click(
      screen.getByRole("button", {
        name: "settings.requestHealth.contractCheck",
      }),
    );

    await waitFor(() =>
      expect(
        screen.getByText("settings.requestHealth.contractStatusDrift"),
      ).toBeInTheDocument(),
    );
    expect(
      screen.getByText("top-level fields, tool types"),
    ).toBeInTheDocument();
    expect(proxyApi.checkOpenAIResponsesContract).toHaveBeenCalledOnce();
  });

  it("does not replace a checked contract with an older diagnostics snapshot", async () => {
    const user = userEvent.setup();
    vi.mocked(proxyApi.checkOpenAIResponsesContract).mockResolvedValue({
      ...snapshot.contract!,
      status: "drift_detected",
      checkedAt: "2026-10-15T00:00:00Z",
      changedSections: ["top-level fields"],
    });
    const { rerender } = render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.contractTitle");
    await user.click(
      screen.getByRole("button", {
        name: "settings.requestHealth.contractCheck",
      }),
    );
    await screen.findByText("settings.requestHealth.contractStatusDrift");

    rerender(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          contract: { ...snapshot.contract! },
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    expect(
      screen.getByText("settings.requestHealth.contractStatusDrift"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("settings.requestHealth.contractStatusNotChecked"),
    ).not.toBeInTheDocument();
  });

  it.each([
    { status: "drift_detected", badge: "contractStatusDrift" },
    { status: "up_to_date", badge: "contractStatusCurrent" },
  ] as const)(
    "keeps $status and its evidence visible after a failed recheck",
    async ({ status, badge }) => {
      const evidence = {
        ...snapshot.contract!,
        status,
        checkedAt: "2026-10-09T00:00:00Z",
        changedSections: status === "drift_detected" ? ["declarations"] : [],
      };
      const failure = {
        checkedAt: "2026-10-10T00:00:00Z",
        error: "Official reference unavailable",
      };
      vi.mocked(proxyApi.checkOpenAIResponsesContract).mockResolvedValue({
        ...evidence,
        latestCheckFailure: failure,
      });
      const user = userEvent.setup();
      const originalSnapshot = { ...snapshot, contract: evidence };
      const onRefresh = vi.fn();
      const { rerender } = render(
        <RequestHealthPanel
          mode="status"
          snapshot={originalSnapshot}
          isRefreshing={false}
          onRefresh={onRefresh}
        />,
      );
      openDrilldown("settings.requestHealth.contractTitle");
      const card = within(
        screen.getByRole("region", {
          name: "settings.requestHealth.contractTitle",
        }),
      );
      await user.click(
        card.getByRole("button", {
          name: "settings.requestHealth.contractCheck",
        }),
      );

      expect(await card.findByText(failure.error)).toBeVisible();
      // A diagnostics read started before the check finished has the same
      // conclusive timestamp, but is missing the more recent failed attempt.
      rerender(
        <RequestHealthPanel
          mode="status"
          snapshot={{ ...originalSnapshot, contract: { ...evidence } }}
          isRefreshing={false}
          onRefresh={onRefresh}
        />,
      );
      expect(card.getByText(`settings.requestHealth.${badge}`)).toBeVisible();
      expect(
        card.queryByText("settings.requestHealth.contractStatusFailed"),
      ).toBeNull();
      expect(
        card.getByText("settings.requestHealth.contractLatestCheckFailed"),
      ).toBeVisible();
      expect(card.getByText(evidence.checkedAt)).toBeVisible();
      expect(card.getByText(failure.checkedAt)).toBeVisible();
      expect(card.getByText(failure.error)).toBeVisible();
      if (status === "drift_detected") {
        expect(card.getByText("declarations")).toBeVisible();
        expect(
          card.getByText("settings.requestHealth.contractDriftHelp"),
        ).toBeVisible();
      }
    },
  );

  it("shows the latest manual contract failure instead of an older backend error", async () => {
    const user = userEvent.setup();
    vi.mocked(proxyApi.checkOpenAIResponsesContract).mockRejectedValue(
      new Error("current network failure"),
    );
    render(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          contract: {
            ...snapshot.contract!,
            status: "check_failed",
            error: "old network failure",
          },
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.contractTitle");
    await user.click(
      screen.getByRole("button", {
        name: "settings.requestHealth.contractCheck",
      }),
    );

    expect(
      await screen.findByText("current network failure"),
    ).toBeInTheDocument();
    expect(screen.queryByText("old network failure")).not.toBeInTheDocument();
    expect(
      screen.getByText("settings.requestHealth.contractStatusFailed"),
    ).toBeInTheDocument();
  });

  it("clears a failed manual check when Refresh supplies a newer successful contract", async () => {
    const user = userEvent.setup();
    vi.mocked(proxyApi.checkOpenAIResponsesContract).mockRejectedValue(
      new Error("current network failure"),
    );
    const { rerender } = render(
      <RequestHealthPanel
        mode="status"
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );
    openDrilldown("settings.requestHealth.contractTitle");
    await user.click(
      screen.getByRole("button", {
        name: "settings.requestHealth.contractCheck",
      }),
    );
    await screen.findByText("current network failure");
    rerender(
      <RequestHealthPanel
        mode="status"
        snapshot={{
          ...snapshot,
          contract: {
            ...snapshot.contract!,
            status: "up_to_date",
            checkedAt: "2026-10-15T00:00:00Z",
          },
        }}
        isRefreshing={false}
        onRefresh={vi.fn()}
      />,
    );

    expect(
      screen.getByText("settings.requestHealth.contractStatusCurrent"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("settings.requestHealth.contractStatusFailed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("current network failure"),
    ).not.toBeInTheDocument();
  });

  it("uses the shared settings save pipeline when hosted by Settings", async () => {
    const user = userEvent.setup();
    const onSaveConfig = vi.fn(async (config: RequestHealthConfig) => config);
    const onSaved = vi.fn();

    render(
      <RequestHealthPanel
        snapshot={snapshot}
        isRefreshing={false}
        onRefresh={vi.fn()}
        onSaveConfig={onSaveConfig}
        onSaved={onSaved}
      />,
    );

    await user.click(
      screen.getByRole("checkbox", {
        name: "settings.requestHealth.windowsNotificationsEnabled",
      }),
    );
    await user.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );

    await waitFor(() => expect(onSaveConfig).toHaveBeenCalledOnce());
    expect(onSaveConfig).toHaveBeenCalledWith(
      expect.objectContaining({ windowsNotificationsEnabled: false }),
    );
    expect(onSaved).toHaveBeenCalledWith(
      expect.objectContaining({ windowsNotificationsEnabled: false }),
    );
    expect(settingsApi.save).not.toHaveBeenCalled();
    expect(settingsApi.saveRequestHealthConfig).not.toHaveBeenCalled();
  });
});
