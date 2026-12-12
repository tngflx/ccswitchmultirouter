import { invoke } from "@tauri-apps/api/core";

export interface CodexCompatibilityResult {
  status: "passed" | "warning" | "failed" | "unavailable" | "not_configured";
  reason: string | null;
}

export interface CodexCompatibilityRuntime {
  kind: "cli" | "desktop";
  version: string | null;
  status: Exclude<CodexCompatibilityResult["status"], "warning">;
  reason: string | null;
}

export interface CodexCompatibilitySchema {
  channel: "stable" | "prerelease";
  reviewedVersion: string;
  version: string | null;
  status: "unchanged" | "changed" | "unavailable";
}

export interface CodexCompatibilityStatus {
  checking: boolean;
  checkedAt: string | null;
  local: {
    config: CodexCompatibilityResult;
    catalog: CodexCompatibilityResult;
  } | null;
  runtimes: CodexCompatibilityRuntime[];
  schemas: CodexCompatibilitySchema[];
}

export const codexCompatibilityApi = {
  getStatus: (): Promise<CodexCompatibilityStatus> =>
    invoke("get_codex_compatibility_status"),
  check: (): Promise<CodexCompatibilityStatus> =>
    invoke("check_codex_compatibility"),
};
