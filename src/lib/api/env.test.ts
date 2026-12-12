import { describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { checkAllEnvConflicts, checkEnvConflicts } from "./env";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

describe("environment conflict checks", () => {
  it("shares an active app check with the startup scan and permits a later retry", async () => {
    const request = vi.mocked(invoke);
    let finishCodex!: (result: unknown[]) => void;
    const codexScan = new Promise<unknown[]>((resolve) => {
      finishCodex = resolve;
    });
    request.mockImplementation((_command, args) =>
      args && "app" in args && args.app === "codex"
        ? codexScan
        : Promise.resolve([]),
    );

    const startup = checkAllEnvConflicts();
    const activeApp = checkEnvConflicts("codex");
    expect(request).toHaveBeenCalledTimes(4);

    finishCodex([]);
    await expect(activeApp).resolves.toEqual([]);
    await expect(startup).resolves.toHaveProperty("codex", []);
    await checkEnvConflicts("codex");
    expect(request).toHaveBeenCalledTimes(5);
  });
});
