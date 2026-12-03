import { readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  readUpdaterKeyId,
  requireUpdaterSignature,
} from "./release-signing.mjs";

const updaterAssets = {
  "darwin-aarch64": "macOS.tar.gz",
  "darwin-x86_64": "macOS.tar.gz",
  "windows-x86_64": "Windows-Setup.exe",
  "windows-aarch64": "Windows-arm64-Setup.exe",
  "linux-x86_64": "Linux-x86_64.AppImage",
  "linux-aarch64": "Linux-arm64.AppImage",
};

const portableAssets = ["Windows-Portable.zip", "Windows-arm64-Portable.zip"];

function requireReleaseFile(path, asset) {
  const info = statSync(path, { throwIfNoEntry: false });
  if (!info?.isFile() || info.size === 0) {
    throw new Error(`Missing or empty release file: ${asset}`);
  }
}

export function writeUpdaterManifest({
  directory,
  tag,
  repository,
  now,
  updaterKeyId = readUpdaterKeyId(),
}) {
  const baseUrl = `https://github.com/${repository}/releases/download/${encodeURIComponent(tag)}`;
  for (const suffix of portableAssets) {
    const asset = `CCSwitchMulti-${tag}-${suffix}`;
    requireReleaseFile(join(directory, asset), asset);
  }

  // Both macOS entries point to the same universal archive and signature.
  const entriesByAsset = new Map();
  for (const suffix of new Set(Object.values(updaterAssets))) {
    const asset = `CCSwitchMulti-${tag}-${suffix}`;
    const path = join(directory, asset);
    requireReleaseFile(path, asset);
    requireReleaseFile(`${path}.sig`, `${asset}.sig`);
    const signature = readFileSync(`${path}.sig`, "utf8").trim();
    if (!signature) throw new Error(`Empty updater signature: ${asset}.sig`);
    requireUpdaterSignature(signature, updaterKeyId, `${asset}.sig`);
    entriesByAsset.set(suffix, {
      signature,
      url: `${baseUrl}/${encodeURIComponent(asset)}`,
    });
  }
  const platforms = Object.fromEntries(
    Object.entries(updaterAssets).map(([platform, suffix]) => [
      platform,
      entriesByAsset.get(suffix),
    ]),
  );
  const manifest = {
    version: tag.slice(1),
    notes: `Release ${tag}`,
    pub_date: now.toISOString(),
    platforms,
  };
  writeFileSync(
    join(directory, "latest.json"),
    JSON.stringify(manifest, null, 2) + "\n",
  );
  return manifest;
}

if (import.meta.main) {
  const { RELEASE_TAG: tag, GITHUB_REPOSITORY: repository } = process.env;
  if (!tag || !repository) {
    throw new Error("RELEASE_TAG and GITHUB_REPOSITORY are required.");
  }
  writeUpdaterManifest({
    directory: "release-assets",
    tag,
    repository,
    now: new Date(),
  });
}
