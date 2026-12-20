import { useCallback, useEffect } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { proxyApi } from "@/lib/api/proxy";
import type {
  RequestHealthConfig,
  RequestHealthAgentScope,
  RequestHealthSnapshot,
  ThroughputMinutes,
} from "@/types/proxy";

const snapshotKey = ["request-health-diagnostics"] as const;
const snapshotFilter = { queryKey: snapshotKey, exact: true } as const;

export function useRequestHealthOverview(
  active: boolean,
  throughputMinutes: ThroughputMinutes = 1,
  agentScope: RequestHealthAgentScope = "all",
) {
  const { data, isFetching, isError, refetch } = useQuery({
    queryKey: ["request-health-overview", throughputMinutes, agentScope],
    queryFn: ({ signal }) => {
      signal.throwIfAborted();
      return proxyApi.getRequestHealthOverview(throughputMinutes, agentScope);
    },
    placeholderData: (previous) =>
      previous && { ...previous, throughput: undefined },
    enabled: active,
    networkMode: "always",
    retry: false,
    staleTime: 0,
    refetchOnMount: true,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    // Keep a long-lived cockpit from triaging against an hours-old capture.
    refetchInterval: 60_000,
  });

  return {
    data,
    isRefreshing: active && isFetching,
    failed: isError,
    refresh: refetch,
  };
}

interface UseRequestHealthDiagnosticsResult {
  snapshot?: RequestHealthSnapshot;
  isRefreshing: boolean;
  error: string | null;
  refresh: () => Promise<void>;
  acceptSavedConfig: (config: RequestHealthConfig) => Promise<void>;
}

/** Keep the Settings and Codex status views on the same backend snapshot. */
export function useRequestHealthDiagnostics(
  active: boolean,
): UseRequestHealthDiagnosticsResult {
  const client = useQueryClient();
  const { data, isFetching, error, refetch } = useQuery({
    queryKey: snapshotKey,
    queryFn: ({ signal }) => {
      // IPC can't abort after dispatch, but Query can discard its result.
      signal.throwIfAborted();
      return proxyApi.getRequestHealthDiagnostics();
    },
    enabled: active,
    networkMode: "always",
    retry: false,
    staleTime: 0,
    refetchOnMount: true,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    refetchInterval: false,
  });

  useEffect(() => {
    if (!active && !client.getQueryCache().find(snapshotFilter)?.isActive()) {
      void client.cancelQueries(snapshotFilter);
    }
  }, [active, client]);

  const refresh = useCallback(async () => {
    // Refetch alone joins a pending first load instead of replacing it.
    await client.cancelQueries(snapshotFilter);
    if (client.getQueryCache().find(snapshotFilter)?.isActive()) {
      await refetch({ cancelRefetch: false });
    }
  }, [client, refetch]);

  const acceptSavedConfig = useCallback(
    async (config: RequestHealthConfig) => {
      // Drain the pre-save read before publishing the acknowledged config.
      await client.cancelQueries(snapshotFilter);
      client.setQueryData<RequestHealthSnapshot>(snapshotKey, (current) => ({
        ...current,
        config,
        diagnostics: config.enabled ? (current?.diagnostics ?? []) : [],
      }));
    },
    [client],
  );

  return {
    snapshot: data,
    isRefreshing: active && isFetching,
    error:
      isFetching || error == null
        ? null
        : error instanceof Error
          ? error.message
          : String(error),
    refresh,
    acceptSavedConfig,
  };
}
