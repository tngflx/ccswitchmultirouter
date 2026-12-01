import { invoke } from "@tauri-apps/api/core";

export interface RepositoryPushRepository {
  path: string;
  branch?: string | null;
  remote?: string | null;
  changedFiles: number;
  changedFilePaths: string[];
  commitMessage?: string | null;
  status: string;
  error?: string | null;
}

export interface RepositoryPushPreview {
  repositories: RepositoryPushRepository[];
  totalRepositories: number;
  totalChangedFiles: number;
  committed: number;
  pushed: number;
}

export type RepositoryPushResult = RepositoryPushPreview;

export const repositoryPushApi = {
  async preview(): Promise<RepositoryPushPreview> {
    return await invoke("preview_repository_push");
  },

  async execute(): Promise<RepositoryPushResult> {
    return await invoke("execute_repository_push");
  },
};
