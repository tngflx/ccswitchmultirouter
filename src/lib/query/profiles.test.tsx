import { act, renderHook, waitFor } from "@testing-library/react";
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from "@tanstack/react-query";
import type { PropsWithChildren } from "react";
import { expect, it, vi } from "vitest";

import { profilesApi, providersApi } from "@/lib/api";
import type { ProfileAppliedEvent } from "@/lib/api/profiles";
import {
  refreshProfileAppliedEvent,
  useApplyProfileMutation,
} from "./profiles";

vi.mock("@/lib/api", () => ({
  profilesApi: { apply: vi.fn() },
  providersApi: { updateTrayMenu: vi.fn() },
}));

function createQueryHarness() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const wrapper = ({ children }: PropsWithChildren) => (
    <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
  );
  return { queryClient, wrapper };
}

const appliedCodexProfile: ProfileAppliedEvent = {
  profileId: "workspace",
  scope: "codex",
  source: "tray",
};

it("refreshes a window apply once after the native command completes", async () => {
  const { queryClient, wrapper } = createQueryHarness();
  const readCurrent = vi
    .fn()
    .mockResolvedValueOnce("before")
    .mockResolvedValue("after");
  const completeNativeApply = vi
    .mocked(profilesApi.apply)
    .mockImplementationOnce(async () => {
      await refreshProfileAppliedEvent(queryClient, {
        ...appliedCodexProfile,
        source: "command",
      });
      expect(readCurrent).toHaveBeenCalledOnce();
      return [];
    });
  const { result } = renderHook(
    () => ({
      current: useQuery({
        queryKey: ["providers", "codex", "current"],
        queryFn: readCurrent,
      }),
      apply: useApplyProfileMutation(),
    }),
    { wrapper },
  );
  await waitFor(() => expect(result.current.current.data).toBe("before"));

  await act(async () => {
    await result.current.apply.mutateAsync({ id: "workspace", scope: "codex" });
  });

  expect(completeNativeApply).toHaveBeenCalledWith("workspace", "codex");
  expect(readCurrent).toHaveBeenCalledTimes(2);
  expect(queryClient.getQueryData(["providers", "codex", "current"])).toBe(
    "after",
  );
  expect(providersApi.updateTrayMenu).not.toHaveBeenCalled();
});

it("replaces a first read that began before a tray apply completed", async () => {
  const { queryClient, wrapper } = createQueryHarness();
  let finishStaleRead!: (provider: string) => void;
  const staleRead = new Promise<string>((resolve) => {
    finishStaleRead = resolve;
  });
  const readCodex = vi
    .fn()
    .mockReturnValueOnce(staleRead)
    .mockResolvedValue("after");
  const readClaude = vi.fn().mockResolvedValue("claude");
  renderHook(
    () => {
      useQuery({
        queryKey: ["providers", "codex", "current"],
        queryFn: readCodex,
      });
      useQuery({
        queryKey: ["providers", "claude", "current"],
        queryFn: readClaude,
      });
    },
    { wrapper },
  );
  await waitFor(() => expect(readCodex).toHaveBeenCalledOnce());

  const refresh = refreshProfileAppliedEvent(queryClient, appliedCodexProfile);
  await waitFor(() => expect(readCodex).toHaveBeenCalledTimes(2));
  await act(async () => {
    await refresh;
    finishStaleRead("before");
  });

  expect(queryClient.getQueryData(["providers", "codex", "current"])).toBe(
    "after",
  );
  expect(readClaude).toHaveBeenCalledOnce();
});

it("refreshes the profile marker only when the tray clears it", async () => {
  const { queryClient } = createQueryHarness();
  const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");

  await refreshProfileAppliedEvent(queryClient, {
    ...appliedCodexProfile,
    profileId: null,
  });

  expect(invalidateQueries).toHaveBeenCalledOnce();
  expect(invalidateQueries).toHaveBeenCalledWith({
    queryKey: ["profiles"],
  });
});
