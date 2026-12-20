import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import {
  focusManager,
  onlineManager,
  QueryClient,
  QueryClientProvider,
} from "@tanstack/react-query";
import userEvent from "@testing-library/user-event";
import { useContext } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  CodexSessionRecoveryButton,
  StreamRetryHeaderToggle,
} from "@/components/proxy/StreamRetryHeaderToggle";

const {
  patch,
  get,
  query,
  showError,
  showInfo,
  translate,
  invoke,
  cancelQueries,
  setQueryData,
} = vi.hoisted(() => ({
  patch: vi.fn(),
  get: vi.fn(),
  query: vi.fn(),
  showError: vi.fn(),
  showInfo: vi.fn(),
  translate: vi.fn((key: string) => key),
  invoke: vi.fn(),
  cancelQueries: vi.fn(),
  setQueryData: vi.fn(),
}));

vi.mock("sonner", () => ({ toast: { error: showError, info: showInfo } }));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: translate }),
}));

vi.mock("@tanstack/react-query", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@tanstack/react-query")>();
  return {
    ...actual,
    useQueryClient: () =>
      useContext(actual.QueryClientContext) ?? { cancelQueries, setQueryData },
  };
});

vi.mock("@tauri-apps/api/core", () => ({ invoke }));

vi.mock("@/lib/query", () => ({
  useSettingsQuery: query,
}));

vi.mock("@/lib/api", () => ({
  settingsApi: { patch, get },
}));

const settings = {
  enableStreamRetry: false,
  streamRetryMode: "safe" as const,
  streamRetryMaxAttempts: 3,
  language: "en",
};

beforeEach(() => {
  query.mockReturnValue({
    data: settings,
    isLoading: false,
  });
  patch.mockReset();
  patch.mockResolvedValue(undefined);
  get.mockReset();
  get.mockResolvedValue(settings);
  cancelQueries.mockReset();
  cancelQueries.mockResolvedValue(undefined);
  setQueryData.mockReset();
  showError.mockReset();
  showInfo.mockReset();
  translate.mockClear();
  invoke.mockReset();
});

function renderCodexHeader(
  client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  }),
) {
  render(
    <QueryClientProvider client={client}>
      <CodexSessionRecoveryButton />
    </QueryClientProvider>,
  );
  return client;
}

function eligibleRecovery(
  readyCount: number,
  loadableCount = 0,
  detectedCount = readyCount + loadableCount,
) {
  return { detectedCount, loadableCount, readyCount };
}

