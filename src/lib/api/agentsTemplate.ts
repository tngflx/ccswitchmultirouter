import { invoke } from "@tauri-apps/api/core";

export interface AgentsTemplateStatus {
  skillInstalled: boolean;
  templatePath: string;
  templateBytes: number;
  globalTemplateBytes: number;
  globalSectionPresent: boolean;
  docMaxBytes: number | null;
  available: boolean;
}

export interface AgentsTemplateTarget {
  path: string;
  name: string;
  hasAgents: boolean;
  agentsBytes: number | null;
  hasGit: boolean;
  looksLikeRepository: boolean;
  manifest: string | null;
}

export interface AgentsTemplateScan {
  root: string;
  targets: AgentsTemplateTarget[];
  repositoryCount: number;
  missingAgentsCount: number;
}

export interface AgentsTemplateCreateReport {
  root: string;
  created: string[];
  skippedExisting: string[];
  skippedNonRepositories: string[];
  errors: string[];
}

export const agentsTemplateApi = {
  getStatus: (): Promise<AgentsTemplateStatus> =>
    invoke("get_agents_template_status"),
  preview: (targetDir: string): Promise<string> =>
    invoke("preview_agents_template", { targetDir }),
  scan: (rootDir: string): Promise<AgentsTemplateScan> =>
    invoke("scan_agents_templates", { rootDir }),
  createMissing: (rootDir: string): Promise<AgentsTemplateCreateReport> =>
    invoke("create_missing_agents_templates", { rootDir }),
  write: (
    targetDir: string,
    content: string,
    overwrite: boolean,
  ): Promise<string> =>
    invoke("write_agents_template", { targetDir, content, overwrite }),
};
