import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";

import { invalidateQueriesAfterWrite } from "./invalidateAfterWrite";

describe("invalidateQueriesAfterWrite", () => {
  it("refreshes an active query once when it matches multiple affected keys", async () => {
    const queryClient = new QueryClient();
    const queryKey = ["providers", "codex", "current"];
    const fetchCurrent = vi.fn(async () => "new-provider");
    const observer = new QueryObserver(queryClient, {
      queryKey,
      queryFn: fetchCurrent,
      initialData: "old-provider",
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});

    try {
      await invalidateQueriesAfterWrite(queryClient, [
        ["providers", "codex"],
        queryKey,
      ]);

      expect(fetchCurrent).toHaveBeenCalledOnce();
      expect(queryClient.getQueryData(queryKey)).toBe("new-provider");
    } finally {
      unsubscribe();
      queryClient.clear();
    }
  });

  it("cancels a seeded in-flight read before invalidating it", async () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 0 } },
    });
    const queryKey = ["providers", "codex"] as const;
    let resolveStaleRead!: (value: string) => void;

    queryClient.setQueryData(queryKey, "before-write");
    const staleRead = queryClient.fetchQuery({
      queryKey,
      queryFn: () =>
        new Promise<string>((resolve) => {
          resolveStaleRead = resolve;
        }),
    });

    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(queryClient.getQueryState(queryKey)?.fetchStatus).toBe("fetching");

    await invalidateQueriesAfterWrite(queryClient, [queryKey]);
    resolveStaleRead("stale-before-write");
    await staleRead.catch(() => undefined);

    expect(queryClient.getQueryData(queryKey)).toBe("before-write");
  });
});