describe("StreamRetryHeaderToggle", () => {
  it("shows the main-page switch as Off for a disabled legacy setting", () => {
    render(<StreamRetryHeaderToggle />);

    expect(
      screen.getByTestId("stream-retry-header-toggle"),
    ).toBeInTheDocument();
    expect(screen.getByRole("switch")).not.toBeChecked();
    expect(screen.getByText("streamRetry.mode.off")).toBeInTheDocument();
  });

  it("enables safe retries while preserving unrelated settings", async () => {
    const user = userEvent.setup();
    render(<StreamRetryHeaderToggle />);

    await user.click(screen.getByRole("switch"));

    expect(patch).toHaveBeenCalledWith({
      streamRetryMode: "safe",
      enableStreamRetry: true,
    });
  });

  it("reports a failed retry policy save and allows another attempt", async () => {
    patch.mockRejectedValueOnce(new Error("settings write failed"));
    const user = userEvent.setup();
    render(<StreamRetryHeaderToggle />);

    await user.click(screen.getByRole("switch"));

    await waitFor(() =>
      expect(showError).toHaveBeenCalledWith("settings.saveFailedGeneric"),
    );
    expect(screen.getByRole("switch")).not.toBeChecked();
    expect(screen.getByRole("switch")).toBeEnabled();
    expect(setQueryData).not.toHaveBeenCalled();
    await user.click(screen.getByRole("switch"));
    await waitFor(() => expect(patch).toHaveBeenCalledTimes(2));
    expect(showError).toHaveBeenCalledTimes(1);
    expect(setQueryData).toHaveBeenCalledTimes(1);
  });

  it("persists aggressive mode and the compatibility flag together", async () => {
    const user = userEvent.setup();
    render(<StreamRetryHeaderToggle />);

    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.label: streamRetry.mode.off",
      }),
    );
    await user.click(
      screen.getByRole("button", { name: "streamRetry.mode.aggressive" }),
    );

    expect(patch).toHaveBeenCalledWith({
      streamRetryMode: "aggressive",
      enableStreamRetry: true,
    });
    expect(screen.getByRole("slider")).toBeDisabled();
  });

  it("clamps and persists aggressive-mode slider attempts", async () => {
    const user = userEvent.setup();
    query.mockReturnValue({
      data: {
        ...settings,
        enableStreamRetry: true,
        streamRetryMode: "aggressive",
        streamRetryMaxAttempts: 9,
      },
      isLoading: false,
    });
    render(<StreamRetryHeaderToggle />);

    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.label: streamRetry.mode.aggressive",
      }),
    );
    const slider = screen.getByRole("slider");
    expect(slider).toBeEnabled();
    expect(slider).toHaveValue("3");
    fireEvent.change(slider, { target: { value: "1" } });

    expect(patch).toHaveBeenCalledWith({
      streamRetryMaxAttempts: 1,
    });
  });

  it("writes and refreshes the separate unlimited reconnect preference", async () => {
    const user = userEvent.setup();
    const aggressive = {
      ...settings,
      enableStreamRetry: true,
      streamRetryMode: "aggressive",
      streamRetryUnlimitedReconnects: false,
    };
    query.mockReturnValue({ data: aggressive, isLoading: false });
    get.mockResolvedValue({
      ...aggressive,
      streamRetryUnlimitedReconnects: true,
    });
    render(<StreamRetryHeaderToggle />);

    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.label: streamRetry.mode.aggressive",
      }),
    );
    const control = screen.getByRole("switch", {
      name: "streamRetry.unlimitedReconnects",
    });
    expect(control).not.toBeChecked();
    await user.click(control);

    expect(patch).toHaveBeenCalledWith({
      streamRetryUnlimitedReconnects: true,
    });
    await waitFor(() =>
      expect(setQueryData).toHaveBeenCalledWith(["settings"], {
        ...aggressive,
        streamRetryUnlimitedReconnects: true,
      }),
    );
    expect(screen.getByRole("slider")).toHaveValue("3");
  });

  it("opens live activity from the main-page control", async () => {
    const user = userEvent.setup();
    const openActivity = vi.fn();
    render(<StreamRetryHeaderToggle onOpenActivity={openActivity} />);

    await user.click(
      screen.getByRole("button", { name: "streamRetry.activity.open" }),
    );

    expect(openActivity).toHaveBeenCalledOnce();
  });

  it("only checks for interrupted Codex turns on the Codex header", () => {
    render(<StreamRetryHeaderToggle />);

    expect(invoke).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      }),
    ).not.toBeInTheDocument();
  });

  it("shows an explicit empty recovery state when no turns are eligible", async () => {
    const eligibility = { count: 0, complete: true };
    invoke.mockResolvedValue(eligibility);
    const client = renderCodexHeader();

    await waitFor(() =>
      expect(client.getQueryData(["codexUsageLimitResumeCount"])).toEqual(
        eligibility,
      ),
    );
    expect(invoke).toHaveBeenCalledWith("get_codex_usage_limit_resume_count");
    expect(
      screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.emptyAction",
      }),
    ).toBeDisabled();
    expect(
      screen.getByTestId("codex-usage-limit-resume-status-text"),
    ).toHaveTextContent("streamRetry.usageLimitResume.emptyStatus");
    expect(
      screen.getByTestId("codex-usage-limit-refresh-button"),
    ).toBeEnabled();
  });

  it("keeps the last verified count visible while a newly visible ribbon refreshes", async () => {
    let resolveRefresh!: (value: { count: number; complete: boolean }) => void;
    const refresh = new Promise<{ count: number; complete: boolean }>(
      (resolve) => {
        resolveRefresh = resolve;
      },
    );
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockReturnValueOnce(refresh);
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = render(
      <QueryClientProvider client={client}>
        <CodexSessionRecoveryButton visible />
      </QueryClientProvider>,
    );

    try {
      const button = await screen.findByTestId(
        "codex-usage-limit-resume-button",
      );
      await waitFor(() => expect(button).toBeEnabled());
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent("2");

      view.rerender(
        <QueryClientProvider client={client}>
          <CodexSessionRecoveryButton visible={false} />
        </QueryClientProvider>,
      );
      view.rerender(
        <QueryClientProvider client={client}>
          <CodexSessionRecoveryButton visible />
        </QueryClientProvider>,
      );

      await waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));
      const refreshedButton = screen.getByTestId(
        "codex-usage-limit-resume-button",
      );
      await waitFor(() => expect(refreshedButton).toBeDisabled());
      expect(refreshedButton).toHaveAccessibleName(
        "streamRetry.usageLimitResume.action",
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^2$/);
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.scanComplete");
      fireEvent.click(refreshedButton);
      expect(invoke).not.toHaveBeenCalledWith("resume_codex_recoverable_turns");

      resolveRefresh({ count: 0, complete: true });
      await waitFor(() =>
        expect(refreshedButton).toHaveAccessibleName(
          "streamRetry.usageLimitResume.emptyAction",
        ),
      );
      expect(refreshedButton).toBeDisabled();
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^0$/);
    } finally {
      view.unmount();
      client.clear();
    }
  });

  it("waits for a fresh Desktop scan and count read when Refresh is clicked", async () => {
    let finishScan!: () => void;
    const scan = new Promise<void>((resolve) => {
      finishScan = resolve;
    });
    const refreshedCount = {
      count: 3,
      complete: true,
      bulkRecovery: eligibleRecovery(3),
    };
    let finishRead!: (value: typeof refreshedCount) => void;
    const read = new Promise<typeof refreshedCount>((resolve) => {
      finishRead = resolve;
    });
    invoke
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        bulkRecovery: eligibleRecovery(1),
      })
      .mockReturnValueOnce(scan)
      .mockReturnValueOnce(read);
    renderCodexHeader();

    const resume = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    expect(count).toHaveTextContent("1");
    act(() => {
      fireEvent.click(refresh);
      fireEvent.click(refresh);
      fireEvent.click(resume);
    });
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
    ]);
    expect(refresh).toBeDisabled();
    expect(resume).toBeDisabled();
    expect(resume).toHaveAccessibleName(
      "streamRetry.usageLimitResume.checking",
    );
    expect(count).toHaveTextContent("…");

    await act(async () => finishScan());
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
      ["get_codex_usage_limit_resume_count"],
    ]);
    expect(resume).toBeDisabled();
    expect(count).toHaveTextContent("…");

    await act(async () => finishRead(refreshedCount));
    await waitFor(() => expect(count).toHaveTextContent("3"));
    expect(refresh).toBeEnabled();
    expect(resume).toBeEnabled();
  });

  it("allows Refresh during a pending count read and ignores its late result", async () => {
    let finishInitialRead!: (value: {
      count: number;
      complete: boolean;
    }) => void;
    const initialRead = new Promise<{ count: number; complete: boolean }>(
      (resolve) => {
        finishInitialRead = resolve;
      },
    );
    invoke
      .mockReturnValueOnce(initialRead)
      .mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      });
    renderCodexHeader();

    const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
    expect(refresh).toBeEnabled();
    await act(async () => fireEvent.click(refresh));
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    await waitFor(() => expect(count).toHaveTextContent("2"));
    await act(async () => finishInitialRead({ count: 0, complete: true }));
    expect(count).toHaveTextContent("2");
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
      ["get_codex_usage_limit_resume_count"],
    ]);
  });

  it("retries a failed manual scan through the primary Check again button", async () => {
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockRejectedValueOnce(new Error("internal native scan error"))
      .mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        bulkRecovery: eligibleRecovery(1),
      });
    const user = userEvent.setup();
    renderCodexHeader();

    const resume = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    await user.click(refresh);
    await waitFor(() =>
      expect(resume).toHaveAccessibleName(
        "streamRetry.usageLimitResume.unavailable",
      ),
    );
    expect(count).toHaveTextContent("…");
    expect(resume).toBeEnabled();
    expect(refresh).toBeEnabled();
    expect(
      screen.getByTestId("codex-usage-limit-resume-status-text"),
    ).toHaveTextContent("streamRetry.usageLimitResume.unavailableStatus");
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
    ]);
    expect(
      screen.queryByText("internal native scan error"),
    ).not.toBeInTheDocument();

    await user.click(resume);
    await waitFor(() => expect(count).toHaveTextContent("1"));
    expect(resume).toBeEnabled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
      ["get_codex_usage_limit_resume_count"],
    ]);
  });

  it.each([
    ["scanTimedOut", "scanTimedOut"],
    ["Timed out waiting for the Codex recovery scan", "scanTimedOut"],
    ["observerStopped", "observerStopped"],
    ["Codex recovery observer stopped", "observerStopped"],
    ["observerUnavailable", "observerUnavailable"],
    ["Codex recovery observer is unavailable", "observerUnavailable"],
    ["desktopConnecting", "desktopConnecting"],
    ["desktopNotLinked", "desktopNotLinked"],
    ["desktopNotRunning", "desktopNotRunning"],
  ])(
    "explains a Refresh error (%s) without exposing the old count",
    async (error, reason) => {
      invoke
        .mockResolvedValueOnce({
          count: 2,
          complete: true,
          bulkRecovery: eligibleRecovery(2),
        })
        .mockRejectedValueOnce(error);
      const user = userEvent.setup();
      renderCodexHeader();

      const resume = await screen.findByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      });
      const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
      await user.click(refresh);
      await waitFor(() =>
        expect(
          screen.getByTestId("codex-usage-limit-resume-status-text"),
        ).toHaveTextContent(
          `streamRetry.usageLimitResume.errors.${reason}.status`,
        ),
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^…$/);
      expect(
        screen.getByTestId("codex-usage-limit-resume-status"),
      ).toHaveAttribute(
        "title",
        `streamRetry.usageLimitResume.errors.${reason}.description`,
      );
      expect(resume).toBeEnabled();
      expect(resume).toHaveAccessibleName(
        "streamRetry.usageLimitResume.unavailable",
      );
      expect(refresh).toBeEnabled();
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
        ["refresh_codex_usage_limit_resume_count"],
      ]);

      await user.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        screen.getByText(
          `streamRetry.usageLimitResume.errors.${reason}.description`,
        ),
      ).toBeVisible();
      expect(
        screen.queryByText(error, { exact: true }),
      ).not.toBeInTheDocument();
    },
  );

  it.each([
    "desktopNotRunning",
    "desktopNotLinked",
    "desktopConnecting",
    "observerUnavailable",
  ])("shows the polled %s reason and recheck guidance", async (reason) => {
    invoke.mockResolvedValueOnce({
      count: 0,
      complete: false,
      scanState: "unverified",
      scanError: reason,
    });
    const user = userEvent.setup();
    renderCodexHeader();

    const status = `streamRetry.usageLimitResume.errors.${reason}.status`;
    const description = `streamRetry.usageLimitResume.errors.${reason}.description`;
    await waitFor(() =>
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent(status),
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-status"),
    ).toHaveAttribute("title", description);
    expect(screen.getByTestId("codex-usage-limit-resume-button")).toBeEnabled();
    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(screen.getByText(description)).toBeVisible();
    expect(invoke.mock.calls).toEqual([["get_codex_usage_limit_resume_count"]]);
  });

  it("keeps recovery and open actions available alongside a polled scan error", async () => {
    invoke.mockResolvedValueOnce({
      count: 1,
      bulkRecovery: eligibleRecovery(1),
      interruptedCount: 1,
      savedInterruptedHeads: [
        {
          threadId: "00000000-0000-4000-8000-000000000001",
          turnId: "10000000-0000-4000-8000-000000000001",
        },
      ],
      proxyFailureCount: 1,
      complete: false,
      scanState: "unverified",
      scanError: "observerUnavailable",
    });
    const user = userEvent.setup();
    renderCodexHeader();

    expect(
      await screen.findByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      }),
    ).toBeEnabled();
    expect(
      screen.queryByRole("button", {
        name: "streamRetry.usageLimitResume.proxyFailureOpenAction",
      }),
    ).not.toBeInTheDocument();
    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.details",
      }),
    );
    const details = within(screen.getByRole("dialog"));
    expect(
      details.getByRole("button", {
        name: "streamRetry.usageLimitResume.proxyFailureOpenAction",
      }),
    ).toBeEnabled();
    expect(
      details.getByRole("button", {
        name: "streamRetry.usageLimitResume.interruptedOpenAction",
      }),
    ).toBeEnabled();
    expect(
      details.getByText(
        "streamRetry.usageLimitResume.errors.observerUnavailable.description",
      ),
    ).toBeVisible();
  });

  it("keeps a newer manual error until polling returns a current reason", async () => {
    vi.useFakeTimers();
    const unverified = { count: 0, complete: false, scanState: "unverified" };
    const staleCount = { ...unverified, scanError: "desktopNotLinked" };
    let finishEarlierRead!: (value: typeof staleCount) => void;
    const earlierRead = new Promise<typeof staleCount>((resolve) => {
      finishEarlierRead = resolve;
    });
    invoke
      .mockResolvedValueOnce(staleCount)
      .mockReturnValueOnce(earlierRead)
      .mockRejectedValueOnce("desktopNotRunning");
    const client = renderCodexHeader();
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });
    const status = screen.getByTestId("codex-usage-limit-resume-status-text");
    const expectReason = (reason: string) =>
      expect(status).toHaveTextContent(
        `streamRetry.usageLimitResume.errors.${reason}.status`,
      );

    try {
      await advance(20);
      expectReason("desktopNotLinked");
      await advance(5_000);
      expect(invoke).toHaveBeenCalledTimes(2);

      await act(async () =>
        fireEvent.click(screen.getByTestId("codex-usage-limit-refresh-button")),
      );
      expectReason("desktopNotRunning");
      await act(async () => finishEarlierRead(staleCount));
      await advance(20);
      expectReason("desktopNotRunning");

      invoke.mockResolvedValueOnce({
        ...unverified,
        scanError: "desktopConnecting",
      });
      await advance(5_000);
      expectReason("desktopConnecting");

      invoke.mockResolvedValueOnce(unverified);
      await advance(5_000);
      expect(status).toHaveTextContent(
        "streamRetry.usageLimitResume.observerWaitingStatus",
      );
    } finally {
      cleanup();
      client.clear();
      vi.useRealTimers();
    }
  });

  it("rechecks verified counts when the backend has no manual scan command", async () => {
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockRejectedValueOnce(
        "Command refresh_codex_usage_limit_resume_count not found",
      )
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        bulkRecovery: eligibleRecovery(1),
      })
      .mockResolvedValueOnce({ count: 0, complete: true });
    const user = userEvent.setup();
    renderCodexHeader();

    const resume = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    await user.click(refresh);
    await waitFor(() => expect(count).toHaveTextContent(/^1$/));
    expect(resume).toBeEnabled();

    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      screen.getByText(
        "streamRetry.usageLimitResume.errors.refreshUnsupported.description",
      ),
    ).toBeVisible();
    await user.keyboard("{Escape}");
    await user.click(refresh);
    await waitFor(() => expect(count).toHaveTextContent(/^0$/));
    expect(resume).toBeDisabled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
      ["get_codex_usage_limit_resume_count"],
      ["get_codex_usage_limit_resume_count"],
    ]);
  });

  it.each([
    { reason: "failed", complete: true, readyCount: 3 },
    { reason: "scanTimedOut", complete: true, readyCount: 3 },
    { reason: "observerStopped", complete: true, readyCount: 3 },
    { reason: "observerUnavailable", complete: true, readyCount: 3 },
    { reason: "desktopConnecting", complete: true, readyCount: 3 },
    { reason: "desktopNotLinked", complete: true, readyCount: 3 },
    { reason: "desktopNotRunning", complete: true, readyCount: 3 },
    { reason: "scanTimedOut", complete: false, readyCount: 3 },
    { reason: "observerUnavailable", complete: false, readyCount: 0 },
  ])(
    "keeps the $reason warning until a fresh background scan receipt (complete=$complete, count=$readyCount)",
    async ({ reason, complete, readyCount }) => {
      vi.useFakeTimers();
      const cachedCount = {
        count: 2,
        bulkRecovery: eligibleRecovery(2),
        complete: true,
        scanVerifiedAtMs: Date.now(),
      };
      let finishEarlierRead!: (value: typeof cachedCount) => void;
      const earlierRead = new Promise<typeof cachedCount>((resolve) => {
        finishEarlierRead = resolve;
      });
      invoke
        .mockResolvedValueOnce(cachedCount)
        .mockReturnValueOnce(earlierRead)
        .mockRejectedValueOnce(reason);
      const client = renderCodexHeader();
      const advance = (milliseconds: number) =>
        act(async () => {
          await vi.advanceTimersByTimeAsync(milliseconds);
        });
      const count = screen.getByTestId("codex-usage-limit-resume-count");
      const resume = screen.getByTestId("codex-usage-limit-resume-button");
      const status = screen.getByTestId("codex-usage-limit-resume-status-text");
      const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
      const expectFailure = (readyCount: number | null = null) => {
        expect(status).toHaveTextContent(
          reason === "failed"
            ? "streamRetry.usageLimitResume.unavailableStatus"
            : `streamRetry.usageLimitResume.errors.${reason}.status`,
        );
        expect(count).toHaveTextContent(String(readyCount ?? "…"));
        expect(resume).toHaveAccessibleName(
          readyCount === null
            ? "streamRetry.usageLimitResume.unavailable"
            : "streamRetry.usageLimitResume.action",
        );
        expect(resume).toBeEnabled();
      };

      try {
        await advance(20);
        expect(count).toHaveTextContent("2");
        await advance(5_000);
        expect(invoke).toHaveBeenCalledTimes(2);
        expect(count).toHaveTextContent(/^2$/);
        expect(status).toHaveTextContent(
          "streamRetry.usageLimitResume.scanComplete",
        );
        expect(resume).toBeDisabled();

        await act(async () => fireEvent.click(refresh));
        expectFailure();
        expect(refresh).toBeEnabled();

        await advance(20);
        await act(async () =>
          finishEarlierRead({
            count: 9,
            bulkRecovery: eligibleRecovery(9),
            complete: true,
            scanVerifiedAtMs: Date.now(),
          }),
        );
        await advance(20);
        expectFailure();

        // Fresh responses to the count IPC re-check ticket eligibility even
        // when the scan receipt is old or missing. Neither clears the warning.
        invoke.mockResolvedValueOnce(cachedCount);
        await advance(5_000);
        expectFailure(2);

        invoke.mockResolvedValueOnce({
          ...cachedCount,
          count: 1,
          bulkRecovery: eligibleRecovery(1),
          complete: false,
        });
        await advance(5_000);
        expectFailure(1);

        invoke.mockResolvedValueOnce({
          count: 1,
          complete: false,
          bulkRecovery: eligibleRecovery(1),
        });
        await advance(5_000);
        expectFailure(1);

        invoke.mockResolvedValueOnce({
          count: readyCount,
          bulkRecovery: eligibleRecovery(readyCount),
          complete,
          scanVerifiedAtMs: Date.now(),
        });
        await advance(5_000);
        if (readyCount > 0) {
          expect(count).toHaveTextContent(String(readyCount));
          expect(resume).toBeEnabled();
          expect(status).toHaveTextContent(
            complete
              ? "streamRetry.usageLimitResume.scanComplete"
              : "streamRetry.usageLimitResume.scanPartial",
          );
        } else {
          expect(count).toHaveTextContent(/^…$/);
          expect(resume).toBeDisabled();
          expect(status).toHaveTextContent(
            "streamRetry.usageLimitResume.partialEmptyStatus",
          );
        }

        invoke.mockResolvedValueOnce({
          count: 1,
          complete: false,
          bulkRecovery: eligibleRecovery(1),
        });
        await advance(5_000);
        expect(count).toHaveTextContent("1");
        expect(resume).toBeEnabled();
        expect(
          invoke.mock.calls.filter(([command]) =>
            command.startsWith("refresh_"),
          ),
        ).toEqual([["refresh_codex_usage_limit_resume_count"]]);
      } finally {
        cleanup();
        client.clear();
        vi.useRealTimers();
      }
    },
  );

  it("keeps freshly revalidated chats actionable after a manual scan times out", async () => {
    vi.useFakeTimers();
    invoke
      .mockResolvedValueOnce({
        count: 2,
        bulkRecovery: eligibleRecovery(2),
        complete: true,
        scanVerifiedAtMs: Date.now(),
      })
      .mockRejectedValueOnce("scanTimedOut")
      .mockResolvedValueOnce({
        count: 1,
        bulkRecovery: eligibleRecovery(1),
        complete: false,
        scanState: "unverified",
      })
      .mockResolvedValueOnce({
        candidateCount: 1,
        submitted: 1,
        deferred: 0,
        skipped: 0,
        uncertain: 0,
      })
      .mockResolvedValueOnce({
        count: 0,
        complete: false,
        scanState: "unverified",
      });
    const client = renderCodexHeader();
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    const resume = screen.getByTestId("codex-usage-limit-resume-button");
    const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
    const status = screen.getByTestId("codex-usage-limit-resume-status-text");
    const timeoutStatus =
      "streamRetry.usageLimitResume.errors.scanTimedOut.status";

    try {
      await advance(20);
      expect(count).toHaveTextContent(/^2$/);
      await act(async () => fireEvent.click(refresh));
      expect(status).toHaveTextContent(timeoutStatus);
      expect(count).toHaveTextContent(/^…$/);
      expect(resume).toHaveAccessibleName(
        "streamRetry.usageLimitResume.unavailable",
      );

      // Flush the failed scan's query notification before advancing the next
      // poll; it can reschedule the interval when polling resumes.
      await advance(20);
      await advance(5_000);
      expect(invoke).toHaveBeenNthCalledWith(
        3,
        "get_codex_usage_limit_resume_count",
      );
      expect(status).toHaveTextContent(timeoutStatus);
      expect(count).toHaveTextContent(/^1$/);
      expect(resume).toHaveAccessibleName(
        "streamRetry.usageLimitResume.action",
      );
      expect(resume).toBeEnabled();

      await act(async () => fireEvent.click(resume));
      await advance(20);
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
        ["refresh_codex_usage_limit_resume_count"],
        ["get_codex_usage_limit_resume_count"],
        ["resume_codex_recoverable_turns"],
        ["get_codex_usage_limit_resume_count"],
      ]);
      expect(count).toHaveTextContent(/^…$/);
      expect(resume).toHaveAccessibleName(
        "streamRetry.usageLimitResume.unavailable",
      );
    } finally {
      cleanup();
      client.clear();
      vi.useRealTimers();
    }
  });

  it("reports unavailable recovery storage if the count read fails after a scan", async () => {
    const storageError = "Codex continuation evidence storage is unavailable";
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(storageError);
    const user = userEvent.setup();
    renderCodexHeader();

    const resume = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    const refresh = screen.getByTestId("codex-usage-limit-refresh-button");
    await user.click(refresh);
    await waitFor(() =>
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent(
        "streamRetry.usageLimitResume.errors.evidenceStorageUnavailable.status",
      ),
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveTextContent("…");
    expect(resume).toHaveAccessibleName(
      "streamRetry.usageLimitResume.unavailable",
    );
    expect(resume).toBeEnabled();
    expect(refresh).toBeEnabled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["refresh_codex_usage_limit_resume_count"],
      ["get_codex_usage_limit_resume_count"],
    ]);
    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      screen.getByText(
        "streamRetry.usageLimitResume.errors.evidenceStorageUnavailable.description",
      ),
    ).toBeVisible();
    expect(screen.queryByText(storageError)).not.toBeInTheDocument();
  });

  it("exposes the live ready count and explains why an empty scan is safe", async () => {
    invoke.mockResolvedValue({ count: 0, complete: true });
    const user = userEvent.setup();
    renderCodexHeader();

    await waitFor(() =>
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent("0"),
    );
    expect(screen.getByTestId("codex-usage-limit-resume-control")).toHaveClass(
      "h-full",
      "py-2",
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveAccessibleName("streamRetry.usageLimitResume.countLabel");
    expect(
      screen.queryByTestId("codex-usage-limit-interrupted-count"),
    ).not.toBeInTheDocument();

    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.details",
      }),
    );
    expect(
      screen.getByText("streamRetry.usageLimitResume.zeroDetails"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("streamRetry.usageLimitResume.detailsDescription"),
    ).toBeInTheDocument();
  });

  it.each([
    { complete: true, scanState: "complete", readyCount: "0" },
    { complete: false, scanState: "partial", readyCount: "…" },
  ])(
    "shows interrupted chats and native Play guidance for a $scanState scan without batch candidates",
    async ({ complete, scanState, readyCount }) => {
      invoke.mockResolvedValue({
        count: 0,
        interruptedCount: 3,
        complete,
        scanState,
      });
      const user = userEvent.setup();
      renderCodexHeader();

      expect(
        await screen.findByTestId("codex-usage-limit-interrupted-count"),
      ).toBeVisible();
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.interruptedStatus",
        { count: 3 },
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(readyCount);
      expect(
        screen.queryByTestId("codex-usage-limit-resume-button"),
      ).not.toBeInTheDocument();
      expect(
        screen.getByText("streamRetry.usageLimitResume.nativePlayAction"),
      ).toBeVisible();
      expect(
        screen.getByTestId("codex-usage-limit-refresh-button"),
      ).toBeEnabled();
      const statusKey = complete ? "emptyStatus" : "partialEmptyStatus";
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent(`streamRetry.usageLimitResume.${statusKey}`);

      const details = screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.details",
      });
      expect(details).toHaveAccessibleDescription(
        "streamRetry.usageLimitResume.nativePlayHelp",
      );
      await user.click(details);
      expect(
        screen.getByText("streamRetry.usageLimitResume.interruptedLabel")
          .parentElement,
      ).toHaveTextContent("3");
      expect(
        within(screen.getByRole("dialog")).getByText(
          "streamRetry.usageLimitResume.nativePlayHelp",
        ),
      ).toBeVisible();
      expect(invoke).not.toHaveBeenCalledWith("resume_codex_recoverable_turns");
    },
  );

  it("retries all eligible saved, interrupted and usage-limited chats in one command", async () => {
    const interruptedHeads = Array.from({ length: 6 }, (_, index) => ({
      threadId: `00000000-0000-4000-8000-00000000000${index + 1}`,
      turnId: `10000000-0000-4000-8000-00000000000${index + 1}`,
      readAtMs: 10_000 + index,
    }));
    const eligibility = {
      count: 2,
      bulkRecovery: eligibleRecovery(8, 3, 12),
      interruptedCount: 9,
      interruptedHeads,
      complete: true,
    };
    const result = {
      candidateCount: 11,
      submitted: 10,
      deferred: 0,
      skipped: 1,
      uncertain: 0,
    };
    invoke
      .mockResolvedValueOnce(eligibility)
      .mockResolvedValueOnce(result)
      .mockResolvedValue(eligibility);
    const user = userEvent.setup();
    renderCodexHeader();

    const action = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveTextContent(/^12$/);
    expect(
      screen.getByText("streamRetry.usageLimitResume.bulkCounts.detected"),
    ).toBeVisible();
    const counts = within(screen.getByTestId("codex-bulk-recovery-counts"));
    expect(
      counts.getByText("streamRetry.usageLimitResume.bulkCounts.eligible"),
    ).toBeVisible();
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.bulkCounts.eligible",
      { count: 11 },
    );
    expect(
      counts.queryByText("streamRetry.usageLimitResume.bulkCounts.loadable"),
    ).not.toBeInTheDocument();
    expect(
      counts.queryByText("streamRetry.usageLimitResume.bulkCounts.unconfirmed"),
    ).not.toBeInTheDocument();
    expect(invoke.mock.calls).toEqual([["get_codex_usage_limit_resume_count"]]);
    expect(action).toBeEnabled();
    await user.click(action);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("resume_codex_recoverable_turns"),
    );
    expect(showInfo).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.result",
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.result",
      {
        ...result,
        desktopUnavailable: undefined,
      },
    );
  });

  it.each([
    { detected: 6, ready: 1, loadable: 2 },
    { detected: 0, ready: 0, loadable: 0 },
  ])(
    "shows unconfirmed saved chats separately with $detected detected",
    async ({ detected, ready, loadable }) => {
      invoke.mockResolvedValue({
        count: 0,
        bulkRecovery: eligibleRecovery(ready, loadable, detected),
        interruptedCount: 2,
        savedInterruptedUnconfirmedCount: 2,
        complete: true,
      });
      const user = userEvent.setup();
      renderCodexHeader();

      const counts = within(
        await screen.findByTestId("codex-bulk-recovery-counts"),
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(String(detected));
      expect(
        counts.getByText("streamRetry.usageLimitResume.bulkCounts.unconfirmed"),
      ).toBeVisible();
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.bulkCounts.unconfirmed",
        { count: 2 },
      );
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.bulkCounts.eligible",
        { count: ready + loadable },
      );
      const action = screen.getByTestId("codex-usage-limit-resume-button");
      if (ready + loadable > 0) {
        expect(action).toBeEnabled();
      } else {
        expect(action).toBeDisabled();
      }

      await user.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        within(screen.getByRole("dialog")).getByText(
          "streamRetry.usageLimitResume.savedInterruptedUnconfirmed",
        ),
      ).toBeVisible();
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
      ]);
    },
  );

  it("shows unconfirmed saved chats while the detected total is pending", async () => {
    invoke.mockResolvedValue({
      count: 0,
      bulkRecovery: eligibleRecovery(0),
      interruptedCount: 2,
      savedInterruptedUnconfirmedCount: 2,
      complete: false,
      scanState: "partial",
    });
    renderCodexHeader();

    const counts = within(
      await screen.findByTestId("codex-bulk-recovery-counts"),
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveTextContent("…");
    expect(
      counts.queryByText("streamRetry.usageLimitResume.bulkCounts.eligible"),
    ).not.toBeInTheDocument();
    expect(
      counts.getByText("streamRetry.usageLimitResume.bulkCounts.unconfirmed"),
    ).toBeVisible();
    expect(
      screen.getByTestId("codex-usage-limit-resume-button"),
    ).toBeDisabled();
  });

  it.each([0, 1])(
    "only enables detected saved-only chats when loadable (loadable=%s)",
    async (loadableCount) => {
      invoke.mockResolvedValue({
        count: 0,
        bulkRecovery: eligibleRecovery(0, loadableCount, 2),
        complete: true,
      });
      renderCodexHeader();

      await screen.findByTestId("codex-bulk-recovery-counts");
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^2$/);
      const action = screen.getByTestId("codex-usage-limit-resume-button");
      if (loadableCount) {
        expect(action).toBeEnabled();
      } else {
        expect(action).toBeDisabled();
      }
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
      ]);
    },
  );

  it("keeps the interruption list available for detected chats outside the eligible batch", async () => {
    const ready = {
      threadId: "00000000-0000-4000-8000-000000000101",
      turnId: "10000000-0000-4000-8000-000000000101",
      readAtMs: 10_001,
    };
    const passive = {
      threadId: "00000000-0000-4000-8000-000000000102",
      turnId: "10000000-0000-4000-8000-000000000102",
    };
    const eligibility = {
      count: 0,
      bulkRecovery: eligibleRecovery(1, 0, 2),
      interruptedCount: 2,
      interruptedHeads: [ready],
      openInterruptedHeads: [passive],
      complete: true,
    };
    invoke
      .mockResolvedValueOnce(eligibility)
      .mockResolvedValueOnce({
        candidateCount: 1,
        submitted: 1,
        deferred: 0,
        skipped: 0,
        uncertain: 0,
      })
      .mockResolvedValue(eligibility);
    const user = userEvent.setup();
    renderCodexHeader();

    const list = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.details",
    });
    await user.click(list);
    expect(
      within(screen.getByRole("dialog")).getAllByRole("button", {
        name: "streamRetry.usageLimitResume.interruptedOpenAction",
      }),
    ).toHaveLength(2);

    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      }),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("resume_codex_recoverable_turns"),
    );
  });

  it("labels only verified heads as ready when passive interruptions raise the total", async () => {
    const ready = {
      threadId: "00000000-0000-4000-8000-000000000105",
      turnId: "10000000-0000-4000-8000-000000000105",
      readAtMs: 10_004,
    };
    const passive = Array.from({ length: 5 }, (_, index) => ({
      threadId: `00000000-0000-4000-8000-00000000010${6 + index}`,
      turnId: `10000000-0000-4000-8000-00000000010${6 + index}`,
    }));
    invoke.mockResolvedValue({
      count: 0,
      interruptedCount: 6,
      interruptedHeads: [ready],
      openInterruptedHeads: passive,
      complete: true,
    });
    renderCodexHeader();

    expect(
      await screen.findByTestId("codex-usage-limit-interrupted-count"),
    ).toHaveTextContent("streamRetry.usageLimitResume.interruptedStatus");
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.interruptedStatus",
      { count: 6 },
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-status-text"),
    ).toHaveTextContent(
      "streamRetry.usageLimitResume.interruptedReadyStatusOne",
    );
    expect(
      screen.getByText("streamRetry.usageLimitResume.nativePlayAction"),
    ).toBeVisible();
  });

  it("does not show Play guidance when every open interruption is ready", async () => {
    const ready = {
      threadId: "00000000-0000-4000-8000-000000000106",
      turnId: "10000000-0000-4000-8000-000000000106",
      readAtMs: 10_005,
    };
    invoke.mockResolvedValue({
      count: 0,
      interruptedCount: 1,
      interruptedHeads: [ready],
      openInterruptedHeads: [ready],
      complete: true,
    });
    renderCodexHeader();

    await screen.findByTestId("codex-usage-limit-interrupted-count");
    expect(
      screen.queryByText("streamRetry.usageLimitResume.nativePlayAction"),
    ).not.toBeInTheDocument();
  });

  it.each([1, 2])(
    "counts passive and saved interruptions once per thread with backend count %i",
    async (interruptedCount) => {
      const passive = {
        threadId: "00000000-0000-4000-8000-000000000107",
        turnId: "10000000-0000-4000-8000-000000000107",
      };
      const saved = {
        threadId: "00000000-0000-4000-8000-000000000108",
        turnId: "10000000-0000-4000-8000-000000000108",
      };
      invoke
        .mockResolvedValueOnce({
          count: 0,
          interruptedCount,
          openInterruptedHeads: [passive],
          savedInterruptedHeads: [
            { ...passive, turnId: "10000000-0000-4000-8000-000000000109" },
            saved,
          ],
          complete: true,
        })
        .mockResolvedValueOnce(true);
      const user = userEvent.setup();
      renderCodexHeader();

      expect(
        await screen.findByTestId("codex-usage-limit-interrupted-count"),
      ).toHaveTextContent("streamRetry.usageLimitResume.interruptedStatus");
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.interruptedStatus",
        { count: 2 },
      );
      await user.click(screen.getByTestId("codex-usage-limit-details-button"));
      const list = screen.getByRole("list", {
        name: "streamRetry.usageLimitResume.interruptedLabel",
      });
      const buttons = within(list).getAllByRole("button");
      expect(buttons).toHaveLength(2);
      await user.click(buttons[0]);
      expect(invoke).toHaveBeenCalledWith(
        "open_codex_interrupted_chat",
        passive,
      );
    },
  );

  it("keeps an unverified observer visible while scanning saved interruptions", async () => {
    invoke.mockResolvedValue({
      count: 0,
      complete: false,
      scanState: "unverified",
      savedInterruptedScanInProgress: true,
    });
    const user = userEvent.setup();
    renderCodexHeader();
    await screen.findByText(
      "streamRetry.usageLimitResume.observerWaitingStatus",
    );
    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      screen.getByText("streamRetry.usageLimitResume.observerWaitingScan"),
    ).toBeVisible();
  });

  it("reports an unavailable saved interruption read without disabling live recovery", async () => {
    const ready = {
      threadId: "00000000-0000-4000-8000-000000000103",
      turnId: "10000000-0000-4000-8000-000000000103",
      readAtMs: 10_002,
    };
    invoke.mockResolvedValue({
      count: 0,
      bulkRecovery: eligibleRecovery(1),
      interruptedCount: 1,
      interruptedHeads: [ready],
      savedInterruptedUnavailable: true,
      complete: true,
    });
    const user = userEvent.setup();
    renderCodexHeader();

    const action = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    expect(action).toBeEnabled();
    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.details",
      }),
    );
    expect(
      screen.getByText(
        "streamRetry.usageLimitResume.savedInterruptedUnavailable",
      ),
    ).toBeVisible();
    expect(
      within(screen.getByRole("dialog")).getByText(
        "streamRetry.usageLimitResume.scanPartial",
      ),
    ).toBeVisible();
  });

  it("shows a localized version mismatch when bulk recovery is unsupported", async () => {
    const head = {
      threadId: "00000000-0000-4000-8000-000000000104",
      turnId: "10000000-0000-4000-8000-000000000104",
      readAtMs: 10_003,
    };
    invoke
      .mockResolvedValueOnce({
        count: 0,
        bulkRecovery: eligibleRecovery(1),
        interruptedCount: 1,
        interruptedHeads: [head],
        complete: true,
      })
      .mockRejectedValueOnce("Command resume_codex_recoverable_turns not found")
      .mockResolvedValue({
        count: 0,
        bulkRecovery: eligibleRecovery(1),
        interruptedCount: 1,
        interruptedHeads: [head],
        complete: true,
      });
    const user = userEvent.setup();
    renderCodexHeader();
    await user.click(
      await screen.findByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      }),
    );

    await waitFor(() =>
      expect(showError).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.errors.bulkResumeUnsupported.status",
        {
          description:
            "streamRetry.usageLimitResume.errors.bulkResumeUnsupported.description",
        },
      ),
    );
    await user.click(
      screen.getByRole("button", {
        name: "streamRetry.usageLimitResume.details",
      }),
    );
    expect(
      screen.getByText(
        "streamRetry.usageLimitResume.errors.bulkResumeUnsupported.description",
      ),
    ).toBeVisible();
  });

  it("opens a saved interrupted chat from the details list when it has no live head", async () => {
    const saved = {
      threadId: "00000000-0000-4000-8000-000000000001",
      turnId: "10000000-0000-4000-8000-000000000001",
    };
    invoke
      .mockResolvedValueOnce({
        count: 0,
        interruptedCount: 1,
        savedInterruptedHeads: [saved],
        complete: true,
      })
      .mockResolvedValueOnce(true);
    const user = userEvent.setup();
    renderCodexHeader();

    const list = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.interruptedListAction",
    });
    await user.click(list);
    const dialog = within(screen.getByRole("dialog"));
    const open = dialog.getByRole("button", {
      name: "streamRetry.usageLimitResume.interruptedOpenAction",
    });
    expect(open).toBeEnabled();
    await user.click(open);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("open_codex_interrupted_chat", saved),
    );
  });

  it("opens UUIDv7 Codex thread ids from the details list", async () => {
    const saved = {
      threadId: "019cc369-bd7c-7891-8e2f-7a5b6c4d3e2f",
      turnId: "019cc369-bd7c-7892-8e2f-7a5b6c4d3e2f",
    };
    invoke
      .mockResolvedValueOnce({
        count: 0,
        interruptedCount: 1,
        savedInterruptedHeads: [saved],
        complete: true,
      })
      .mockResolvedValueOnce(true);
    const user = userEvent.setup();
    renderCodexHeader();

    const list = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.interruptedListAction",
    });
    await user.click(list);
    const dialog = within(screen.getByRole("dialog"));
    const open = dialog.getByRole("button", {
      name: "streamRetry.usageLimitResume.interruptedOpenAction",
    });
    expect(open).toBeEnabled();
    await user.click(open);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("open_codex_interrupted_chat", saved),
    );
  });

  it("gates saved interrupted chat actions until both ids are canonical UUIDs", async () => {
    const savedHeads = [
      {
        threadId: "00000000-0000-4000-8000-000000000001",
        turnId: "not-a-uuid",
      },
      {
        threadId: "not-a-uuid",
        turnId: "10000000-0000-4000-8000-000000000001",
      },
      {
        threadId: "00000000-0000-0000-0000-000000000000",
        turnId: "10000000-0000-4000-8000-000000000001",
      },
      {
        threadId: "019CC369-BD7C-7891-8E2F-7A5B6C4D3E2F",
        turnId: "019CC369-BD7C-7892-8E2F-7A5B6C4D3E2F",
      },
    ];
    invoke.mockResolvedValueOnce({
      count: 0,
      interruptedCount: savedHeads.length,
      savedInterruptedHeads: savedHeads,
      complete: true,
    });
    const user = userEvent.setup();
    renderCodexHeader();

    await user.click(
      await screen.findByRole("button", {
        name: "streamRetry.usageLimitResume.interruptedListAction",
      }),
    );
    const opens = within(screen.getByRole("dialog")).getAllByRole("button", {
      name: "streamRetry.usageLimitResume.interruptedOpenAction",
    });
    expect(opens).toHaveLength(savedHeads.length);
    expect(opens.every((button) => button.hasAttribute("disabled"))).toBe(true);
    expect(invoke).not.toHaveBeenCalledWith(
      "open_codex_interrupted_chat",
      expect.anything(),
    );
  });

  it("keeps manual guidance available for chats outside the batch", async () => {
    invoke.mockResolvedValue({
      count: 1,
      bulkRecovery: eligibleRecovery(1, 2, 6),
      interruptedCount: 3,
      unloadedFailureCount: 2,
      complete: true,
    });
    const user = userEvent.setup();
    renderCodexHeader();

    await screen.findByTestId("codex-bulk-recovery-counts");
    const action = screen.getByTestId("codex-usage-limit-resume-button");
    expect(action).toBeEnabled();
    expect(action).toHaveAccessibleName("streamRetry.usageLimitResume.action");
    expect(
      screen.getByTestId("codex-usage-limit-resume-status-text"),
    ).toHaveTextContent("streamRetry.usageLimitResume.scanComplete");
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveTextContent(/^6$/);
    const details = screen.getByRole("button", {
      name: "streamRetry.usageLimitResume.details",
    });
    expect(details).toHaveAccessibleDescription(
      "streamRetry.usageLimitResume.nativePlayHelp streamRetry.usageLimitResume.openChatHelp",
    );
    await user.click(details);
    const dialog = within(screen.getByRole("dialog"));
    expect(screen.getByRole("dialog")).toHaveAccessibleName(
      "streamRetry.usageLimitResume.detailsTitle",
    );
    expect(
      dialog.queryByText("streamRetry.usageLimitResume.readyLabel"),
    ).not.toBeInTheDocument();
    expect(
      dialog.getByText("streamRetry.usageLimitResume.bulkCounts.ready")
        .parentElement,
    ).toHaveTextContent("1");
    expect(
      dialog.getByText("streamRetry.usageLimitResume.bulkCounts.loadable")
        .parentElement,
    ).toHaveTextContent("2");
    expect(
      dialog.getByText("streamRetry.usageLimitResume.bulkCounts.help"),
    ).toBeVisible();
    expect(
      dialog.getByText("streamRetry.usageLimitResume.nativePlayHelp"),
    ).toBeVisible();
    expect(
      dialog.getByText("streamRetry.usageLimitResume.openChatHelp"),
    ).toBeVisible();
  });

  it("shows how to open saved failed chats when none can receive Continue", async () => {
    invoke.mockResolvedValue({
      count: 0,
      interruptedCount: 0,
      unloadedFailureCount: 2,
      complete: true,
    });
    const user = userEvent.setup();
    renderCodexHeader();

    expect(
      await screen.findByTestId("codex-usage-limit-unloaded-failure-count"),
    ).toBeVisible();
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.unloadedFailureStatus",
      { count: 2 },
    );
    expect(
      screen.getByText("streamRetry.usageLimitResume.openChatAction"),
    ).toBeVisible();
    expect(
      screen.queryByText("streamRetry.usageLimitResume.nativePlayAction"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("codex-usage-limit-resume-button"),
    ).not.toBeInTheDocument();

    const details = screen.getByRole("button", {
      name: "streamRetry.usageLimitResume.details",
    });
    expect(details).toHaveAccessibleDescription(
      "streamRetry.usageLimitResume.openChatHelp",
    );
    await user.tab();
    expect(details).toHaveFocus();
    await user.keyboard("{Enter}");
    const dialog = within(screen.getByRole("dialog"));
    expect(
      dialog.getByText("streamRetry.usageLimitResume.unloadedFailureLabel")
        .parentElement,
    ).toHaveTextContent("2");
    expect(
      dialog.getByText("streamRetry.usageLimitResume.openChatHelp"),
    ).toBeVisible();
    expect(invoke).not.toHaveBeenCalledWith("resume_codex_recoverable_turns");
  });

  it("opens the latest proxy failure with an unverified Desktop observer", async () => {
    let finishOpen!: (opened: boolean) => void;
    const opening = new Promise<boolean>((resolve) => {
      finishOpen = resolve;
    });
    invoke
      .mockResolvedValueOnce({
        count: 0,
        proxyFailureCount: 2,
        complete: false,
        scanState: "unverified",
      })
      .mockReturnValueOnce(opening);
    const user = userEvent.setup();
    renderCodexHeader();

    const openChat = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.proxyFailureOpenAction",
    });
    expect(openChat).toBeEnabled();
    expect(openChat).toHaveAccessibleDescription(
      "streamRetry.usageLimitResume.proxyFailureHelp",
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "streamRetry.usageLimitResume.proxyFailureStatus",
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.proxyFailureStatus",
      { count: 2 },
    );
    expect(screen.queryByTestId("codex-usage-limit-resume-button")).toBeNull();
    await user.tab();
    expect(openChat).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(openChat).toBeDisabled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["open_latest_codex_proxy_failure"],
    ]);

    await act(async () => finishOpen(true));
    expect(showInfo).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.proxyFailureOpenRequested",
    );
    expect(openChat).toBeEnabled();
  });

  it("refreshes the local count when the latest proxy failure expires", async () => {
    invoke
      .mockResolvedValueOnce({
        count: 0,
        proxyFailureCount: 1,
        complete: false,
        scanState: "unverified",
      })
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce({
        count: 0,
        proxyFailureCount: 0,
        complete: false,
        scanState: "unverified",
      });
    const user = userEvent.setup();
    renderCodexHeader();

    const openChat = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.proxyFailureOpenAction",
    });
    await user.click(openChat);
    await waitFor(() => expect(openChat).not.toBeInTheDocument());
    expect(showInfo).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.proxyFailureExpired",
    );
    expect(showError).not.toHaveBeenCalled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["open_latest_codex_proxy_failure"],
      ["get_codex_usage_limit_resume_count"],
    ]);
  });

  it("reports a failed chat opening and retains verified recovery controls", async () => {
    invoke
      .mockResolvedValueOnce({
        count: 1,
        bulkRecovery: eligibleRecovery(1, 0, 3),
        interruptedCount: 2,
        proxyFailureCount: 1,
        complete: false,
        scanState: "unverified",
      })
      .mockRejectedValueOnce(new Error("test opener error"));
    const user = userEvent.setup();
    renderCodexHeader();

    const resume = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    expect(resume).toBeEnabled();
    const details = screen.getByTestId("codex-usage-limit-details-button");
    expect(details).toHaveAccessibleDescription(
      "streamRetry.usageLimitResume.nativePlayHelp",
    );
    await user.click(details);
    const openChat = within(screen.getByRole("dialog")).getByRole("button", {
      name: "streamRetry.usageLimitResume.proxyFailureOpenAction",
    });
    await user.click(openChat);
    expect(showError).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.proxyFailureOpenFailed",
    );
    expect(openChat).toBeEnabled();
    expect(resume).toBeEnabled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["open_latest_codex_proxy_failure"],
    ]);
  });

  it("distinguishes an unverified observer and incomplete results from a running scan", async () => {
    vi.useFakeTimers();
    let eligibility: {
      count: number;
      complete: boolean;
      bulkRecovery?: ReturnType<typeof eligibleRecovery>;
      scanState?: "complete" | "partial" | "incomplete" | "unverified";
    } = { count: 0, complete: false, scanState: "unverified" };
    invoke.mockImplementation(async () => eligibility);
    const client = renderCodexHeader();
    const button = screen.getByTestId("codex-usage-limit-resume-button");
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    const statusText = screen.getByTestId(
      "codex-usage-limit-resume-status-text",
    );
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });

    try {
      // No verified snapshot: the ribbon must say the observer is
      // reconnecting, not that a scan is running and sessions will appear.
      await advance(20);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.observerWaitingAction",
      );
      expect(button).toHaveAttribute(
        "title",
        "streamRetry.usageLimitResume.observerWaitingDescription",
      );
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.observerWaitingStatus",
      );
      expect(count).toHaveTextContent(/^…$/);
      expect(button).toBeDisabled();
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        screen.getByText("streamRetry.usageLimitResume.observerWaitingScan"),
      ).toBeInTheDocument();
      expect(
        screen.getByText("streamRetry.usageLimitResume.observerWaitingDetails"),
      ).toBeInTheDocument();
      expect(
        screen.queryByText("streamRetry.usageLimitResume.partialZeroDetails"),
      ).not.toBeInTheDocument();
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));

      // A scan that is genuinely enumerating keeps the partial wording.
      eligibility = { count: 0, complete: false, scanState: "partial" };
      await advance(5_000);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.partialEmptyAction",
      );
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.partialEmptyStatus",
      );
      expect(
        screen.queryByText("streamRetry.usageLimitResume.observerWaitingScan"),
      ).not.toBeInTheDocument();

      // An older backend without scanState keeps the partial wording too.
      eligibility = { count: 0, complete: false };
      await advance(5_000);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.partialEmptyAction",
      );

      // Verified candidates stay actionable while the observer is unverified;
      // only the description changes.
      eligibility = {
        count: 1,
        complete: false,
        bulkRecovery: eligibleRecovery(1),
        scanState: "unverified",
      };
      await advance(5_000);
      expect(button).toBeEnabled();
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.action",
      );
      expect(button).toHaveAttribute(
        "title",
        "streamRetry.usageLimitResume.description",
      );
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.observerWaitingScan",
      );
      expect(count).toHaveTextContent(/^1$/);
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        screen.getByText("streamRetry.usageLimitResume.observerWaitingDetails"),
      ).toBeInTheDocument();
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));

      eligibility = {
        count: 1,
        complete: false,
        bulkRecovery: eligibleRecovery(1),
        scanState: "partial",
      };
      await advance(5_000);
      expect(button).toBeEnabled();
      expect(count).toHaveTextContent(/^1$/);
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.scanPartial",
      );

      eligibility = { count: 0, complete: false, scanState: "incomplete" };
      await advance(5_000);
      expect(button).toBeDisabled();
      expect(count).toHaveTextContent(/^…$/);
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.partialStatus",
      );
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        screen.getByText("streamRetry.usageLimitResume.scanIncomplete"),
      ).toBeInTheDocument();
      expect(
        screen.getByText("streamRetry.usageLimitResume.incompleteZeroDetails"),
      ).toBeInTheDocument();

      eligibility = {
        count: 2,
        complete: false,
        bulkRecovery: eligibleRecovery(2),
        scanState: "incomplete",
      };
      await advance(5_000);
      expect(button).toBeEnabled();
      expect(count).toHaveTextContent(/^2$/);
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.scanIncomplete",
      );
    } finally {
      cleanup();
      client.clear();
      vi.useRealTimers();
    }
  });

  it("shows a completed zero-eligible result when saved interruptions remain unconfirmed", async () => {
    invoke.mockResolvedValue({
      count: 0,
      bulkRecovery: eligibleRecovery(0, 0, 22),
      interruptedCount: 22,
      savedInterruptedUnconfirmedCount: 22,
      complete: true,
      scanState: "complete",
      savedInterruptedScanInProgress: false,
    });
    renderCodexHeader();
    const button = await screen.findByTestId("codex-usage-limit-resume-button");
    await waitFor(() =>
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.emptyAction",
      ),
    );
    expect(button).toBeDisabled();
    expect(
      screen.getByTestId("codex-usage-limit-resume-status"),
    ).toHaveTextContent("streamRetry.usageLimitResume.scanComplete");
    expect(screen.getByTestId("codex-bulk-recovery-counts")).toHaveTextContent(
      "streamRetry.usageLimitResume.bulkCounts.unconfirmed",
    );
    expect(
      screen.queryByText("streamRetry.usageLimitResume.partialEmptyAction"),
    ).not.toBeInTheDocument();
  });

  it("does not show waiting while a completed native scan paginates saved history", async () => {
    invoke.mockResolvedValue({
      count: 0,
      bulkRecovery: eligibleRecovery(0, 0, 22),
      interruptedCount: 22,
      savedInterruptedUnconfirmedCount: 22,
      savedInterruptedScanInProgress: true,
      complete: true,
      scanState: "complete",
    });
    renderCodexHeader();
    const button = await screen.findByTestId("codex-usage-limit-resume-button");
    await waitFor(() =>
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.emptyAction",
      ),
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-status-text"),
    ).toHaveTextContent("streamRetry.usageLimitResume.scanComplete");
    expect(button).toBeDisabled();
  });

  it("updates complete and partial usage limit counts without remounting", async () => {
    vi.useFakeTimers();
    let eligibility: {
      count: number;
      complete: boolean;
      bulkRecovery?: ReturnType<typeof eligibleRecovery>;
    } = { count: 0, complete: false };
    invoke.mockImplementation(async () => eligibility);
    const client = renderCodexHeader();
    const button = screen.getByTestId("codex-usage-limit-resume-button");
    const count = screen.getByTestId("codex-usage-limit-resume-count");
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });

    try {
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.checking",
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.checkingStatus");
      expect(button).toBeDisabled();
      await advance(20);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.partialEmptyAction",
      );
      expect(count).toHaveTextContent(/^…$/);
      expect(count).toHaveAttribute(
        "aria-label",
        "streamRetry.usageLimitResume.countIncomplete",
      );
      expect(button).toHaveAttribute(
        "title",
        "streamRetry.usageLimitResume.partialDescription",
      );
      expect(button.parentElement).toHaveAttribute(
        "title",
        "streamRetry.usageLimitResume.partialDescription",
      );
      expect(button.parentElement).toHaveAttribute("tabindex", "0");
      expect(button).toBeDisabled();
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.partialEmptyStatus");

      eligibility = { count: 0, complete: true };
      await advance(5_000);
      expect(count).toHaveTextContent(/^0$/);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.emptyAction",
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.emptyStatus");
      expect(button).toBeDisabled();

      eligibility = {
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      };
      await advance(5_000);
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.readyStatus",
        { count: 2 },
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.scanComplete");
      expect(button).toBeEnabled();

      eligibility = {
        count: 2,
        complete: false,
        bulkRecovery: eligibleRecovery(2),
      };
      await advance(5_000);
      expect(count).toHaveTextContent(/^2$/);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.action",
      );
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.readyStatus",
        { count: 2 },
      );
      expect(button).toHaveAttribute(
        "title",
        "streamRetry.usageLimitResume.partialDescription",
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.scanPartial");
      expect(button).toBeEnabled();

      eligibility = { count: 0, complete: false };
      await advance(5_000);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.partialEmptyAction",
      );
      expect(count).toHaveTextContent(/^…$/);
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.partialEmptyStatus");
      expect(button).toBeDisabled();

      eligibility = { count: 0, complete: true };
      await advance(5_000);
      expect(count).toHaveTextContent(/^0$/);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.emptyAction",
      );
      expect(button).toHaveAttribute(
        "title",
        "streamRetry.usageLimitResume.emptyDescription",
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.emptyStatus");
      expect(button).toBeDisabled();
      expect(invoke.mock.calls).toEqual(
        Array.from({ length: 6 }, () => ["get_codex_usage_limit_resume_count"]),
      );
    } finally {
      cleanup();
      client.clear();
      vi.useRealTimers();
    }
  });

  it("polls faster only while scanning saved interruptions and never auto-submits", async () => {
    vi.useFakeTimers();
    const saved = {
      threadId: "00000000-0000-4000-8000-000000000110",
      turnId: "10000000-0000-4000-8000-000000000110",
    };
    invoke
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        interruptedCount: 0,
        savedInterruptedScanInProgress: true,
      })
      .mockResolvedValue({
        count: 1,
        complete: true,
        interruptedCount: 1,
        savedInterruptedHeads: [saved],
      });
    const client = renderCodexHeader();
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });

    try {
      await advance(20);
      expect(invoke).toHaveBeenCalledTimes(1);
      expect(
        screen.queryByTestId("codex-usage-limit-interrupted-count"),
      ).not.toBeInTheDocument();
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        screen.getByText("streamRetry.usageLimitResume.scanComplete"),
      ).toBeVisible();
      await advance(1_050);
      expect(invoke).toHaveBeenCalledTimes(2);
      expect(
        screen.getByText("streamRetry.usageLimitResume.scanComplete"),
      ).toBeVisible();
      expect(
        screen.getByTestId("codex-usage-limit-interrupted-count"),
      ).toHaveTextContent(
        "streamRetry.usageLimitResume.savedInterruptedStatus",
      );
      await advance(4_000);
      expect(invoke).toHaveBeenCalledTimes(2);
      await advance(1_000);
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
        ["get_codex_usage_limit_resume_count"],
        ["get_codex_usage_limit_resume_count"],
      ]);
    } finally {
      client.clear();
      cleanup();
      vi.useRealTimers();
    }
  });

  it("keeps discovering stalled sessions while the window is hidden", async () => {
    vi.useFakeTimers();
    const visibilityState = Object.getOwnPropertyDescriptor(
      document,
      "visibilityState",
    );
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: "hidden",
    });
    let count = 0;
    invoke.mockImplementation(async () => {
      const readyCount = count++;
      return {
        count: readyCount,
        complete: true,
        bulkRecovery: eligibleRecovery(readyCount),
      };
    });
    const client = renderCodexHeader();

    try {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });
      expect(invoke).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(invoke).toHaveBeenCalledTimes(2);
      expect(
        screen.getByTestId("codex-usage-limit-resume-button"),
      ).toHaveTextContent("streamRetry.usageLimitResume.action");
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.readyStatus",
        { count: 1 },
      );
    } finally {
      client.clear();
      if (visibilityState) {
        Object.defineProperty(document, "visibilityState", visibilityState);
      } else {
        Reflect.deleteProperty(document, "visibilityState");
      }
      cleanup();
      vi.useRealTimers();
    }
  });

  it("polls and refreshes the local count after a resume while the webview is offline", async () => {
    vi.useFakeTimers();
    const wasOnline = onlineManager.isOnline();
    onlineManager.setOnline(false);
    invoke
      .mockResolvedValueOnce({ count: 0, complete: true })
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        bulkRecovery: eligibleRecovery(1),
      })
      .mockResolvedValueOnce({
        candidateCount: 1,
        submitted: 1,
        deferred: 0,
        skipped: 0,
        uncertain: 0,
      })
      .mockResolvedValueOnce({ count: 0, complete: true });
    const client = renderCodexHeader();
    const button = screen.getByTestId("codex-usage-limit-resume-button");
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });

    try {
      await advance(20);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.emptyAction",
      );
      expect(button).toBeDisabled();

      await advance(5_000);
      expect(button).toBeEnabled();

      fireEvent.click(button);
      await advance(20);
      expect(button).toBeDisabled();
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
        ["get_codex_usage_limit_resume_count"],
        ["resume_codex_recoverable_turns"],
        ["get_codex_usage_limit_resume_count"],
      ]);
    } finally {
      cleanup();
      client.clear();
      onlineManager.setOnline(wasOnline);
      vi.useRealTimers();
    }
  });

  it("pauses background count reads while Continue is in flight", async () => {
    vi.useFakeTimers();
    const result = {
      candidateCount: 2,
      submitted: 2,
      deferred: 0,
      skipped: 0,
      uncertain: 0,
    };
    let finishResume!: (value: typeof result) => void;
    const resume = new Promise<typeof result>((resolve) => {
      finishResume = resolve;
    });
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockReturnValueOnce(resume)
      .mockResolvedValue({ count: 0, complete: true });
    const client = renderCodexHeader();
    const button = screen.getByTestId("codex-usage-limit-resume-button");
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });

    try {
      await advance(20);
      expect(button).toBeEnabled();
      fireEvent.click(button);
      expect(button).toBeDisabled();
      expect(
        screen.getByTestId("codex-usage-limit-refresh-button"),
      ).toBeDisabled();

      await advance(16_000);
      expect(invoke.mock.calls).toEqual([
        ["get_codex_usage_limit_resume_count"],
        ["resume_codex_recoverable_turns"],
      ]);
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^2$/);

      await act(async () => finishResume(result));
      await advance(20);
      expect(invoke).toHaveBeenCalledTimes(3);
      expect(invoke).toHaveBeenLastCalledWith(
        "get_codex_usage_limit_resume_count",
      );
      expect(button).toBeDisabled();
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^0$/);

      await advance(5_000);
      expect(invoke).toHaveBeenCalledTimes(4);
    } finally {
      cleanup();
      client.clear();
      vi.useRealTimers();
    }
  });

  it("offers a recheck after a failed hidden poll and recovers on the next poll", async () => {
    vi.useFakeTimers();
    const isFocused = vi
      .spyOn(focusManager, "isFocused")
      .mockReturnValue(false);
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockRejectedValueOnce(new Error("local count read failed"))
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        bulkRecovery: eligibleRecovery(1),
      });
    const client = renderCodexHeader(
      new QueryClient({ defaultOptions: { queries: { retry: 1 } } }),
    );
    const button = screen.getByTestId("codex-usage-limit-resume-button");
    const advance = (milliseconds: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(milliseconds);
      });

    try {
      await advance(20);
      expect(button).toBeEnabled();

      await advance(6_000);
      expect(button).toHaveAccessibleName(
        "streamRetry.usageLimitResume.unavailable",
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent(
        "streamRetry.usageLimitResume.errors.countReadFailed.status",
      );
      expect(button).toBeEnabled();
      expect(
        screen.getByTestId("codex-usage-limit-resume-count"),
      ).toHaveTextContent(/^…$/);

      await advance(5_000);
      expect(button).toBeEnabled();
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.readyStatus",
        { count: 1 },
      );
      expect(invoke.mock.calls).toEqual(
        Array.from({ length: 3 }, () => ["get_codex_usage_limit_resume_count"]),
      );
    } finally {
      cleanup();
      client.clear();
      isFocused.mockRestore();
      vi.useRealTimers();
    }
  });

  it("submits once, reports the backend batch count, and refreshes eligibility", async () => {
    const result = {
      candidateCount: 5,
      submitted: 2,
      deferred: 1,
      skipped: 1,
      uncertain: 1,
    };
    const eligibility = {
      count: 4,
      complete: true,
      bulkRecovery: eligibleRecovery(4),
    };
    let finishResume!: (value: typeof result) => void;
    const resume = new Promise<typeof result>((resolve) => {
      finishResume = resolve;
    });
    invoke
      .mockResolvedValueOnce(eligibility)
      .mockReturnValueOnce(resume)
      .mockResolvedValueOnce({
        count: 1,
        complete: true,
        bulkRecovery: eligibleRecovery(1),
      });
    const client = renderCodexHeader();

    await waitFor(() =>
      expect(client.getQueryData(["codexUsageLimitResumeCount"])).toEqual(
        eligibility,
      ),
    );

    const button = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.readyStatus",
      {
        count: 4,
      },
    );
    act(() => {
      fireEvent.click(button);
      fireEvent.click(button);
    });
    expect(button).toBeDisabled();
    expect(invoke.mock.calls).toEqual([
      ["get_codex_usage_limit_resume_count"],
      ["resume_codex_recoverable_turns"],
    ]);

    await act(async () => finishResume(result));

    await waitFor(() => expect(button).toBeEnabled());
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.result",
      result,
    );
    expect(showInfo).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.result",
    );
    expect(invoke).toHaveBeenLastCalledWith(
      "get_codex_usage_limit_resume_count",
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.readyStatus",
      {
        count: 1,
      },
    );
    await userEvent.click(
      screen.getByTestId("codex-usage-limit-details-button"),
    );
    expect(await screen.findByRole("dialog")).toBeVisible();
    expect(
      screen.getByText("streamRetry.usageLimitResume.result"),
    ).toBeVisible();
    expect(
      screen.queryByText("streamRetry.usageLimitResume.desktopReconnectHelp"),
    ).not.toBeInTheDocument();
  });

  it("reports a failed recovery submission without exposing the backend error", async () => {
    const eligibility = {
      count: 1,
      complete: true,
      bulkRecovery: eligibleRecovery(1),
    };
    invoke
      .mockResolvedValueOnce(eligibility)
      .mockRejectedValueOnce(new Error("resume failed"))
      .mockResolvedValueOnce(eligibility);
    const user = userEvent.setup();
    renderCodexHeader();

    const button = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    await user.click(button);

    await waitFor(() => expect(button).toBeEnabled());
    expect(showError).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.failed",
    );
    expect(showInfo).not.toHaveBeenCalled();
    expect(invoke).toHaveBeenLastCalledWith(
      "get_codex_usage_limit_resume_count",
    );
    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      await screen.findByText("streamRetry.usageLimitResume.failed"),
    ).toBeVisible();
    expect(screen.queryByText("resume failed")).not.toBeInTheDocument();
  });

  it("announces a pending send and keeps Desktop deferrals in recovery details", async () => {
    const result = {
      candidateCount: 5,
      submitted: 1,
      deferred: 2,
      skipped: 1,
      uncertain: 1,
      desktopUnavailable: 1,
    };
    let finishResume!: (value: typeof result) => void;
    const resume = new Promise<typeof result>((resolve) => {
      finishResume = resolve;
    });
    invoke
      .mockResolvedValueOnce({
        count: 5,
        complete: false,
        bulkRecovery: eligibleRecovery(5),
      })
      .mockReturnValueOnce(resume)
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      });
    const user = userEvent.setup();
    renderCodexHeader();

    const button = await screen.findByRole("button", {
      name: "streamRetry.usageLimitResume.action",
    });
    await user.click(button);
    expect(screen.getByRole("status")).toHaveTextContent(
      "streamRetry.usageLimitResume.sendingStatus",
    );
    expect(button).toBeDisabled();

    await act(async () => finishResume(result));

    await waitFor(() => expect(button).toBeEnabled());
    expect(screen.getByRole("status")).toHaveTextContent(
      "streamRetry.usageLimitResume.scanComplete",
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveTextContent(/^2$/);
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.result",
      result,
    );
    expect(showInfo).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.result",
      {
        description: "streamRetry.usageLimitResume.desktopUnavailableDetails",
      },
    );

    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      await screen.findByText(
        "streamRetry.usageLimitResume.desktopUnavailableDetails",
      ),
    ).toBeVisible();
    expect(
      screen.getByText("streamRetry.usageLimitResume.desktopReconnectHelp"),
    ).toBeVisible();
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.desktopUnavailableDetails",
      { count: result.desktopUnavailable },
    );
  });

  it("reports a delayed verification scan without Desktop reconnect advice", async () => {
    invoke
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      })
      .mockResolvedValueOnce({
        candidateCount: 2,
        submitted: 0,
        deferred: 2,
        skipped: 0,
        uncertain: 0,
        desktopUnavailable: 0,
        blockers: { scan_in_progress: 2 },
      })
      .mockResolvedValueOnce({
        count: 2,
        complete: true,
        bulkRecovery: eligibleRecovery(2),
      });
    const user = userEvent.setup();
    renderCodexHeader();

    await user.click(
      await screen.findByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      }),
    );
    await waitFor(() =>
      expect(showInfo).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.result",
        { description: "streamRetry.usageLimitResume.blockerSummary" },
      ),
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockers.scan",
      { count: 2 },
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockerSummary",
      { details: "streamRetry.usageLimitResume.blockers.scan" },
    );

    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    const details = within(screen.getByRole("dialog"));
    expect(
      details.getByText("streamRetry.usageLimitResume.blockerSummary"),
    ).toBeVisible();
    expect(
      details.queryByText(
        "streamRetry.usageLimitResume.desktopUnavailableDetails",
      ),
    ).not.toBeInTheDocument();
    expect(
      details.queryByText("streamRetry.usageLimitResume.desktopReconnectHelp"),
    ).not.toBeInTheDocument();
  });

  it("localizes allowlisted and unknown blocker counts for bulk recovery", async () => {
    const head = {
      threadId: "00000000-0000-4000-8000-000000000107",
      turnId: "10000000-0000-4000-8000-000000000107",
      readAtMs: 10_006,
    };
    const result = {
      candidateCount: 8,
      submitted: 0,
      deferred: 5,
      skipped: 2,
      uncertain: 1,
      desktopUnavailable: 1,
      blockers: {
        thread_active: 2,
        observation_expired: 1,
        observation_unavailable: 1,
        submission_uncertain: 1,
        thread_load_unconfirmed: 1,
        future_private_code: 1,
        constructor: 1,
        thread_not_loaded: -1,
        thread_pending_work: 0.5,
      },
    };
    invoke
      .mockResolvedValueOnce({
        count: 0,
        bulkRecovery: eligibleRecovery(1, 0, 8),
        interruptedCount: 1,
        interruptedHeads: [head],
        complete: true,
      })
      .mockResolvedValueOnce(result)
      .mockResolvedValueOnce({ count: 0, complete: true });
    const user = userEvent.setup();
    renderCodexHeader();

    await user.click(
      await screen.findByRole("button", {
        name: "streamRetry.usageLimitResume.action",
      }),
    );
    await waitFor(() =>
      expect(showInfo).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.result",
        {
          description:
            "streamRetry.usageLimitResume.desktopUnavailableDetails · streamRetry.usageLimitResume.blockerSummary",
        },
      ),
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockers.active",
      { count: 2 },
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockers.observation",
      { count: 2 },
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockers.uncertain",
      { count: 1 },
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockers.unknown",
      { count: 2 },
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockers.loadUnconfirmed",
      { count: 1 },
    );
    expect(translate).toHaveBeenCalledWith(
      "streamRetry.usageLimitResume.blockerSummary",
      {
        details: [
          "active",
          "observation",
          "uncertain",
          "loadUnconfirmed",
          "unknown",
        ]
          .map((group) => `streamRetry.usageLimitResume.blockers.${group}`)
          .join(" · "),
      },
    );
    expect(JSON.stringify(translate.mock.calls)).not.toContain(
      "future_private_code",
    );

    await user.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      within(screen.getByRole("dialog")).getByText(
        "streamRetry.usageLimitResume.blockerSummary",
      ),
    ).toBeVisible();
    expect(screen.queryByText("future_private_code")).not.toBeInTheDocument();
  });

  it("disables settings changes while persistence is pending", async () => {
    let resolve!: () => void;
    patch.mockReturnValueOnce(
      new Promise<void>((res) => {
        resolve = res;
      }),
    );
    render(<StreamRetryHeaderToggle />);

    const user = userEvent.setup();
    await user.click(screen.getByRole("switch"));
    expect(screen.getByRole("switch")).toBeDisabled();
    expect(
      screen.getByRole("button", {
        name: "streamRetry.label: streamRetry.mode.off",
      }),
    ).toBeDisabled();
    resolve();
  });
});
