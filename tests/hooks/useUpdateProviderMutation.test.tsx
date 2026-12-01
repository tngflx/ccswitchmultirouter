import type { ReactNode } from "react";
import { act, renderHook } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AppId } from "@/lib/api";
import { useUpdateProviderMutation } from "@/lib/query/mutations";
import { usageKeys } from "@/lib/query/usage";
import type { Provider } from "@/types";

const apiMocks = vi.hoisted(() => ({
  update: vi.fn(),
  getAll: vi.fn(),
  inspectActiveCodexMultiRouterProjection: vi.fn(),
}));

const toastMocks = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
  warning: vi.fn(),
}));

vi.mock("@/lib/api", () => ({
  providersApi: {
    update: (...args: unknown[]) => apiMocks.update(...args),
    getAll: (...args: unknown[]) => apiMocks.getAll(...args),
    inspectActiveCodexMultiRouterProjection: (...args: unknown[]) =>
      apiMocks.inspectActiveCodexMultiRouterProjection(...args),
  },
  sessionsApi: {},
  settingsApi: {},
}));

vi.mock("@/hooks/useHermes", () => ({
  invalidateHermesProviderCaches: vi.fn(),
}));

vi.mock("@/hooks/useOpenClaw", () => ({
  openclawKeys: {
    health: ["openclaw", "health"],
  },
}));

vi.mock("react-i18next", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react-i18next")>()),
  useTranslation: () => ({
    t: (_key: string, options?: { defaultValue?: string }) =>
      options?.defaultValue ?? _key,
  }),
}));

vi.mock("sonner", () => ({
  toast: toastMocks,
}));

function createWrapper() {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  });
  const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
  );

  return { wrapper, invalidateSpy };
}

function expectGroupedCodexProviderRefresh(
  calls: ReadonlyArray<ReadonlyArray<unknown>>,
) {
  const filters = calls[0]?.[0] as
    | {
        queryKey?: readonly unknown[];
        predicate?: (query: { queryKey: readonly unknown[] }) => boolean;
      }
    | undefined;

  expect(filters?.queryKey).toBeUndefined();
  expect(filters?.predicate?.({ queryKey: ["providers", "codex"] })).toBe(
    true,
  );
  expect(
    filters?.predicate?.({ queryKey: ["codex-provider-adaptation-summaries"] }),
  ).toBe(true);
}

function createProvider(overrides: Partial<Provider> = {}): Provider {
  return {
    id: "provider-1",
    name: "Test Provider",
    settingsConfig: {},
    ...overrides,
  };
}

beforeEach(() => {
  apiMocks.update.mockReset().mockResolvedValue(true);
  apiMocks.getAll.mockReset().mockResolvedValue({});
  apiMocks.inspectActiveCodexMultiRouterProjection
    .mockReset()
    .mockResolvedValue({
      routerProviderId: "router-active",
      state: "ready",
    });
  toastMocks.success.mockReset();
  toastMocks.error.mockReset();
  toastMocks.warning.mockReset();
});

describe("useUpdateProviderMutation", () => {
  it("invalidates the updated provider usage query", async () => {
    const { wrapper, invalidateSpy } = createWrapper();
    const provider = createProvider({ id: "provider-b" });
    const { result } = renderHook(useUpdateProviderMutation, {
      wrapper,
    });

    await act(async () => {
      await result.current.mutateAsync({ appId: "codex", provider });
    });

    expect(apiMocks.update).toHaveBeenCalledWith(provider, "codex", undefined);
    expectGroupedCodexProviderRefresh(invalidateSpy.mock.calls);
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: ["orchestration", "projection"],
    });
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: usageKeys.script("provider-b", "codex"),
    });
    expect(invalidateSpy).not.toHaveBeenCalledWith({
      queryKey: usageKeys.all,
    });
  });

  it("completes a pending update for the originating app after switching apps", async () => {
    const { wrapper, invalidateSpy } = createWrapper();
    const provider = createProvider();
    let resolveWrite!: (success: boolean) => void;
    apiMocks.update.mockReturnValueOnce(
      new Promise<boolean>((resolve) => {
        resolveWrite = resolve;
      }),
    );
    const { result, rerender } = renderHook(
      ({ appId }: { appId: AppId }) => {
        const mutation = useUpdateProviderMutation();
        return (provider: Provider) =>
          mutation.mutateAsync({ appId, provider });
      },
      { wrapper, initialProps: { appId: "codex" } },
    );
    let update!: ReturnType<typeof result.current>;

    await act(async () => {
      update = result.current(provider);
    });
    expect(apiMocks.update).toHaveBeenCalledWith(provider, "codex", undefined);
    expect(invalidateSpy).not.toHaveBeenCalled();

    rerender({ appId: "claude" });
    await act(async () => {
      resolveWrite(true);
      await update;
    });

    expectGroupedCodexProviderRefresh(invalidateSpy.mock.calls);
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: usageKeys.script(provider.id, "codex"),
    });
    expect(invalidateSpy).not.toHaveBeenCalledWith({
      queryKey: ["providers", "claude"],
    });
    expect(
      apiMocks.inspectActiveCodexMultiRouterProjection,
    ).toHaveBeenCalledTimes(1);
  });

  it("submits one Codex Provider mutation without rewriting MultiRouter plans in the frontend", async () => {
    const { wrapper } = createWrapper();
    const provider = createProvider({
      id: "provider-b",
      settingsConfig: {
        modelCatalog: { models: [{ model: "new-model" }] },
      },
    });
    const { result } = renderHook(useUpdateProviderMutation, {
      wrapper,
    });

    await act(async () => {
      await result.current.mutateAsync({ appId: "codex", provider });
    });

    expect(apiMocks.getAll).not.toHaveBeenCalled();
    expect(apiMocks.update).toHaveBeenCalledTimes(1);
    expect(apiMocks.update).toHaveBeenCalledWith(provider, "codex", undefined);
  });

  it("warns immediately when the active MultiRouter projection is pending after save", async () => {
    apiMocks.inspectActiveCodexMultiRouterProjection.mockResolvedValueOnce({
      routerProviderId: "router-active",
      state: "pending",
      lastErrorCode: "projection_live_drift",
      lastErrorMessage: "live files differ",
    });
    const { wrapper } = createWrapper();
    const { result } = renderHook(useUpdateProviderMutation, {
      wrapper,
    });

    await act(async () => {
      await result.current.mutateAsync({
        appId: "codex",
        provider: createProvider(),
      });
    });

    expect(
      apiMocks.inspectActiveCodexMultiRouterProjection,
    ).toHaveBeenCalledTimes(1);
    expect(toastMocks.warning).toHaveBeenCalledWith(
      "The provider was saved, but MultiRouter has not synced to Codex yet. Review and retry in the MultiRouter workspace.",
      { closeButton: true },
    );
  });

  it("also invalidates the previous usage query when provider id changes", async () => {
    const { wrapper, invalidateSpy } = createWrapper();
    const provider = createProvider({ id: "provider-new" });
    const { result } = renderHook(useUpdateProviderMutation, {
      wrapper,
    });

    await act(async () => {
      await result.current.mutateAsync({
        appId: "openclaw",
        provider,
        originalId: "provider-old",
      });
    });

    expect(apiMocks.update).toHaveBeenCalledWith(
      provider,
      "openclaw",
      "provider-old",
    );
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: usageKeys.script("provider-new", "openclaw"),
    });
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: usageKeys.script("provider-old", "openclaw"),
    });
    expect(invalidateSpy).not.toHaveBeenCalledWith({
      queryKey: usageKeys.all,
    });
  });
});
