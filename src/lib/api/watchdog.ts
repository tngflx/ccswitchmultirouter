import { invoke } from "@tauri-apps/api/core";

/** 看门狗日志里的一条事件。 */
export interface WatchdogEventRecord {
  timestamp: string;
  level: string;
  event: string;
  detail?: unknown;
}

/** Supervisor and proxy diagnostics for the Cockpit Dashboard. */
export interface WatchdogStatus {
  /** Effective recovery policy for the current owner. */
  enabled: boolean;
  /** Saved switch; optional while an older native process is still running. */
  configuredEnabled?: boolean;
  /** Explicit pnpm-dev environment policy, not another persisted setting. */
  enabledOverride?: boolean | null;
  supervisorMode?: "rust" | "pnpm-dev";
  appPid: number;
  supervisorPid?: number | null;
  supervisorAlive: boolean;
  supervisorPath?: string | null;
  /** Recorded attempts in the recovery window, or null if history is unavailable. */
  restartsInWindow: number | null;
  port: number;
  listenerPid?: number | null;
  listenerPath?: string | null;
  portReady: boolean;
  portDiagnosis: string;
  recentEvents: WatchdogEventRecord[];
}

export const watchdogApi = {
  async getStatus(): Promise<WatchdogStatus> {
    return await invoke("get_watchdog_status");
  },
};
