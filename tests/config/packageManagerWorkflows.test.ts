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

function readWorkflow(name: string) {
  return readFileSync(".github/workflows/" + name, "utf8").replace(
    /\r\n/g,
    "\n",
  );
}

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
      const source = readWorkflow(workflow);
      const steps = source.split(/^ {6}- /m);
      const nodeSteps = steps.filter((step) =>
        /uses:\s*actions\/setup-node@/.test(step),
      );
      expect(nodeSteps.length).toBeGreaterThan(0);
      for (const step of nodeSteps) {
        expect(step).toMatch(/^ {10}node-version-file: \.node-version$/m);
        expect(step).not.toMatch(/^ {10}node-version:/m);
      }

      const pnpmSteps = steps.filter((step) =>
        /uses:\s*pnpm\/action-setup@/.test(step),
      );
      const installs = source.match(
        /^ {8}run: pnpm install --frozen-lockfile$/gm,
      );
      const setupCount = workflow === ciWorkflow ? 2 : 1;
      expect(pnpmSteps).toHaveLength(setupCount);
      expect(installs).toHaveLength(setupCount);
      for (const step of pnpmSteps) {
        expect(step).not.toMatch(/^ {10}(?:version|package_json_file):/m);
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
      const steps = readWorkflow(workflow).split(/^ {6}- /m);
      const checkIndex = steps.findIndex((step) =>
        step.startsWith("name: Verify installed pnpm version\n"),
      );
      const setupIndex = steps.findIndex((step) =>
        /uses:\s*pnpm\/action-setup@/.test(step),
      );
      const installIndex = steps.findIndex((step) =>
        step.includes("run: pnpm install --frozen-lockfile"),
      );
      expect(checkIndex).toBeGreaterThan(setupIndex);
      expect(checkIndex).toBeLessThan(installIndex);
      expect(steps[checkIndex]).toContain(
        `expected="$(node -p "require('./package.json').packageManager.split('@').pop()")"`,
      );
      expect(steps[checkIndex]).toContain(
        'test "$(pnpm --version)" = "$expected"',
      );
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
