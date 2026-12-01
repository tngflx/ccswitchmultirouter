import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { usePromptActions } from "@/hooks/usePromptActions";
import type { AppId, Prompt } from "@/lib/api";
import type { PiGlobalPromptSnapshot } from "@/lib/api/prompts";

const mocks = vi.hoisted(() => ({
  getPrompts: vi.fn(),
  getCurrentFileContent: vi.fn(),
  getPiGlobalPromptSnapshot: vi.fn(),
  enablePrompt: vi.fn(),
  upsertPrompt: vi.fn(),
  deletePrompt: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
}));

vi.mock("@/lib/api", () => ({
  promptsApi: {
    getPrompts: mocks.getPrompts,
    getCurrentFileContent: mocks.getCurrentFileContent,
    getPiGlobalPromptSnapshot: mocks.getPiGlobalPromptSnapshot,
    enablePrompt: mocks.enablePrompt,
    upsertPrompt: mocks.upsertPrompt,
    deletePrompt: mocks.deletePrompt,
  },
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}));

vi.mock("sonner", () => ({
  toast: {
    error: mocks.toastError,
    success: mocks.toastSuccess,
  },
}));

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T | PromiseLike<T>) => void;
  reject: (reason?: unknown) => void;
}

function createDeferred<T>(): Deferred<T> {
  let resolve!: Deferred<T>["resolve"];
  let reject!: Deferred<T>["reject"];
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

function makePrompts(id: string, name: string): Record<string, Prompt> {
  return {
    [id]: {
      id,
      name,
      content: `${name} content`,
      enabled: false,
    },
  };
}

function renderPromptActions(initialAppId: AppId) {
  return renderHook(({ appId }: { appId: AppId }) => usePromptActions(appId), {
    initialProps: { appId: initialAppId },
  });
}

describe("usePromptActions reload concurrency", () => {
  beforeEach(() => {
    mocks.getPrompts.mockReset();
    mocks.getCurrentFileContent.mockReset();
    mocks.getPiGlobalPromptSnapshot.mockReset();
    mocks.enablePrompt.mockReset();
    mocks.enablePrompt.mockResolvedValue(undefined);
    mocks.upsertPrompt.mockReset();
    mocks.upsertPrompt.mockResolvedValue(undefined);
    mocks.deletePrompt.mockReset();
    mocks.deletePrompt.mockResolvedValue(undefined);
    mocks.toastError.mockReset();
    mocks.toastSuccess.mockReset();
  });

  it("reloads standard prompts with one list request", async () => {
    const prompts = makePrompts("codex-prompt", "Codex Prompt");
    mocks.getPrompts.mockResolvedValue(prompts);

    const { result } = renderPromptActions("codex");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
    });

    expect(result.current.prompts).toEqual(prompts);
    expect(mocks.getPrompts.mock.calls).toEqual([["codex"]]);
    expect(mocks.getCurrentFileContent).not.toHaveBeenCalled();
    expect(mocks.getPiGlobalPromptSnapshot).not.toHaveBeenCalled();
  });

  it("loads Pi prompts and external file status in one request", async () => {
    const prompts = makePrompts("pi-prompt", "Pi Prompt");
    mocks.getPiGlobalPromptSnapshot
      .mockResolvedValueOnce({ prompts, hasExternalPrompt: true })
      .mockRejectedValueOnce(new Error("Could not read AGENTS.md"));

    const { result } = renderPromptActions("pi");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
    });

    expect(result.current.prompts).toEqual(prompts);
    expect(result.current.hasExternalPrompt).toBe(true);
    expect(mocks.getPiGlobalPromptSnapshot).toHaveBeenCalledTimes(1);
    expect(mocks.getPrompts).not.toHaveBeenCalled();
    expect(mocks.getCurrentFileContent).not.toHaveBeenCalled();

    await act(async () => {
      expect(await result.current.reload()).toBe(false);
    });
    expect(result.current.prompts).toEqual(prompts);
    expect(result.current.hasExternalPrompt).toBe(true);
    expect(mocks.toastError).toHaveBeenCalledWith("prompts.loadFailed");
  });

  it("does not let an older app request overwrite the current app", async () => {
    const piRequest = createDeferred<PiGlobalPromptSnapshot>();
    const codexRequest = createDeferred<Record<string, Prompt>>();
    mocks.getPiGlobalPromptSnapshot.mockReturnValue(piRequest.promise);
    mocks.getPrompts.mockReturnValue(codexRequest.promise);

    const { result, rerender } = renderPromptActions("pi");
    let piReload!: Promise<boolean>;
    act(() => {
      piReload = result.current.reload();
    });

    rerender({ appId: "codex" });
    let codexReload!: Promise<boolean>;
    act(() => {
      codexReload = result.current.reload();
    });

    codexRequest.resolve(makePrompts("codex-prompt", "Codex Prompt"));
    await act(async () => {
      await codexReload;
    });

    expect(result.current.prompts).toEqual(
      makePrompts("codex-prompt", "Codex Prompt"),
    );
    expect(result.current.hasExternalPrompt).toBe(false);

    piRequest.resolve({
      prompts: makePrompts("pi-prompt", "Pi Prompt"),
      hasExternalPrompt: true,
    });
    await act(async () => {
      await piReload;
    });

    expect(result.current.prompts).toEqual(
      makePrompts("codex-prompt", "Codex Prompt"),
    );
    expect(result.current.hasExternalPrompt).toBe(false);
  });

  it("keeps the newer result when same-app reloads finish out of order", async () => {
    const olderRequest = createDeferred<Record<string, Prompt>>();
    const newerRequest = createDeferred<Record<string, Prompt>>();
    mocks.getPrompts
      .mockReturnValueOnce(olderRequest.promise)
      .mockReturnValueOnce(newerRequest.promise);

    const { result } = renderPromptActions("claude");
    let olderReload!: Promise<boolean>;
    let newerReload!: Promise<boolean>;
    act(() => {
      olderReload = result.current.reload();
      newerReload = result.current.reload();
    });

    newerRequest.resolve(makePrompts("newer-prompt", "Newer Prompt"));
    await act(async () => {
      await newerReload;
    });

    olderRequest.resolve(makePrompts("older-prompt", "Older Prompt"));
    await act(async () => {
      await olderReload;
    });

    expect(result.current.prompts).toEqual(
      makePrompts("newer-prompt", "Newer Prompt"),
    );
  });

  it("ignores an older request error while the current app is loading", async () => {
    const claudeRequest = createDeferred<Record<string, Prompt>>();
    const codexRequest = createDeferred<Record<string, Prompt>>();
    mocks.getPrompts.mockImplementation((appId: AppId) =>
      appId === "claude" ? claudeRequest.promise : codexRequest.promise,
    );

    const { result, rerender } = renderPromptActions("claude");
    let claudeReload!: Promise<boolean>;
    act(() => {
      claudeReload = result.current.reload();
    });

    rerender({ appId: "codex" });
    let codexReload!: Promise<boolean>;
    act(() => {
      codexReload = result.current.reload();
    });
    await waitFor(() => expect(result.current.loading).toBe(true));

    claudeRequest.reject(new Error("stale Claude failure"));
    await act(async () => {
      await claudeReload;
    });

    expect(result.current.loading).toBe(true);
    expect(mocks.toastError).not.toHaveBeenCalled();

    codexRequest.resolve(makePrompts("codex-prompt", "Codex Prompt"));
    await act(async () => {
      await codexReload;
    });

    expect(result.current.loading).toBe(false);
    expect(result.current.prompts).toEqual(
      makePrompts("codex-prompt", "Codex Prompt"),
    );
    expect(mocks.toastError).not.toHaveBeenCalled();
  });

  it("does not show an error when a pending reload fails after unmount", async () => {
    const request = createDeferred<Record<string, Prompt>>();
    mocks.getPrompts.mockReturnValue(request.promise);

    const { result, unmount } = renderPromptActions("claude");
    let reload!: Promise<boolean>;
    act(() => {
      reload = result.current.reload();
    });

    unmount();
    request.reject(new Error("failure after unmount"));
    await act(async () => {
      await reload;
    });

    expect(mocks.toastError).not.toHaveBeenCalled();
  });

  it("hides the previous app prompts when the new app reload fails", async () => {
    const claudePrompts = makePrompts("claude-prompt", "Claude Prompt");
    mocks.getPrompts
      .mockResolvedValueOnce(claudePrompts)
      .mockRejectedValueOnce(new Error("Codex load failed"));

    const { result, rerender } = renderPromptActions("claude");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
    });
    expect(result.current.prompts).toEqual(claudePrompts);

    rerender({ appId: "codex" });
    expect(result.current.prompts).toEqual({});

    await act(async () => {
      expect(await result.current.reload()).toBe(false);
    });

    expect(result.current.loading).toBe(false);
    expect(result.current.prompts).toEqual({});
    expect(mocks.toastError).toHaveBeenCalledWith("prompts.loadFailed");
  });

  it("does not roll back the current app when an older app toggle fails", async () => {
    const claudePrompts = makePrompts("claude-prompt", "Claude Prompt");
    const codexPrompts = makePrompts("codex-prompt", "Codex Prompt");
    const enableRequest = createDeferred<void>();
    mocks.getPrompts.mockImplementation(async (appId: AppId) =>
      appId === "claude" ? claudePrompts : codexPrompts,
    );
    mocks.enablePrompt.mockReturnValueOnce(enableRequest.promise);

    const { result, rerender } = renderPromptActions("claude");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
    });

    let togglePromise!: Promise<boolean>;
    act(() => {
      togglePromise = result.current.toggleEnabled("claude-prompt", true);
    });
    await waitFor(() => {
      expect(mocks.enablePrompt).toHaveBeenCalledWith(
        "claude",
        "claude-prompt",
      );
    });

    rerender({ appId: "codex" });
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
    });
    expect(result.current.prompts).toEqual(codexPrompts);

    enableRequest.reject(new Error("stale Claude toggle failed"));
    await act(async () => {
      await expect(togglePromise).rejects.toThrow("stale Claude toggle failed");
    });

    expect(result.current.prompts).toEqual(codexPrompts);
  });

  it("keeps a saved prompt locally when the follow-up reload fails", async () => {
    const initialPrompts = makePrompts("existing", "Existing Prompt");
    const savedPrompt: Prompt = {
      id: "saved",
      name: "Saved Prompt",
      content: "Saved content",
      enabled: false,
    };
    mocks.getPrompts
      .mockResolvedValueOnce(initialPrompts)
      .mockRejectedValueOnce(new Error("refresh failed"));

    const { result } = renderPromptActions("claude");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
      expect(await result.current.savePrompt("saved", savedPrompt)).toBe(false);
    });

    expect(mocks.upsertPrompt).toHaveBeenCalledWith(
      "claude",
      "saved",
      savedPrompt,
    );
    expect(result.current.prompts).toEqual({
      ...initialPrompts,
      saved: savedPrompt,
    });
    expect(mocks.toastSuccess).toHaveBeenCalledWith("prompts.saveSuccess", {
      closeButton: true,
    });
  });

  it("keeps a deleted prompt removed when the follow-up reload fails", async () => {
    const initialPrompts = {
      ...makePrompts("keep", "Keep Prompt"),
      ...makePrompts("remove", "Remove Prompt"),
    };
    mocks.getPrompts
      .mockResolvedValueOnce(initialPrompts)
      .mockRejectedValueOnce(new Error("refresh failed"));

    const { result } = renderPromptActions("claude");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
      expect(await result.current.deletePrompt("remove")).toBe(false);
    });

    expect(mocks.deletePrompt).toHaveBeenCalledWith("claude", "remove");
    expect(result.current.prompts).toEqual(makePrompts("keep", "Keep Prompt"));
    expect(mocks.toastSuccess).toHaveBeenCalledWith("prompts.deleteSuccess", {
      closeButton: true,
    });
  });

  it("keeps an optimistic toggle when the follow-up reload fails", async () => {
    const initialPrompts = makePrompts("toggle", "Toggle Prompt");
    mocks.getPrompts
      .mockResolvedValueOnce(initialPrompts)
      .mockRejectedValueOnce(new Error("refresh failed"));

    const { result } = renderPromptActions("claude");
    await act(async () => {
      expect(await result.current.reload()).toBe(true);
    });
    await act(async () => {
      expect(await result.current.toggleEnabled("toggle", true)).toBe(false);
    });

    expect(mocks.enablePrompt).toHaveBeenCalledWith("claude", "toggle");
    expect(result.current.prompts.toggle.enabled).toBe(true);
    expect(mocks.toastSuccess).toHaveBeenCalledWith("prompts.enableSuccess", {
      closeButton: true,
    });
  });
});
