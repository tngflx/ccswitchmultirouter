import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentsTemplateStatus } from "@/lib/api/agentsTemplate";
import { AgentsTemplateCard } from "./AgentsTemplateCard";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { path?: string }) =>
      values?.path ? `${key}:${values.path}` : key,
  }),
}));

const status: AgentsTemplateStatus = {
  skillInstalled: true,
  templatePath:
    "C:\\Users\\test\\.agents\\skills\\agents-md-template\\assets\\template.md",
  templateBytes: 1024,
  globalTemplateBytes: 4096,
  globalSectionPresent: true,
  docMaxBytes: 65536,
  available: true,
};

function mount() {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <AgentsTemplateCard />
    </QueryClientProvider>,
  );
}

describe("AgentsTemplateCard", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockImplementation((command: string) => {
      if (command === "get_agents_template_status")
        return Promise.resolve(status);
      if (command === "preview_agents_template")
        return Promise.resolve("# AGENTS.md\n\nfrom template");
      if (command === "write_agents_template")
        return Promise.resolve("target\\AGENTS.md");
      if (command === "scan_agents_templates")
        return Promise.resolve({
          root: "G:\\repos",
          targets: [
            {
              path: "G:\\repos\\EyeShieldz",
              name: "EyeShieldz",
              hasAgents: false,
              agentsBytes: null,
              hasGit: true,
              looksLikeRepository: true,
              manifest: "package.json",
            },
          ],
          repositoryCount: 1,
          missingAgentsCount: 1,
        });
      if (command === "create_missing_agents_templates")
        return Promise.resolve({
          root: "G:\\repos",
          created: ["G:\\repos\\EyeShieldz\\AGENTS.md"],
          skippedExisting: [],
          skippedNonRepositories: [],
          errors: [],
        });
      return Promise.resolve(null);
    });
  });

  it("shows template status and doc cap", async () => {
    mount();
    expect(
      await screen.findByText("cockpitDashboard.agentsTemplate.installed"),
    ).toBeTruthy();
    expect(
      screen.getAllByText("cockpitDashboard.agentsTemplate.active").length,
    ).toBeGreaterThan(0);
    expect(screen.getByText("1.0 KB")).toBeTruthy();
    expect(screen.getByText("64.0 KB")).toBeTruthy();
  });

  it("previews and writes a generated AGENTS.md", async () => {
    mount();
    await screen.findByText("cockpitDashboard.agentsTemplate.installed");
    const input = screen.getByLabelText(
      "cockpitDashboard.agentsTemplate.target",
    );
    fireEvent.change(input, { target: { value: "G:\\repos\\EyeShieldz" } });
    fireEvent.click(
      screen.getByText("cockpitDashboard.agentsTemplate.preview"),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("preview_agents_template", {
        targetDir: "G:\\repos\\EyeShieldz",
      }),
    );
    expect(await screen.findByText(/# AGENTS\.md/)).toBeTruthy();
    fireEvent.click(screen.getByText("cockpitDashboard.agentsTemplate.write"));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("write_agents_template", {
        targetDir: "G:\\repos\\EyeShieldz",
        content: "# AGENTS.md\n\nfrom template",
        overwrite: false,
      }),
    );
  });

  it("scans a workspace and creates only missing repository files", async () => {
    mount();
    await screen.findByText("cockpitDashboard.agentsTemplate.installed");
    fireEvent.click(screen.getByText("cockpitDashboard.agentsTemplate.scan"));
    expect(
      await screen.findByText("cockpitDashboard.agentsTemplate.scanSummary"),
    ).toBeTruthy();
    fireEvent.click(
      screen.getByText("cockpitDashboard.agentsTemplate.createMissing"),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("create_missing_agents_templates", {
        rootDir: "G:\\repos",
      }),
    );
  });
});
