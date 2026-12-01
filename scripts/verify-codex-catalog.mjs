import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { spawnSync } from "node:child_process";
import { runVerifiedVitest } from "./run-unit-tests.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));
const catalogTestFiles = [
  "src/lib/codexCatalogSchema.test.ts",
  "src/lib/codexConfigSanitizer.test.ts",
  "src/lib/codexCatalogReconciliation.test.ts",
  "src/lib/codexMultiRouterWizard.test.ts",
  "tests/lib/codexDesktopReasoningProjection.test.ts",
  "tests/lib/codexDesktopBooleanAdapter.test.ts",
  "tests/lib/codexDesktopBooleanReasoning.test.ts",
  "tests/lib/codexIncludedModelReasoningProjection.test.ts",
  "tests/lib/codexDesktopClientDiscovery.test.ts",
  "tests/lib/codexDesktopScopeOwnership.test.ts",
  "tests/lib/codexDesktopPickerDiagnostics.test.ts",
  "tests/components/CodexMultiRouterWizard.test.tsx",
  "tests/components/CodexFormFields.test.tsx",
  "tests/components/ProviderForm.codexPreset.test.tsx",
  "tests/hooks/useCodexConfigState.catalog.test.ts",
  "tests/utils/codexSpawnAgentCandidates.test.ts",
  "src/utils/codexSpawnAgentCandidates.test.ts",
  "src/components/codex/CodexRouterWorkspacePage.test.ts",
];

export async function verifyCodexCatalog({ fullUnitSuite = false } = {}) {
  const checks = [
    ["scripts/check-codex-catalog-readers.mjs"],
    ["--test", "scripts/check-codex-catalog-readers.node-test.mjs"],
    ["--test", "scripts/vitest-discovery.node-test.mjs"],
  ];
  for (const args of checks) {
    const result = spawnSync(process.execPath, args, {
      cwd: root,
      stdio: "inherit",
      windowsHide: true,
    });
    if (result.error || result.status !== 0) {
      throw new Error(`Catalog verification failed: node ${args.join(" ")}`, {
        cause: result.error,
      });
    }
  }
  const result = await runVerifiedVitest(
    fullUnitSuite ? [] : catalogTestFiles,
    {
      requiredFiles: catalogTestFiles,
    },
  );
  console.log(
    `[catalog:verify] Verified completion: ${result.files} files, ${result.tests} tests.`,
  );
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href
) {
  const args = process.argv.slice(2);
  const fullUnitSuite = args.length === 1 && args[0] === "--with-unit-suite";
  if (args.length && !fullUnitSuite) {
    throw new Error("Usage: pnpm catalog:verify [--with-unit-suite]");
  }
  await verifyCodexCatalog({ fullUnitSuite });
}
