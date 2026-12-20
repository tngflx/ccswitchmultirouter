import { invoke } from "@tauri-apps/api/core";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { CodexSubagentConcurrencyCard } from "./CodexSubagentConcurrencyCard";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { value?: number }) =>
      values?.value === undefined ? key : `${key}:${values.value}`,
  }),
}));

describe("CodexSubagentConcurrencyCard", () => {
  beforeEach(() => vi.mocked(invoke).mockReset());

  it("reads the live effective value and saves six", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce({ effective: 4, configured: 4, defaulted: false })
      .mockResolvedValueOnce({ effective: 6, configured: 6, defaulted: false });
    render(<CodexSubagentConcurrencyCard />);
    expect(await screen.findByDisplayValue("4")).toBeTruthy();
    fireEvent.change(screen.getByLabelText("codexSubagentConcurrency.input"), {
      target: { value: "6" },
    });
    fireEvent.click(
      screen.getByRole("button", { name: "codexSubagentConcurrency.save" }),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_codex_subagent_concurrency", {
        maxConcurrentThreads: 6,
      }),
    );
  });

  it("shows the recommended value and defaults to two while loading", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({
      effective: 2,
      configured: null,
      defaulted: true,
    });
    render(<CodexSubagentConcurrencyCard />);
    expect(
      screen.getByText("codexSubagentConcurrency.recommended:2"),
    ).toBeTruthy();
    expect(await screen.findByDisplayValue("2")).toBeTruthy();
    expect(
      screen.getByText("codexSubagentConcurrency.effective:2"),
    ).toBeTruthy();
  });

  it("shows a validation error for values above the cap", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({
      effective: 6,
      configured: 6,
      defaulted: false,
    });
    render(<CodexSubagentConcurrencyCard />);
    const input = await screen.findByDisplayValue("6");
    fireEvent.change(input, { target: { value: "7" } });
    fireEvent.click(
      screen.getByRole("button", { name: "codexSubagentConcurrency.save" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "codexSubagentConcurrency.invalid",
    );
    expect(invoke).toHaveBeenCalledTimes(1);
  });
});
