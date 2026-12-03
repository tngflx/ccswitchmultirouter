import assert from "node:assert/strict";
import {
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import {
  checkSigningKey,
  cleanSigningKey,
  normalizeSigningKey,
  prepareSigningKey,
  readUpdaterKeyId,
  requireUpdaterSignature,
} from "./release-signing.mjs";

// These are format fixtures. No actual key material is needed for these tests.
const encode = (text) => Buffer.from(text).toString("base64");
const payload = encode("redacted\nplaceholder");
const keyBox = `untrusted comment: tauri signing key\n${payload}\n`;
const keyId = Buffer.from("key-id01");
const otherId = Buffer.from("key-id02");

function packet(algorithm, id, bytes) {
  const data = Buffer.concat([Buffer.from(algorithm), id, Buffer.alloc(bytes)]);
  const trusted =
    bytes === 32
      ? ""
      : `trusted comment: mock signature\n${encode(Buffer.alloc(64))}\n`;
  return `untrusted comment: mock packet\n${encode(data)}\n${trusted}`;
}

function inScratch(t) {
  const temp = realpathSync(tmpdir());
  const dir = mkdtempSync(join(temp, "ccsm-signing-test-"));
  t.after(() => {
    assert.equal(realpathSync(dir), dir);
    assert.equal(dirname(dir), temp);
    rmSync(dir, { recursive: true });
  });
  return dir;
}

test("normalizes all existing key formats and CRLF", () => {
  for (const input of [
    keyBox,
    keyBox.replaceAll("\n", "\r\n"),
    encode(keyBox),
    payload,
  ]) {
    assert.equal(normalizeSigningKey(input), encode(keyBox));
  }
});

test("rejects missing or malformed signing keys without leaking their contents", () => {
  for (const input of [
    undefined,
    "",
    "test-not-a-key",
    "untrusted comment: mock\ninvalid!\n",
  ]) {
    assert.throws(() => normalizeSigningKey(input), {
      message:
        "TAURI_SIGNING_PRIVATE_KEY must be a minisign key box or its base64 encoding.",
    });
  }
});

test("prepares an encoded key file and exports only its path", (t) => {
  const dir = inScratch(t);
  const env = {
    RUNNER_TEMP: dir,
    GITHUB_ENV: join(dir, "github-env"),
    RELEASE_SIGNING_KEY_SECRET: keyBox,
  };
  const path = prepareSigningKey(env);
  assert.equal(readFileSync(path, "utf8"), encode(keyBox));
  assert.equal(
    readFileSync(env.GITHUB_ENV, "utf8"),
    `TAURI_SIGNING_PRIVATE_KEY=${path}\n`,
  );
  cleanSigningKey(env);
  assert.throws(() => readFileSync(path), { code: "ENOENT" });
});

test("validates Tauri signature packets against the configured public key ID", () => {
  const id = readUpdaterKeyId({
    plugins: { updater: { pubkey: encode(packet("Ed", keyId, 32)) } },
  });
  assert.deepEqual(id, keyId);
  requireUpdaterSignature(encode(packet("ED", keyId, 64)), id, "fixture.sig");
  assert.throws(
    () =>
      requireUpdaterSignature(
        encode(packet("ED", otherId, 64)),
        id,
        "fixture.sig",
      ),
    /fixture\.sig.*does not match/i,
  );
  assert.throws(
    () =>
      requireUpdaterSignature(
        encode(packet("ED", keyId, 8)),
        id,
        "fixture.sig",
      ),
    /invalid.*fixture\.sig/i,
  );
});

test("probes the private key before packaging and removes its own temp files", (t) => {
  const dir = inScratch(t);
  const env = {
    RUNNER_TEMP: dir,
    RELEASE_SIGNING_KEY_SECRET: keyBox,
  };
  let probeKey;
  checkSigningKey({
    env,
    updaterKeyId: keyId,
    sign({ path, probe }) {
      probeKey = path;
      assert.equal(readFileSync(path, "utf8"), encode(keyBox));
      writeFileSync(`${probe}.sig`, encode(packet("ED", keyId, 64)));
    },
  });
  assert.throws(() => readFileSync(probeKey), { code: "ENOENT" });
  assert.throws(
    () =>
      checkSigningKey({
        env,
        updaterKeyId: keyId,
        sign({ probe }) {
          writeFileSync(`${probe}.sig`, encode(packet("ED", otherId, 64)));
        },
      }),
    /does not match/i,
  );
});
