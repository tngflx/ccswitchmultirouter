import { invoke } from "@tauri-apps/api/core";

export const CODEX_SUBAGENT_CONCURRENCY_LIMIT = 6;
export const CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED = 2;

export interface CodexSubagentConcurrency {
  effective: number;
  configured: number | null;
  defaulted: boolean;
}

export const codexSubagentConcurrencyApi = {
  get: (): Promise<CodexSubagentConcurrency> =>
    invoke("get_codex_subagent_concurrency"),
  set: (maxConcurrentThreads: number): Promise<CodexSubagentConcurrency> =>
    invoke("set_codex_subagent_concurrency", { maxConcurrentThreads }),
};
