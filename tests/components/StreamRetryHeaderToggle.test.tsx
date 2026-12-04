import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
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
      .mockResolvedValueOnce({ count: 2, complete: true })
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
      ).toHaveTextContent("streamRetry.usageLimitResume.readyStatus");
      fireEvent.click(refreshedButton);
      expect(invoke).not.toHaveBeenCalledWith(
        "resume_codex_usage_limited_turns",
      );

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
    let finishRead!: (value: { count: number; complete: boolean }) => void;
    const read = new Promise<{ count: number; complete: boolean }>(
      (resolve) => {
        finishRead = resolve;
      },
    );
    invoke
      .mockResolvedValueOnce({ count: 1, complete: true })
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

    await act(async () => finishRead({ count: 3, complete: true }));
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
      .mockResolvedValueOnce({ count: 2, complete: true });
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
      .mockResolvedValueOnce({ count: 2, complete: true })
      .mockRejectedValueOnce(new Error("internal native scan error"))
      .mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({ count: 1, complete: true });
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
        .mockResolvedValueOnce({ count: 2, complete: true })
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

  it("rechecks verified counts when the backend has no manual scan command", async () => {
    invoke
      .mockResolvedValueOnce({ count: 2, complete: true })
      .mockRejectedValueOnce(
        "Command refresh_codex_usage_limit_resume_count not found",
      )
      .mockResolvedValueOnce({ count: 1, complete: true })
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
          "streamRetry.usageLimitResume.readyStatus",
        );
        expect(resume).toBeDisabled();

        await act(async () => fireEvent.click(refresh));
        expectFailure();
        expect(refresh).toBeEnabled();

        await advance(20);
        await act(async () =>
          finishEarlierRead({
            count: 9,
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
          complete: false,
        });
        await advance(5_000);
        expectFailure(1);

        invoke.mockResolvedValueOnce({ count: 1, complete: false });
        await advance(5_000);
        expectFailure(1);

        invoke.mockResolvedValueOnce({
          count: readyCount,
          complete,
          scanVerifiedAtMs: Date.now(),
        });
        await advance(5_000);
        if (readyCount > 0) {
          expect(count).toHaveTextContent(String(readyCount));
          expect(resume).toBeEnabled();
          expect(status).toHaveTextContent(
            complete
              ? "streamRetry.usageLimitResume.readyStatus"
              : "streamRetry.usageLimitResume.partialStatus",
          );
        } else {
          expect(count).toHaveTextContent(/^…$/);
          expect(resume).toBeDisabled();
          expect(status).toHaveTextContent(
            "streamRetry.usageLimitResume.partialEmptyStatus",
          );
        }

        invoke.mockResolvedValueOnce({ count: 1, complete: false });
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
        complete: true,
        scanVerifiedAtMs: Date.now(),
      })
      .mockRejectedValueOnce("scanTimedOut")
      .mockResolvedValueOnce({
        count: 1,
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
        ["resume_codex_usage_limited_turns"],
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
      .mockResolvedValueOnce({ count: 2, complete: true })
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
    expect(
      screen.getByTestId("codex-usage-limit-resume-count"),
    ).toHaveAccessibleName("streamRetry.usageLimitResume.countLabel");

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

  it("distinguishes an unverified observer and incomplete results from a running scan", async () => {
    vi.useFakeTimers();
    let eligibility: {
      count: number;
      complete: boolean;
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
      eligibility = { count: 1, complete: false, scanState: "unverified" };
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
        "streamRetry.usageLimitResume.observerWaitingReadyStatus",
      );
      expect(count).toHaveTextContent(/^1$/);
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));
      expect(
        screen.getByText("streamRetry.usageLimitResume.observerWaitingDetails"),
      ).toBeInTheDocument();
      fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));

      eligibility = { count: 1, complete: false, scanState: "partial" };
      await advance(5_000);
      expect(button).toBeEnabled();
      expect(count).toHaveTextContent(/^1$/);
      expect(statusText).toHaveTextContent(
        "streamRetry.usageLimitResume.scanningReadyStatus",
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

      eligibility = { count: 2, complete: false, scanState: "incomplete" };
      await advance(5_000);
      expect(button).toBeEnabled();
      expect(count).toHaveTextContent(/^2$/);
      expect(
        screen.getByText("streamRetry.usageLimitResume.scanIncomplete"),
      ).toBeInTheDocument();
    } finally {
      cleanup();
      client.clear();
      vi.useRealTimers();
    }
  });

  it("updates complete and partial usage limit counts without remounting", async () => {
    vi.useFakeTimers();
    let eligibility = { count: 0, complete: false };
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

      eligibility = { count: 2, complete: true };
      await advance(5_000);
      expect(translate).toHaveBeenCalledWith(
        "streamRetry.usageLimitResume.readyStatus",
        { count: 2 },
      );
      expect(
        screen.getByTestId("codex-usage-limit-resume-status-text"),
      ).toHaveTextContent("streamRetry.usageLimitResume.readyStatus");
      expect(button).toBeEnabled();

      eligibility = { count: 2, complete: false };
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
      ).toHaveTextContent("streamRetry.usageLimitResume.partialStatus");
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
    invoke.mockImplementation(async () => ({
      count: count++,
      complete: true,
    }));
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
      .mockResolvedValueOnce({ count: 1, complete: true })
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
        ["resume_codex_usage_limited_turns"],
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
      .mockResolvedValueOnce({ count: 2, complete: true })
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
        ["resume_codex_usage_limited_turns"],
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
      .mockResolvedValueOnce({ count: 2, complete: true })
      .mockRejectedValueOnce(new Error("local count read failed"))
      .mockResolvedValueOnce({ count: 1, complete: true });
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
    const eligibility = { count: 4, complete: true };
    let finishResume!: (value: typeof result) => void;
    const resume = new Promise<typeof result>((resolve) => {
      finishResume = resolve;
    });
    invoke
      .mockResolvedValueOnce(eligibility)
      .mockReturnValueOnce(resume)
      .mockResolvedValueOnce({ count: 1, complete: true });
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
      ["resume_codex_usage_limited_turns"],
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
    const eligibility = { count: 1, complete: true };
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
      .mockResolvedValueOnce({ count: 5, complete: false })
      .mockReturnValueOnce(resume)
      .mockResolvedValueOnce({ count: 2, complete: true });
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
      "streamRetry.usageLimitResume.readyStatus",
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
