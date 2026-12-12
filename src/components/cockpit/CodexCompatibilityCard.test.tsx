import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { CodexCompatibilityStatus } from "@/lib/api/codexCompatibility";
import { CodexCompatibilityCard } from "./CodexCompatibilityCard";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { latest?: string; reviewed?: string }) =>
      values?.latest && values.reviewed
        ? `${key} ${values.latest} ${values.reviewed}`
        : key,
    i18n: { resolvedLanguage: "en" },
  }),
}));

const completed = {
  checking: false,
  checkedAt: "2026-12-07T08:30:00Z",
  local: {
    config: { status: "passed", reason: null },
    catalog: { status: "failed", reason: "invalid_reasoning_levels" },
  },
  runtimes: [
    { kind: "cli", version: "0.174.0", status: "passed", reason: null },
    {
      kind: "desktop",
      version: "0.174.0-alpha.17",
      status: "unavailable",
      reason: "probe_timeout",
    },
  ],
  schemas: [
    {
      channel: "stable",
      version: "0.175.0",
      reviewedVersion: "0.174.0",
      status: "changed",
    },
    {
      channel: "prerelease",
      version: null,
      reviewedVersion: "0.176.0-alpha.16",
      status: "unavailable",
    },
  ],
} satisfies CodexCompatibilityStatus;

function mount() {
  const client = new QueryClient();
  return {
    client,
    ...render(
      <QueryClientProvider client={client}>
        <CodexCompatibilityCard />
      </QueryClientProvider>,
    ),
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((finish) => {
    resolve = finish;
  });
  return { promise, resolve };
}

describe("CodexCompatibilityCard", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("shows upstream drift separately from local failure and unavailable checks", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(completed);
    mount();

    expect(
      await screen.findByText("codexCompatibility.lastChecked"),
    ).toBeVisible();
    expect(
      screen.getByRole("region", { name: "codexCompatibility.title" }),
    ).toBeVisible();
    expect(screen.getByText("codexCompatibility.status.failed")).toBeVisible();
    expect(
      screen.getByText("codexCompatibility.reason.invalid_reasoning_levels"),
    ).toBeVisible();
    expect(screen.getByText("codexCompatibility.status.changed")).toBeVisible();
    expect(
      screen.getAllByText("codexCompatibility.status.unavailable"),
    ).toHaveLength(2);
    expect(screen.getByText("0.174.0-alpha.17")).toBeVisible();
    expect(
      screen.getByText("codexCompatibility.schemaVersions 0.175.0 0.174.0"),
    ).toBeVisible();
    expect(invoke).toHaveBeenCalledWith("get_codex_compatibility_status");
    expect(invoke).not.toHaveBeenCalledWith("check_codex_compatibility");
  });

  it("keeps the last result visible during Check now and replaces it on success", async () => {
    const refresh = deferred<CodexCompatibilityStatus>();
    vi.mocked(invoke)
      .mockResolvedValueOnce(completed)
      .mockReturnValueOnce(refresh.promise);
    mount();

    await screen.findByText("codexCompatibility.status.failed");
    const button = screen.getByRole("button", {
      name: "codexCompatibility.checkNow",
    });
    fireEvent.click(button);
    await waitFor(() => expect(button).toBeDisabled());
    expect(screen.getByRole("status")).toHaveTextContent(
      "codexCompatibility.checking",
    );
    expect(screen.getByText("codexCompatibility.status.failed")).toBeVisible();
    expect(invoke).toHaveBeenLastCalledWith("check_codex_compatibility");

    await act(async () => {
      refresh.resolve({
        ...completed,
        checkedAt: "2026-12-07T08:31:00Z",
        local: {
          config: { status: "passed", reason: null },
          catalog: { status: "passed", reason: null },
        },
      });
    });
    await waitFor(() => expect(button).toBeEnabled());
    expect(
      screen.queryByText("codexCompatibility.status.failed"),
    ).not.toBeInTheDocument();
  });

  it("keeps prior evidence on a failed refresh and hides unrecognized reason text", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce({
        ...completed,
        local: {
          ...completed.local,
          config: { status: "warning", reason: "unexpected_fixture_detail" },
        },
      })
      .mockRejectedValueOnce(new Error("private_fixture_detail"));
    mount();

    expect(
      await screen.findByText("codexCompatibility.reason.unknown"),
    ).toBeVisible();
    fireEvent.click(
      screen.getByRole("button", { name: "codexCompatibility.checkNow" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "codexCompatibility.refreshFailed",
    );
    expect(screen.getByText("codexCompatibility.lastChecked")).toBeVisible();
    expect(screen.getByText("codexCompatibility.status.failed")).toBeVisible();
    expect(screen.queryByText("unexpected_fixture_detail")).toBeNull();
    expect(screen.queryByText("private_fixture_detail")).toBeNull();
  });

  it("allows Check now after an unavailable initial status read", async () => {
    vi.mocked(invoke)
      .mockRejectedValueOnce(new Error("fixture read failure"))
      .mockResolvedValueOnce(completed);
    mount();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "codexCompatibility.readFailed",
    );

    fireEvent.click(
      screen.getByRole("button", { name: "codexCompatibility.checkNow" }),
    );
    expect(
      await screen.findByText("codexCompatibility.lastChecked"),
    ).toBeVisible();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("keeps the last result visible when polling the cached status fails", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce(completed)
      .mockRejectedValueOnce(new Error("fixture IPC unavailable"));
    const { client } = mount();
    await screen.findByText("codexCompatibility.lastChecked");

    await act(async () => {
      await client.refetchQueries({ queryKey: ["codex-compatibility-status"] });
    });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "codexCompatibility.refreshFailed",
    );
    expect(screen.getByText("codexCompatibility.status.changed")).toBeVisible();
  });
});
