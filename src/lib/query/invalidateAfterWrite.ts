import {
  matchQuery,
  type QueryClient,
  type QueryFilters,
  type QueryKey,
} from "@tanstack/react-query";

export async function invalidateQueriesAfterWrite(
  queryClient: QueryClient,
  queryKeys?: readonly QueryKey[],
): Promise<void> {
  // A database replacement can change every persisted and projected view.
  if (queryKeys?.length === 0) return;

  const filter: QueryFilters = !queryKeys
    ? {}
    : queryKeys.length === 1
      ? { queryKey: queryKeys[0] }
      : {
          predicate: (query) =>
            queryKeys.some((queryKey) => matchQuery({ queryKey }, query)),
        };

  // Cancel pre-write reads, including paused retries, before starting active refreshes.
  await queryClient.cancelQueries(filter);
  await queryClient.invalidateQueries(filter);
}
