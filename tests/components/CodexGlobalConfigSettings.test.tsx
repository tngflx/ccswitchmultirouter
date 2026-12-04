import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { I18nextProvider } from "react-i18next";
import { parse as parseToml } from "smol-toml";
import type { i18n } from "i18next";
import type { ReactNode } from "react";

import { CodexGlobalConfigSettings } from "@/components/settings/CodexGlobalConfigSettings";
import { configApi } from "@/lib/api";
import { createLocalizedTestI18n } from "../utils/localizedTestI18n";

vi.mock("@/components/JsonEditor", () => ({
  default: ({
    value,
    onChange,
    id,
    ariaLabel,
  }: {
    value: string;
    onChange: (value: string) => void;
    id: string;
    ariaLabel: string;
  }) => (
    <textarea
      id={id}
      aria-label={ariaLabel}
      value={value}
      onChange={(event) => onChange(event.target.value)}
    />
  ),
}));

vi.mock("@/lib/api", () => ({
  configApi: {
    getCommonConfigSnippet: vi.fn(),
    setCommonConfigSnippet: vi.fn(),
  },
}));

describe("CodexGlobalConfigSettings", () => {
  let locale: i18n;
  const wrapper = ({ children }: { children: ReactNode }) => (
    <I18nextProvider i18n={locale}>{children}</I18nextProvider>
  );

  beforeEach(async () => {
    locale = await createLocalizedTestI18n();
    vi.mocked(configApi.getCommonConfigSnippet).mockReset();
    vi.mocked(configApi.setCommonConfigSnippet).mockReset();
    vi.mocked(configApi.getCommonConfigSnippet).mockResolvedValue(
      'model_reasoning_summary = "auto"\n',
    );
    vi.mocked(configApi.setCommonConfigSnippet).mockResolvedValue(undefined);
  });

  it("loads and saves the shared Codex TOML from global settings", async () => {
    render(<CodexGlobalConfigSettings />, { wrapper });

    expect(await screen.findByLabelText("Global Codex TOML")).toHaveValue(
      'model_reasoning_summary = "auto"\n',
    );

    fireEvent.change(screen.getByLabelText("Global Codex TOML"), {
      target: { value: 'model_reasoning_summary = "none"\n' },
    });
    fireEvent.click(
      screen.getByRole("button", { name: "Save global Codex configuration" }),
    );

    await waitFor(() =>
      expect(configApi.setCommonConfigSnippet).toHaveBeenCalledWith(
        "codex",
        'model_reasoning_summary = "none"\n',
      ),
    );
  });

  it("distinguishes no override, explicit enable, and explicit disable", async () => {
    render(<CodexGlobalConfigSettings />, { wrapper });

    const goalMode = await screen.findByRole("combobox", {
      name: "Goal mode override",
    });
    expect(goalMode).toHaveDisplayValue("No override");
    const editor = screen.getByLabelText(
      "Global Codex TOML",
    ) as HTMLTextAreaElement;
    expect(parseToml(editor.value).features).toBeUndefined();

    fireEvent.change(goalMode, { target: { value: "true" } });
    expect(goalMode).toHaveDisplayValue("Enable");
    expect(parseToml(editor.value).features).toEqual({ goals: true });

    fireEvent.change(goalMode, { target: { value: "false" } });
    expect(goalMode).toHaveDisplayValue("Disable");
    expect(parseToml(editor.value).features).toEqual({ goals: false });

    fireEvent.change(goalMode, { target: { value: "null" } });
    expect(goalMode).toHaveDisplayValue("No override");
    expect(parseToml(editor.value).features).toBeUndefined();
  });

  it("submits explicit false in an existing inline features table", async () => {
    vi.mocked(configApi.getCommonConfigSnippet).mockResolvedValueOnce(
      'features = { "goals" = true, experimental_resume = true } # Keep\n',
    );
    render(<CodexGlobalConfigSettings />, { wrapper });

    const goalMode = await screen.findByRole("combobox", {
      name: "Goal mode override",
    });
    expect(goalMode).toHaveDisplayValue("Enable");
    fireEvent.change(goalMode, { target: { value: "false" } });
    expect(goalMode).toHaveDisplayValue("Disable");
    fireEvent.click(
      screen.getByRole("button", { name: "Save global Codex configuration" }),
    );

    await waitFor(() =>
      expect(configApi.setCommonConfigSnippet).toHaveBeenCalledTimes(1),
    );
    const [app, submitted] = vi.mocked(configApi.setCommonConfigSnippet).mock
      .calls[0];
    expect(app).toBe("codex");
    expect(parseToml(submitted)).toEqual({
      features: { goals: false, experimental_resume: true },
    });
    expect(submitted).toContain("# Keep");
  });

  it("does not display invalid drafts as if they had no override", async () => {
    vi.mocked(configApi.getCommonConfigSnippet).mockResolvedValueOnce(
      "[features",
    );
    render(<CodexGlobalConfigSettings />, { wrapper });

    const goalMode = await screen.findByRole("combobox", {
      name: "Goal mode override",
    });
    expect(goalMode).toHaveDisplayValue("Edit the TOML to change this value");
    expect(goalMode).toBeDisabled();
    fireEvent.change(screen.getByLabelText("Global Codex TOML"), {
      target: { value: "[features]\ngoals = false" },
    });
    expect(goalMode).toHaveDisplayValue("Disable");
    expect(goalMode).toBeEnabled();
  });

  it("fails closed after a load error and retries before exposing editable shared config", async () => {
    vi.mocked(configApi.getCommonConfigSnippet)
      .mockRejectedValueOnce(new Error("shared config unavailable"))
      .mockResolvedValueOnce('model_reasoning_summary = "none"\n');

    render(<CodexGlobalConfigSettings />, { wrapper });

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Failed to load global Codex configuration: shared config unavailable",
    );
    expect(
      screen.queryByLabelText("Global Codex TOML"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("combobox", { name: "Goal mode override" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Save global Codex configuration" }),
    ).not.toBeInTheDocument();
    expect(configApi.setCommonConfigSnippet).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Retry loading" }));

    expect(await screen.findByLabelText("Global Codex TOML")).toHaveValue(
      'model_reasoning_summary = "none"\n',
    );
    expect(
      screen.getByRole("combobox", { name: "Goal mode override" }),
    ).toBeInTheDocument();
    expect(configApi.getCommonConfigSnippet).toHaveBeenCalledTimes(2);
  });

  it("changes all four UI locales without refetching or dropping unsaved TOML", async () => {
    const { container } = render(<CodexGlobalConfigSettings />, { wrapper });
    const editor = await screen.findByLabelText("Global Codex TOML");
    const edited = '# retain my comment\nmodel_reasoning_summary = "none"\n';
    fireEvent.change(editor, { target: { value: edited } });
    expect(container.textContent).not.toMatch(/\p{Script=Han}/u);

    for (const language of ["zh", "zh-TW", "ja", "en"]) {
      await act(() => locale.changeLanguage(language));
      expect(
        screen.getByLabelText(locale.t("codexGlobalConfig.toml")),
      ).toHaveValue(edited);
      expect(
        screen.getByRole("button", {
          name: locale.t("codexGlobalConfig.save"),
        }),
      ).toBeEnabled();
      expect(configApi.getCommonConfigSnippet).toHaveBeenCalledTimes(1);
      expect(configApi.setCommonConfigSnippet).not.toHaveBeenCalled();
    }
  });

  it("keeps failed saves editable and localizes the error prefix without refetching", async () => {
    vi.mocked(configApi.setCommonConfigSnippet).mockRejectedValueOnce(
      new Error("write denied"),
    );
    render(<CodexGlobalConfigSettings />, { wrapper });
    const edited = 'model_reasoning_summary = "none"\n';
    fireEvent.change(await screen.findByLabelText("Global Codex TOML"), {
      target: { value: edited },
    });
    fireEvent.click(
      screen.getByRole("button", { name: "Save global Codex configuration" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Failed to save global Codex configuration: write denied",
    );
    await act(() => locale.changeLanguage("zh-TW"));
    expect(screen.getByRole("alert")).toHaveTextContent(
      locale.t("codexGlobalConfig.saveError", { error: "write denied" }),
    );
    expect(
      screen.getByLabelText(locale.t("codexGlobalConfig.toml")),
    ).toHaveValue(edited);
    expect(
      screen.getByRole("button", { name: locale.t("codexGlobalConfig.save") }),
    ).toBeEnabled();
    expect(configApi.getCommonConfigSnippet).toHaveBeenCalledTimes(1);
    expect(configApi.setCommonConfigSnippet).toHaveBeenCalledTimes(1);
  });
});
