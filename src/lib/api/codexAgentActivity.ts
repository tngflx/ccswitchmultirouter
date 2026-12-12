import { invoke } from "@tauri-apps/api/core";

export interface CodexAgentActivityStatus {
  enabled: boolean;
  hooksConfigured: boolean;
  windowHours: number;
  lastHookAt: number | null;
  agentsStarted: number;
  agentsWithStop: number;
  spawnCalls: number;
  historyForkRequests: number;
  appBuildRequests: number;
  sharedCleanupRequests: number;
  recentAgents: {
    id: string;
    role: string | null;
    startedAt: number | null;
    stoppedAt: number | null;
  }[];
  recentFlags: {
    session: string;
    at: number;
    kind: "historyFork" | "appBuild" | "sharedCleanup";
  }[];
  scratch: {
    started: number;
    removed: number;
    alreadyAbsent: number;
    failed: number;
    unconfirmed: number;
    previousRemoved: number;
    savedBytes?: number;
    currentRemovedBytes?: number;
    previousSavedBytes?: number;
    previousRemovedBytes?: number;
    retainedRemoved?: number;
    retainedRemovedBytes?: number;
  };
  scratchCommand: string | null;
}

export const codexAgentActivityApi = {
  getStatus: (): Promise<CodexAgentActivityStatus> =>
    invoke("get_codex_agent_activity"),
  setEnabled: (enabled: boolean): Promise<CodexAgentActivityStatus> =>
    invoke("set_codex_agent_activity_enabled", { enabled }),
};
