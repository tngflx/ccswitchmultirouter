import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parse } from "smol-toml";

const root = fileURLToPath(new URL("../", import.meta.url));
const patchPath = "vendor/tao";

export function assertVendoredTaoResolution({
  manifest,
  lock,
  vendoredManifest,
}) {
  const cargo = parse(manifest);
  const locked = parse(lock);
  const vendored = parse(vendoredManifest).package;
  if (cargo.patch?.["crates-io"]?.tao?.path !== patchPath) {
    throw new Error(`Cargo.toml must patch crates.io tao with ${patchPath}.`);
  }
  if (vendored?.name !== "tao" || typeof vendored.version !== "string") {
    throw new Error(
      `${patchPath}/Cargo.toml must declare the tao crate and version.`,
    );
  }

  if (!Array.isArray(locked.package)) {
    throw new Error("Cargo.lock must contain a resolved package graph.");
  }
  const taoPackages = locked.package.filter(({ name }) => name === "tao");
  if (
    locked.patch?.unused?.some(({ name }) => name === "tao") ||
    taoPackages.length !== 1 ||
    taoPackages[0].source !== undefined ||
    taoPackages[0].version !== vendored.version
  ) {
    throw new Error(
      `Cargo.lock must resolve only the vendored tao ${vendored.version}. Update the Tauri dependencies and the Windows session shutdown patch together.`,
    );
  }

  const dependencyChain = ["cc-switch", "tauri", "tauri-runtime-wry", "tao"];
  for (const [index, name] of dependencyChain.slice(0, -1).entries()) {
    const packages = locked.package.filter((entry) => entry.name === name);
    const dependency = dependencyChain[index + 1];
    const dependencies = packages[0]?.dependencies;
    if (
      packages.length !== 1 ||
      !Array.isArray(dependencies) ||
      !dependencies.includes(dependency)
    ) {
      throw new Error(
        `Cargo.lock must resolve ${name} to a single ${dependency} dependency.`,
      );
    }
  }
}

export function checkVendoredTao(repoRoot = root) {
  const tauriRoot = path.join(repoRoot, "src-tauri");
  assertVendoredTaoResolution({
    manifest: readFileSync(path.join(tauriRoot, "Cargo.toml"), "utf8"),
    lock: readFileSync(path.join(tauriRoot, "Cargo.lock"), "utf8"),
    vendoredManifest: readFileSync(
      path.join(tauriRoot, patchPath, "Cargo.toml"),
      "utf8",
    ),
  });
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href
) {
  try {
    checkVendoredTao();
    console.log("Cargo.lock resolves Tauri to the vendored tao crate.");
  } catch (error) {
    console.error(`Vendored tao check failed. ${error.message}`);
    process.exitCode = 1;
  }
}
