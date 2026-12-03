import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const manifest = JSON.parse(readFileSync("package.json", "utf8")) as {
  packageManager: string;
};
const ciWorkflow = "ci.yml";
const releaseWorkflows = [
  "release.yml",
  "supplemental-linux-release.yml",
  "supplemental-macos-release.yml",
];
const pnpmInstallJobs: Record<string, Record<string, string>> = {
  [ciWorkflow]: { frontend: "", backend: "" },
  "release.yml": { preflight: " --ignore-scripts", release: "" },
  "supplemental-linux-release.yml": { "linux-x86_64": "" },
  "supplemental-macos-release.yml": { "macos-universal": "" },
};

function readWorkflow(name: string) {
  return readFileSync(".github/workflows/" + name, "utf8").replace(
    /\r\n/g,
    "\n",
  );
}

function workflowJobs(workflow: string) {
  const [, jobs] = readWorkflow(workflow).split(/^jobs:[ \t]*$/m);
  expect(jobs).toBeDefined();
  const headers = [...jobs.matchAll(/^ {2}([\w-]+):[ \t]*$/gm)];
  return headers.map((header, index) => {
    const job = jobs.slice(header.index, headers[index + 1]?.index);
    return { name: header[1], steps: job.split(/^ {6}- /m).slice(1) };
  });
}

const installsNode = (step: string) =>
  /uses:\s*actions\/setup-node@/.test(step);
const installsPnpm = (step: string) => /uses:\s*pnpm\/action-setup@/.test(step);
const installsDependencies = (step: string) => /\bpnpm install\b/.test(step);

describe("GitHub workflow toolchain ownership", () => {
  it("pins Node, pnpm, and Rust in repository files", () => {
    expect(readFileSync(".node-version", "utf8").trim()).toMatch(
      /^\d+\.\d+\.\d+$/,
    );
    expect(manifest.packageManager).toMatch(/^pnpm@\d+\.\d+\.\d+$/);
    expect(readFileSync("rust-toolchain.toml", "utf8")).toMatch(
      /^channel = "\d+\.\d+(?:\.\d+)?"$/m,
    );
  });

  it("locks the desktop crate at the manifest version", () => {
    const cargoManifest = readFileSync("src-tauri/Cargo.toml", "utf8");
    const cargoLock = readFileSync("src-tauri/Cargo.lock", "utf8");
    const manifestVersion = cargoManifest.match(
      /^version = "([^"]+)"\r?$/m,
    )?.[1];
    const lockedVersion = cargoLock.match(
      /^name = "cc-switch"\r?\nversion = "([^"]+)"\r?$/m,
    )?.[1];

    expect(manifestVersion).toBeDefined();
    expect(lockedVersion).toBe(manifestVersion);
  });

  it.each([ciWorkflow, ...releaseWorkflows])(
    "%s installs Node and pnpm from the checked-in versions with a frozen lockfile",
    (workflow) => {
      const jobs = workflowJobs(workflow);
      const nodeSteps = jobs.flatMap(({ steps }) => steps.filter(installsNode));
      expect(nodeSteps.length).toBeGreaterThan(0);
      for (const step of nodeSteps) {
        expect(step).toMatch(/^ {10}node-version-file: \.node-version$/m);
        expect(step).not.toMatch(/^ {10}node-version:/m);
      }

      const expectedJobs = pnpmInstallJobs[workflow];
      const installJobs = jobs.filter(({ steps }) =>
        steps.some((step) => installsPnpm(step) || installsDependencies(step)),
      );
      expect(installJobs.map(({ name }) => name).sort()).toEqual(
        Object.keys(expectedJobs).sort(),
      );
      for (const { name, steps } of installJobs) {
        const setupSteps = steps.filter(installsPnpm);
        const installSteps = steps.filter(installsDependencies);
        expect(steps.filter(installsNode), name).toHaveLength(1);
        expect(setupSteps, name).toHaveLength(1);
        expect(installSteps, name).toHaveLength(1);
        expect(setupSteps[0], name).not.toMatch(
          /^ {10}(?:version|package_json_file):/m,
        );
        expect(installSteps[0].split("\n"), name).toContain(
          `        run: pnpm install --frozen-lockfile${expectedJobs[name]}`,
        );
        const nodeIndex = steps.findIndex(installsNode);
        const pnpmIndex = steps.findIndex(installsPnpm);
        const installIndex = steps.findIndex(installsDependencies);
        expect(pnpmIndex, name).toBeGreaterThan(nodeIndex);
        expect(installIndex, name).toBeGreaterThan(pnpmIndex);
      }
    },
  );

  it.each([ciWorkflow, ...releaseWorkflows])(
    "%s installs Rust from rust-toolchain.toml",
    (workflow) => {
      const source = readWorkflow(workflow);
      const setupSteps = source
        .split(/^ {6}- /m)
        .filter((step) => step.startsWith("name: Setup Rust\n"));
      expect(setupSteps).toHaveLength(workflow === ciWorkflow ? 2 : 1);
      for (const step of setupSteps) {
        expect(step).toMatch(
          /^ {8}run: rustup toolchain install --no-self-update$/m,
        );
      }
      expect(source).not.toMatch(/dtolnay\/rust-toolchain@/);
    },
  );

  it.each(releaseWorkflows)(
    "%s verifies the installed pnpm version before it installs dependencies",
    (workflow) => {
      const expectedJobs = pnpmInstallJobs[workflow];
      for (const { name, steps } of workflowJobs(workflow)) {
        if (!Object.prototype.hasOwnProperty.call(expectedJobs, name)) continue;
        const checks = steps.filter((step) =>
          step.startsWith("name: Verify installed pnpm version\n"),
        );
        expect(checks, name).toHaveLength(1);
        const [check] = checks;
        const checkIndex = steps.indexOf(check);
        const setupIndex = steps.findIndex(installsPnpm);
        const installIndex = steps.findIndex(installsDependencies);
        expect(checkIndex, name).toBeGreaterThan(setupIndex);
        expect(checkIndex, name).toBeLessThan(installIndex);
        expect(check, name).toContain(
          `expected="$(node -p "require('./package.json').packageManager.split('@').pop()")"`,
        );
        expect(check, name).toContain('test "$(pnpm --version)" = "$expected"');
      }
    },
  );

  it.each(releaseWorkflows)(
    "%s builds all Rust binaries and Tauri bundles from Cargo.lock",
    (workflow) => {
      const source = readWorkflow(workflow);
      const cargoBuilds = source.match(/\bcargo build\b[^\n]*/g) ?? [];
      expect(cargoBuilds.length).toBeGreaterThan(0);
      for (const build of cargoBuilds) {
        expect(build).toMatch(/\s--locked(?:\s|$)/);
      }

      const tauriBuilds = source.match(/\bpnpm tauri build\b[^\n]*/g) ?? [];
      expect(tauriBuilds.length).toBeGreaterThan(0);
      for (const build of tauriBuilds) {
        expect(build).toMatch(/\s-- --locked(?:; then)?$/);
      }
    },
  );
});
