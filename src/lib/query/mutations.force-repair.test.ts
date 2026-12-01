import { describe, expect, it, vi } from "vitest";

import { providersApi } from "@/lib/api/providers";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import {
  createProviderSwitchFailureToastOptions,
  refreshProviderSwitchQueries,
} from "./mutations";
import { refreshCodexProviderSelectionAfterSwitch } from "./orchestration";
import { currentProviderQueryOptions } from "./queries";

describe("provider switch force repair action", () => {
  it("schedules switch cache refreshes without awaiting a slow query", async () => {
    let finishRefresh!: () => void;
    const slowRefresh = new Promise<boolean>((resolve) => {
      finishRefresh = () => resolve(true);
    });
    const queryClient = new QueryClient();
    const invalidateQueries = vi
      .spyOn(queryClient, "invalidateQueries")
      .mockImplementation(() => slowRefresh.then(() => undefined));
    const trayMenu = vi
      .spyOn(providersApi, "updateTrayMenu")
      .mockReturnValue(slowRefresh);

    try {
      expect(
        refreshProviderSwitchQueries(queryClient, "codex", "provider"),
      ).toBeUndefined();
      await vi.waitFor(() =>
        expect(invalidateQueries).toHaveBeenCalledWith({
          queryKey: ["providers", "codex"],
        }),
      );
      expect(trayMenu).toHaveBeenCalledTimes(1);
    } finally {
      finishRefresh();
      trayMenu.mockRestore();
    }
  });

  it("shares the current-provider read for overlapping switch reports", async () => {
    const queryClient = new QueryClient();
    const currentOptions = currentProviderQueryOptions("codex");
    queryClient.setQueryData(currentOptions.queryKey, "previous");
    let finishRead!: (id: string) => void;
    const slowRead = new Promise<string>((resolve) => {
      finishRead = resolve;
    });
    const readCurrent = vi.fn(() => slowRead);
    const observer = new QueryObserver(queryClient, {
      ...currentOptions,
      queryFn: readCurrent,
      staleTime: Infinity,
    });
    const stop = observer.subscribe(() => undefined);

    try {
      const local = refreshCodexProviderSelectionAfterSwitch(
        queryClient,
        "next",
      );
      await vi.waitFor(() => expect(readCurrent).toHaveBeenCalledTimes(1));
      const native = refreshCodexProviderSelectionAfterSwitch(
        queryClient,
        "next",
      );
      expect(native).toBe(local);

      finishRead("next");
      await Promise.all([local, native]);
      expect(readCurrent).toHaveBeenCalledTimes(1);
      expect(queryClient.getQueryData(currentOptions.queryKey)).toBe("next");
    } finally {
      finishRead("next");
      stop();
      queryClient.clear();
    }
  });

  it("offers copy and force repair together for a failed Codex switch", async () => {
    const copy = vi.fn();
    const forceRepair = vi.fn().mockResolvedValue(undefined);

    const options = createProviderSwitchFailureToastOptions({
      appId: "codex",
      providerId: "deepseek-provider",
      detail: "duplicate field max_concurrent_threads_per_session",
      copy,
      forceRepair,
      t: (_key, fallback) => fallback,
    });

    expect(options.action?.label).toBe("Copy");
    expect(options.cancel?.label).toBe("Force repair");
    options.action?.onClick();
    await options.cancel?.onClick();
    expect(copy).toHaveBeenCalledWith(
      "duplicate field max_concurrent_threads_per_session",
    );
    expect(forceRepair).toHaveBeenCalledWith("deepseek-provider");
  });

  it("does not offer force repair for non-Codex providers", () => {
    const options = createProviderSwitchFailureToastOptions({
      appId: "claude",
      providerId: "claude-provider",
      detail: "switch failed",
      copy: vi.fn(),
      forceRepair: vi.fn(),
      t: (_key, fallback) => fallback,
    });

    expect(options.action?.label).toBe("Copy");
    expect(options.cancel).toBeUndefined();
  });
});
