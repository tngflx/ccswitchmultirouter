import { invoke } from "@tauri-apps/api/core";

export type CodexShutdownPhase =
  | "disarmed"
  | "waiting"
  | "countdown"
  | "previewComplete"
  | "requesting"
  | "shutdownRequested"
  | "canceled"
  | "unavailable"
  | "failed";

export type CodexShutdownMode = "recovery" | "idle";

export interface CodexShutdownStatus {
  phase: CodexShutdownPhase;
  mode?: CodexShutdownMode;
  dryRun: boolean;
  secondsRemaining: number | null;
  blockers: string[];
  attempts?: number;
  error: string | null;
  exhaustedTurns?: number;
  desktopSessions?: number;
  proxyInFlight?: number;
}

export interface CodexShutdownOptions {
  dryRun: boolean;
  countdownSeconds: number;
  mode: CodexShutdownMode;
}

export const codexShutdownApi = {
  getStatus: (): Promise<CodexShutdownStatus> =>
    invoke("get_codex_shutdown_status"),
  arm: (options: CodexShutdownOptions): Promise<CodexShutdownStatus> =>
    invoke("arm_codex_shutdown", { ...options }),
  cancel: (): Promise<CodexShutdownStatus> => invoke("cancel_codex_shutdown"),
};
