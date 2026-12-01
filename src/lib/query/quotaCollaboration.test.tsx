import { act, renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { expect, it, vi } from "vitest";
import { usageApi } from "@/lib/api/usage";
import type { QuotaCollaborationOverview } from "@/types/usage";
import {
  usageKeys,
  useQuotaCollaborationOverview,
  useSyncQuotaCollaboration,
} from "./usage";

vi.mock("@/lib/api/usage", () => ({
  usageApi: {
    getQuotaCollaborationOverview: vi.fn(),
    syncQuotaCollaboration: vi.fn(),
  },
}));

it("publishes the synced quota overview without another read or a stale overwrite", async () => {
  const cached: QuotaCollaborationOverview = {
    configured: true,
    mode: "observe",
    enforceRemainingPercent: 20,
    deviceId: "device",
    reports: [],
    latestWindowUtilization: {},
    latestWindowCapturedAt: null,
    warning: null,
  };
  const synced: QuotaCollaborationOverview = {
    ...cached,
    latestWindowUtilization: { five_hour: 30 },
    latestWindowCapturedAt: 1,
  };
  let completeStaleRead!: (overview: QuotaCollaborationOverview) => void;
  const pendingRead = new Promise<QuotaCollaborationOverview>((resolve) => {
    completeStaleRead = resolve;
  });
  vi.mocked(usageApi.getQuotaCollaborationOverview).mockReturnValue(
    pendingRead,
  );
  vi.mocked(usageApi.syncQuotaCollaboration).mockResolvedValue(synced);

  const client = new QueryClient();
  client.setQueryData(usageKeys.quotaCollaboration(), cached);
  const { result } = renderHook(
    () => ({
      overview: useQuotaCollaborationOverview({ refetchInterval: false }),
      sync: useSyncQuotaCollaboration(),
    }),
    {
      wrapper: ({ children }: { children: ReactNode }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    },
  );
  await waitFor(() =>
    expect(usageApi.getQuotaCollaborationOverview).toHaveBeenCalledTimes(1),
  );

  await act(async () => {
    await result.current.sync.mutateAsync();
    completeStaleRead(cached);
  });

  expect(usageApi.getQuotaCollaborationOverview).toHaveBeenCalledTimes(1);
  expect(client.getQueryData(usageKeys.quotaCollaboration())).toEqual(synced);
  await waitFor(() => expect(result.current.overview.data).toEqual(synced));
});
