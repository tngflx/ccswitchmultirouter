import { act, renderHook, waitFor } from "@testing-library/react";
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from "@tanstack/react-query";
import { expect, it, vi } from "vitest";
import type { PropsWithChildren } from "react";

import { backupsApi } from "@/lib/api";
import { useBackupManager } from "./useBackupManager";

vi.mock("@/lib/api", () => ({
  backupsApi: { listDbBackups: vi.fn(), restoreDbBackup: vi.fn() },
}));

it("reads the backup list and other active queries once after restoring", async () => {
  const queryClient = new QueryClient();
  const listBackups = vi.mocked(backupsApi.listDbBackups);
  const restoreBackup = vi.mocked(backupsApi.restoreDbBackup);
  const listProviders = vi
    .fn()
    .mockResolvedValueOnce([])
    .mockResolvedValue(["restored"]);
  const safetyBackup = {
    filename: "safety.db",
    sizeBytes: 1024,
    createdAt: "2026-01-01T00:00:00Z",
  };
  listBackups.mockResolvedValueOnce([]).mockResolvedValue([safetyBackup]);
  restoreBackup.mockResolvedValue({
    success: true,
    safetyBackupId: "safety.db",
  });

  const { result } = renderHook(
    () => ({
      backups: useBackupManager(),
      providers: useQuery({ queryKey: ["providers"], queryFn: listProviders }),
    }),
    {
      wrapper: ({ children }: PropsWithChildren) => (
        <QueryClientProvider client={queryClient}>
          {children}
        </QueryClientProvider>
      ),
    },
  );
  await waitFor(() => {
    expect(result.current.backups.isLoading).toBe(false);
    expect(result.current.providers.data).toEqual([]);
  });
  await act(async () => {
    await result.current.backups.restore("restore.db");
  });

  await waitFor(() => {
    expect(result.current.backups.backups).toEqual([safetyBackup]);
    expect(result.current.providers.data).toEqual(["restored"]);
  });
  expect(restoreBackup).toHaveBeenCalledOnce();
  expect(restoreBackup).toHaveBeenCalledWith("restore.db");
  expect(listBackups).toHaveBeenCalledTimes(2);
  expect(listProviders).toHaveBeenCalledTimes(2);
});
