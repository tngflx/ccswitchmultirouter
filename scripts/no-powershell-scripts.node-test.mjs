import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  assertNoPowerShellScriptPaths,
  checkRepositoryScriptPolicy,
} from "./no-powershell-scripts.mjs";

const repoRoot = path.dirname(path.dirname(fileURLToPath(import.meta.url)));

test("repository ships no tracked PowerShell script files", () => {
  const output = execFileSync("git", ["ls-files", "*.ps1"], {
    cwd: repoRoot,
    encoding: "utf8",
  });
  assert.equal(output.trim(), "");
});

test("package and CI lifecycle commands do not invoke PowerShell script files", () => {
  const packageJson = readFileSync(path.join(repoRoot, "package.json"), "utf8");
  const workflowsDir = path.join(repoRoot, ".github", "workflows");
  const workflows = readdirSync(workflowsDir)
    .filter((name) => /\.ya?ml$/iu.test(name))
    .map((name) => readFileSync(path.join(workflowsDir, name), "utf8"))
    .join("\n");
  assert.doesNotMatch(
    `${packageJson}\n${workflows}`,
    /(?:pwsh|powershell)\b[^\r\n]*-File\b/iu,
  );
  assert.doesNotMatch(
    `${packageJson}\n${workflows}`,
    /scripts\/[^\r\n"']+\.ps1\b/iu,
  );
});

test("script policy rejects mixed-case PowerShell extensions including untracked sources", () => {
  for (const filename of [
    "scripts/New-Task.PS1",
    "nested/module.psm1",
    "nested/module.PSD1",
  ]) {
    assert.throws(
      () => assertNoPowerShellScriptPaths([filename]),
      /PowerShell script files/iu,
    );
  }
  assert.doesNotThrow(() =>
    assertNoPowerShellScriptPaths(["scripts/lifecycle.mjs", "src/main.rs"]),
  );
});

test("repository policy inspects non-ignored untracked inventory and bundle entrypoints", () => {
  assert.throws(
    () =>
      checkRepositoryScriptPolicy({
        repoRoot,
        listFiles: () => ["scripts/forgotten.Ps1"],
      }),
    /forgotten.Ps1/iu,
  );
  assert.throws(
    () =>
      checkRepositoryScriptPolicy({
        repoRoot,
        listFiles: () => [".github/workflows/fixture.yml"],
        readText: () => "run: pwsh -File scripts/forgotten.ps1",
      }),
    /PowerShell script entrypoint/iu,
  );
  assert.throws(
    () =>
      checkRepositoryScriptPolicy({
        repoRoot,
        listFiles: () => ["src-tauri/wix/fixture.wxs"],
        readText: () => '<File Source="generated.PS1"/>',
      }),
    /PowerShell script entrypoint/iu,
  );
});

test("repository policy reads a large inventory before rejecting a late forbidden file", () => {
  const files = Array.from(
    { length: 10_000 },
    (_, index) =>
      `inventory/${String(index).padStart(5, "0")}-${"x".repeat(120)}.txt`,
  );
  files.push("zz-late-forbidden.PS1");
  assert.throws(
    () => checkRepositoryScriptPolicy({ repoRoot, listFiles: () => files }),
    /zz-late-forbidden\.PS1/iu,
  );
});

test("repository policy passes for the current source tree", () => {
  assert.doesNotThrow(() => checkRepositoryScriptPolicy({ repoRoot }));
});
