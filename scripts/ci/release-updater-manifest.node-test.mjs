import assert from "node:assert/strict";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { readUpdaterKeyId } from "./release-signing.mjs";
import { writeUpdaterManifest } from "./release-updater-manifest.mjs";

const prefix = "ccsm-updater-manifest-";
const temp = realpathSync(tmpdir());
const version = "3.20.4-18+build.7";
const tag = `v${version}`;
const repository = "test-owner/test-repo";
const now = new Date("2026-12-01T12:34:56.000Z");
const supportedPlatforms = {
  "darwin-aarch64": "macOS.tar.gz",
  "darwin-x86_64": "macOS.tar.gz",
  "windows-x86_64": "Windows-Setup.exe",
  "windows-aarch64": "Windows-arm64-Setup.exe",
  "linux-x86_64": "Linux-x86_64.AppImage",
  "linux-aarch64": "Linux-arm64.AppImage",
};
const assets = [...new Set(Object.values(supportedPlatforms))];
const portableAssets = ["Windows-Portable.zip", "Windows-arm64-Portable.zip"];
// These synthetic packets contain a test key ID and placeholder data.
const testKeyId = Buffer.from("testkey1");
const wrongKeyId = Buffer.from("testkey2");
let scratch;
let fixtureCount = 0;

before(() => {
  scratch = mkdtempSync(join(temp, prefix));
});

after(() => {
  if (!scratch) return;
  const directory = realpathSync(scratch);
  assert.equal(directory, scratch);
  assert.equal(dirname(directory), temp);
  assert.ok(basename(directory).startsWith(prefix));
  rmSync(directory, { recursive: true });
});

function assetName(suffix) {
  return `CCSwitchMulti-${tag}-${suffix}`;
}

function signatureFor(suffix, updaterKeyId) {
  const packet = Buffer.concat([
    Buffer.from("ED"),
    updaterKeyId,
    Buffer.alloc(64),
  ]);
  const box = [
    "untrusted comment: synthetic fixture signature",
    packet.toString("base64"),
    `trusted comment: synthetic ${suffix}`,
    Buffer.alloc(64).toString("base64"),
  ];
  return Buffer.from(box.join("\n") + "\n").toString("base64");
}

function fixture({ useDefaultKey = false } = {}) {
  const updaterKeyId = useDefaultKey ? readUpdaterKeyId() : testKeyId;
  const directory = join(scratch, String(++fixtureCount));
  mkdirSync(directory);
  for (const suffix of assets) {
    const path = join(directory, assetName(suffix));
    writeFileSync(path, "mock package bytes");
    writeFileSync(`${path}.sig`, ` ${signatureFor(suffix, updaterKeyId)}\r\n`);
  }
  for (const suffix of portableAssets) {
    writeFileSync(
      join(directory, assetName(suffix)),
      "mock portable ZIP bytes",
    );
  }
  return {
    path: (suffix) => join(directory, assetName(suffix)),
    manifest: join(directory, "latest.json"),
    write: () =>
      writeUpdaterManifest({
        directory,
        tag,
        repository,
        now,
        ...(!useDefaultKey && { updaterKeyId }),
      }),
  };
}

test("writes a signed updater entry for every platform, sharing the universal macOS bundle", () => {
  const release = fixture();
  const manifest = release.write();
  const encodedTag = "v3.20.4-18%2Bbuild.7";
  const baseUrl = `https://github.com/${repository}/releases/download/${encodedTag}`;
  assert.deepEqual(manifest, {
    version,
    notes: `Release ${tag}`,
    pub_date: "2026-12-01T12:34:56.000Z",
    platforms: Object.fromEntries(
      Object.entries(supportedPlatforms).map(([platform, suffix]) => [
        platform,
        {
          signature: signatureFor(suffix, testKeyId),
          url: `${baseUrl}/CCSwitchMulti-${encodedTag}-${suffix}`,
        },
      ]),
    ),
  });
  assert.deepEqual(
    manifest.platforms["darwin-aarch64"],
    manifest.platforms["darwin-x86_64"],
  );
  const text = readFileSync(release.manifest, "utf8");
  assert.deepEqual(JSON.parse(text), manifest);
  assert.ok(text.endsWith("\n"));
});

for (const suffix of assets) {
  for (const fileSuffix of [suffix, `${suffix}.sig`]) {
    for (const problem of ["missing", "zero-size"]) {
      test(`rejects a ${problem} ${fileSuffix}`, () => {
        const release = fixture();
        const path = release.path(fileSuffix);
        if (problem === "missing") unlinkSync(path);
        else writeFileSync(path, "");

        assert.throws(release.write, {
          message: `Missing or empty release file: ${assetName(fileSuffix)}`,
        });
        assert.equal(existsSync(release.manifest), false);
      });
    }
  }

  test(`rejects whitespace-only ${suffix}.sig`, () => {
    const release = fixture();
    const signature = `${suffix}.sig`;
    writeFileSync(release.path(signature), " \r\n\t");

    assert.throws(release.write, {
      message: `Empty updater signature: ${assetName(signature)}`,
    });
    assert.equal(existsSync(release.manifest), false);
  });
}

test("validates signatures against the repository updater key by default", () => {
  const release = fixture({ useDefaultKey: true });
  assert.equal(
    release.write().platforms["windows-x86_64"].signature,
    signatureFor("Windows-Setup.exe", readUpdaterKeyId()),
  );
});

for (const suffix of assets) {
  test(`rejects a malformed ${suffix}.sig`, () => {
    const release = fixture();
    const signature = `${suffix}.sig`;
    writeFileSync(release.path(signature), "not a minisign signature");

    assert.throws(release.write, {
      message: `Invalid updater signature: ${assetName(signature)}.`,
    });
    assert.equal(existsSync(release.manifest), false);
  });

  test(`rejects a ${suffix}.sig for a different updater key ID`, () => {
    const release = fixture();
    const signature = `${suffix}.sig`;
    writeFileSync(release.path(signature), signatureFor(suffix, wrongKeyId));

    assert.throws(release.write, {
      message: `${assetName(signature)} does not match the configured Tauri updater public key.`,
    });
    assert.equal(existsSync(release.manifest), false);
  });
}

for (const suffix of portableAssets) {
  for (const problem of ["missing", "zero-size"]) {
    test(`rejects a ${problem} ${suffix}`, () => {
      const release = fixture();
      const path = release.path(suffix);
      if (problem === "missing") unlinkSync(path);
      else writeFileSync(path, "");

      assert.throws(release.write, {
        message: `Missing or empty release file: ${assetName(suffix)}`,
      });
      assert.equal(existsSync(release.manifest), false);
    });
  }
}
