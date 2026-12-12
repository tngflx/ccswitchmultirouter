import { invoke } from "@tauri-apps/api/core";

export interface CodexStorageHygieneStatus {
  enabled: boolean;
  sessionsBytes: number;
  archivedBytes: number;
  databasesBytes: number;
  visualizationsBytes: number;
  cachesBytes: number;
  totalBytes: number;
  baselineBytes: number | null;
  savedBytes: number;
  growthBytes: number;
  agentThreads: number | null;
  policyApplied: boolean;
  available: boolean;
}

export const codexStorageHygieneApi = {
  getStatus: (): Promise<CodexStorageHygieneStatus> =>
    invoke("get_codex_storage_hygiene_status"),
  setEnabled: (enabled: boolean): Promise<CodexStorageHygieneStatus> =>
    invoke("set_codex_storage_hygiene_enabled", { enabled }),
};
