import {
  matchQuery,
  QueryClient,
  QueryClientProvider,
  type QueryKey,
} from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { providersApi } from "@/lib/api/providers";
import {
  useAddProviderMutation,
  useDeleteProviderMutation,
  useSwitchProviderMutation,
  useUpdateProviderMutation,
} from "./mutations";
import { piKeys } from "./pi";
import { useProvidersQuery } from "./queries";

const provider = { id: "pi-test", name: "Pi Test", settingsConfig: {} };
const target = { appId: "pi", providerId: provider.id } as const;

const nativeMutations = {
  add: () => vi.spyOn(providersApi, "add").mockResolvedValue(true),
  update: () => vi.spyOn(providersApi, "update").mockResolvedValue(true),
  delete: () =>
    vi.spyOn(providersApi, "delete").mockResolvedValue({
      deletedProviderId: provider.id,
      affectedPlanIds: [],
      disabledPlanIds: [],
      removedCandidates: [],
      projections: [],
      warnings: [],
    }),
  switch: () =>
    vi.spyOn(providersApi, "switch").mockResolvedValue({ warnings: [] }),
};

afterEach(() => {
  vi.restoreAllMocks();
});

function createQueryHarness() {
  const client = new QueryClient();
  const wrapper = ({ children }: PropsWithChildren) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return { client, wrapper };
}

function expectInvalidatedQueryRoots(
  queryClient: QueryClient,
  invalidate: { mock: { calls: unknown[][] } },
  expectedRoots: readonly QueryKey[],
) {
  type QueryFilter = {
    queryKey?: QueryKey;
    predicate?: (query: Parameters<typeof matchQuery>[1]) => boolean;
  };

  const coveredRoots = expectedRoots.filter((queryKey) =>
    invalidate.mock.calls.some(([rawFilter]) => {
      if (!rawFilter || typeof rawFilter !== "object") return false;
      const filter = rawFilter as QueryFilter;
      const query = queryClient
        .getQueryCache()
        .build(queryClient, { queryKey });
      if (filter.predicate?.(query)) return true;
      return filter.queryKey
        ? matchQuery({ queryKey: filter.queryKey }, query)
        : false;
    }),
  );

  expect(coveredRoots).toEqual(expectedRoots);
}

describe.each(["add", "update", "delete", "switch"] as const)(
  "Pi provider %s",
  (action) => {
    it.each(["success", "failure"])(
      "refreshes the provider inventory and live state once on %s",
      async (outcome) => {
        const { client, wrapper } = createQueryHarness();
        const invalidate = vi.spyOn(client, "invalidateQueries");
        vi.spyOn(providersApi, "updateTrayMenu").mockResolvedValue(true);
        const nativeMutation = nativeMutations[action]();
        const error = new Error("Pi config write failed");
        if (outcome === "failure") {
          nativeMutation.mockRejectedValueOnce(error);
        }

        const { result } = renderHook(
          () => {
            const add = useAddProviderMutation();
            const update = useUpdateProviderMutation();
            const remove = useDeleteProviderMutation();
            const switchProvider = useSwitchProviderMutation();
            return {
              add: () =>
                add.mutateAsync({
                  appId: target.appId,
                  providerKey: provider.id,
                  name: provider.name,
                  settingsConfig: provider.settingsConfig,
                }),
              update: () =>
                update.mutateAsync({ appId: target.appId, provider }),
              delete: () => remove.mutateAsync(target),
              switch: () => switchProvider.mutateAsync(target),
            };
          },
          { wrapper },
        );

        await act(async () => {
          const mutation = result.current[action]();
          if (outcome === "failure") {
            await expect(mutation).rejects.toThrow(error.message);
          } else {
            await mutation;
          }
        });

        expect(nativeMutation).toHaveBeenCalledTimes(1);
        expectInvalidatedQueryRoots(client, invalidate, [
          piKeys.currentState,
          ["providers", "pi"],
        ]);
      },
    );
  },
);

it("replaces a Pi provider inventory read that started before an update", async () => {
  const { client, wrapper } = createQueryHarness();
  let finishStaleRead!: (providers: Record<string, typeof provider>) => void;
  const staleRead = new Promise<Record<string, typeof provider>>((resolve) => {
    finishStaleRead = resolve;
  });
  const updatedProvider = { ...provider, name: "Pi Updated" };
  const readInventory = vi
    .spyOn(providersApi, "getAll")
    .mockReturnValueOnce(staleRead)
    .mockResolvedValue({ [provider.id]: updatedProvider });
  const nativeUpdate = nativeMutations.update();
  const { result } = renderHook(
    () => ({
      inventory: useProvidersQuery("pi"),
      update: useUpdateProviderMutation(),
    }),
    { wrapper },
  );
  await waitFor(() => expect(readInventory).toHaveBeenCalledOnce());

  let mutation: Promise<unknown> | undefined;
  try {
    await act(async () => {
      mutation = result.current.update.mutateAsync({
        appId: "pi",
        provider: updatedProvider,
      });
    });
    await waitFor(() => expect(readInventory).toHaveBeenCalledTimes(2));
  } finally {
    await act(async () => {
      finishStaleRead({ [provider.id]: provider });
      await mutation;
    });
  }

  expect(nativeUpdate).toHaveBeenCalledOnce();
  expect(client.getQueryData(["providers", "pi"])).toEqual({
    providers: { [provider.id]: updatedProvider },
  });
});
