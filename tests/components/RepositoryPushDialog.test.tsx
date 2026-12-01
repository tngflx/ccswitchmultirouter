import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const { preview, execute } = vi.hoisted(() => ({
  preview: vi.fn(),
  execute: vi.fn(),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (
      key: string,
      options?: { count?: number; pushed?: number; committed?: number },
    ) => (options ? key + ":" + Object.values(options).join(",") : key),
  }),
}));

vi.mock("@/lib/api/repositoryPush", () => ({
  repositoryPushApi: { preview, execute },
}));

import { RepositoryPushDialog } from "@/components/sessions/RepositoryPushDialog";

const readyPreview = {
  repositories: [
    {
      path: "C:/work/ccswitchmulti",
      branch: "main",
      remote: "https://github.com/tngflx/ccswitchmultirouter.git",
      changedFiles: 2,
      changedFilePaths: ["src/App.tsx", "README.md"],
      commitMessage:
        "chore(sync): update ccswitchmulti on main\n\nChanges detected by CCSwitch:\n- src/App.tsx\n- README.md\n",
      status: "ready",
      error: null,
    },
  ],
  totalRepositories: 1,
  totalChangedFiles: 2,
  committed: 0,
  pushed: 0,
};

describe("RepositoryPushDialog", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    preview.mockResolvedValue(readyPreview);
    execute.mockResolvedValue({
      ...readyPreview,
      repositories: [{ ...readyPreview.repositories[0], status: "pushed" }],
      committed: 1,
      pushed: 1,
    });
  });

  it("previews every discovered repository and pushes only after confirmation", async () => {
    render(<RepositoryPushDialog />);

    fireEvent.click(
      screen.getByRole("button", {
        name: "sessionManager.repositoryPush.button",
      }),
    );

    expect(
      await screen.findByText(/chore\(sync\): update ccswitchmulti/),
    ).toBeInTheDocument();
    expect(preview).toHaveBeenCalledTimes(1);
    expect(execute).not.toHaveBeenCalled();

    fireEvent.click(
      screen.getByRole("button", {
        name: "sessionManager.repositoryPush.push",
      }),
    );

    await waitFor(() => expect(execute).toHaveBeenCalledTimes(1));
    expect(
      await screen.findByText(/sessionManager.repositoryPush.status.pushed/),
    ).toBeInTheDocument();
  });
});
