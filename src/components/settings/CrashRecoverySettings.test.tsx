import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SettingsFormState } from "@/hooks/useSettings";
import { watchdogApi } from "@/lib/api/watchdog";
import {
  CrashRecoverySettings,
  useCrashRecoveryController,
} from "./CrashRecoverySettings";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock("@/lib/api/watchdog", () => ({
  watchdogApi: { getStatus: vi.fn() },
}));

const baseSettings = (watchdogEnabled?: boolean) =>
  ({ watchdogEnabled }) as SettingsFormState;

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

function RecoveryHarness({
  settings,
  onChange,
  onOpenWatchdog,
}: {
  settings: SettingsFormState;
  onChange: (updates: Partial<SettingsFormState>) => Promise<boolean>;
  onOpenWatchdog?: () => void;
}) {
  const controller = useCrashRecoveryController(onChange);
  return (
    <CrashRecoverySettings
      settings={settings}
      controller={controller}
      onOpenWatchdog={onOpenWatchdog}
    />
  );
}

const toggle = () =>
  screen.getByRole("switch", { name: "settings.watchdogEnabled" });

describe("CrashRecoverySettings", () => {
  beforeEach(() => vi.resetAllMocks());
  afterEach(() => vi.restoreAllMocks());

  it.each([true, false])(
    "persists the canonical setting from %s without reading live status",
    async (initialEnabled) => {
      const save = deferred<boolean>();
      const onChange = vi.fn().mockReturnValue(save.promise);
      const { rerender } = render(
        <RecoveryHarness
          settings={baseSettings(initialEnabled)}
          onChange={onChange}
        />,
      );
      expect(toggle()).toHaveAttribute("aria-checked", String(initialEnabled));

      fireEvent.click(toggle());
      expect(onChange).toHaveBeenCalledTimes(1);
      expect(onChange).toHaveBeenCalledWith({
        watchdogEnabled: !initialEnabled,
      });
      // SettingsPage optimistically updates the shared form before the save resolves.
      rerender(
        <RecoveryHarness
          settings={baseSettings(!initialEnabled)}
          onChange={onChange}
        />,
      );
      expect(toggle()).toHaveAttribute("aria-checked", String(!initialEnabled));
      expect(toggle()).toBeDisabled();
      expect(
        screen.getByText("settings.crashRecoverySaving"),
      ).toBeInTheDocument();
      expect(watchdogApi.getStatus).not.toHaveBeenCalled();

      await act(async () => save.resolve(true));

      expect(watchdogApi.getStatus).not.toHaveBeenCalled();
      expect(toggle()).not.toBeDisabled();
      expect(screen.queryByText("settings.crashRecoverySaving")).toBeNull();
      expect(screen.queryByText("settings.crashRecoverySaveFailed")).toBeNull();
    },
  );

  it("treats an absent persisted value as enabled without writing a default", () => {
    const onChange = vi.fn();
    render(<RecoveryHarness settings={baseSettings()} onChange={onChange} />);

    expect(toggle()).toHaveAttribute("aria-checked", "true");
    expect(onChange).not.toHaveBeenCalled();
    expect(watchdogApi.getStatus).not.toHaveBeenCalled();
    expect(
      screen.getAllByRole("switch", { name: "settings.watchdogEnabled" }),
    ).toHaveLength(1);
  });

  it.each(["unsuccessful", "rejected"])(
    "restores the saved switch and shows a generic error for an %s save",
    async (outcome) => {
      const save = deferred<boolean>();
      const onChange = vi.fn().mockReturnValue(save.promise);
      const log = vi.spyOn(console, "error").mockImplementation(() => {});
      const { rerender } = render(
        <RecoveryHarness settings={baseSettings(true)} onChange={onChange} />,
      );
      fireEvent.click(toggle());
      rerender(
        <RecoveryHarness settings={baseSettings(false)} onChange={onChange} />,
      );
      expect(toggle()).toHaveAttribute("aria-checked", "false");

      await act(async () => {
        // The existing SettingsPage callback rolls its optimistic form value back.
        rerender(
          <RecoveryHarness settings={baseSettings(true)} onChange={onChange} />,
        );
        if (outcome === "unsuccessful") save.resolve(false);
        else save.reject(new Error("private-save-exception"));
      });

      expect(await screen.findByRole("alert")).toHaveTextContent(
        "settings.crashRecoverySaveFailed",
      );
      expect(screen.queryByText(/private-save-exception/)).toBeNull();
      expect(log).not.toHaveBeenCalled();
      expect(watchdogApi.getStatus).not.toHaveBeenCalled();
      expect(toggle()).toHaveAttribute("aria-checked", "true");
      expect(toggle()).not.toBeDisabled();
    },
  );

  it("serializes rapid inputs and permits a new save after the previous one finishes", async () => {
    const firstSave = deferred<boolean>();
    const secondSave = deferred<boolean>();
    const onChange = vi
      .fn()
      .mockReturnValueOnce(firstSave.promise)
      .mockReturnValueOnce(secondSave.promise);
    const { rerender } = render(
      <RecoveryHarness settings={baseSettings(true)} onChange={onChange} />,
    );

    act(() => {
      fireEvent.click(toggle());
      fireEvent.click(toggle());
    });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(toggle()).toBeDisabled();
    rerender(
      <RecoveryHarness settings={baseSettings(false)} onChange={onChange} />,
    );
    await act(async () => firstSave.resolve(true));

    fireEvent.click(toggle());
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith({ watchdogEnabled: true });
    rerender(
      <RecoveryHarness settings={baseSettings(true)} onChange={onChange} />,
    );
    await act(async () => secondSave.resolve(true));
    expect(watchdogApi.getStatus).not.toHaveBeenCalled();
    expect(toggle()).not.toBeDisabled();
  });

  it("does not refresh after the controller owner unmounts with an outstanding save", async () => {
    const save = deferred<boolean>();
    const { unmount } = render(
      <RecoveryHarness
        settings={baseSettings(true)}
        onChange={vi.fn().mockReturnValue(save.promise)}
      />,
    );
    fireEvent.click(toggle());
    unmount();

    await act(async () => save.resolve(true));

    expect(watchdogApi.getStatus).not.toHaveBeenCalled();
  });

  it("links to watchdog diagnostics and explains independence from remote access", () => {
    const onChange = vi.fn();
    const onOpenWatchdog = vi.fn();
    render(
      <RecoveryHarness
        settings={baseSettings(true)}
        onChange={onChange}
        onOpenWatchdog={onOpenWatchdog}
      />,
    );

    expect(
      screen.getByText("settings.crashRecoveryIndependent"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("settings.crashRecoveryWhenTitle"),
    ).not.toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "cockpitDashboard.openWatchdog" }),
    );
    expect(onOpenWatchdog).toHaveBeenCalledOnce();
    expect(onChange).not.toHaveBeenCalled();
    expect(watchdogApi.getStatus).not.toHaveBeenCalled();
  });

  it("waits for the watchdog policy save before allowing navigation to the cockpit", async () => {
    const save = deferred<boolean>();
    const onOpenWatchdog = vi.fn();
    render(
      <RecoveryHarness
        settings={baseSettings(true)}
        onChange={vi.fn().mockReturnValue(save.promise)}
        onOpenWatchdog={onOpenWatchdog}
      />,
    );
    const shortcut = screen.getByRole("button", {
      name: "cockpitDashboard.openWatchdog",
    });

    fireEvent.click(toggle());
    expect(shortcut).toBeDisabled();
    fireEvent.click(shortcut);
    expect(onOpenWatchdog).not.toHaveBeenCalled();

    await act(async () => save.resolve(true));

    expect(shortcut).toBeEnabled();
    fireEvent.click(shortcut);
    expect(onOpenWatchdog).toHaveBeenCalledOnce();
  });
});
