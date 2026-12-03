import { execFileSync } from "node:child_process";
import {
  appendFileSync,
  mkdtempSync,
  readFileSync,
  rmdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { isAbsolute, join, resolve } from "node:path";

const commentPrefix = "untrusted comment:";
const preparedFilename = "ccswitchmulti-tauri-signing.key";

function decodeBase64(value) {
  const text = value?.replace(/[ \t\r\n]/g, "");
  if (!text || !/^[A-Za-z0-9+/]+={0,2}$/.test(text)) return null;
  const decoded = Buffer.from(text, "base64");
  return decoded.toString("base64").replace(/=+$/, "") ===
    text.replace(/=+$/, "")
    ? decoded
    : null;
}

function boxLines(text) {
  return text?.trim().split(/\r?\n/) ?? [];
}

export function normalizeSigningKey(input) {
  let lines = boxLines(input);
  if (!lines[0]?.startsWith(commentPrefix)) {
    const decoded = decodeBase64(input);
    lines = boxLines(decoded?.toString("utf8"));
    if (decoded && !lines[0]?.startsWith(commentPrefix)) {
      lines = [
        `${commentPrefix} tauri signing key`,
        decoded.toString("base64"),
      ];
    }
  }
  const payload = lines.length === 2 ? decodeBase64(lines[1]) : null;
  if (!lines[0]?.startsWith(commentPrefix) || !payload) {
    throw new Error(
      "TAURI_SIGNING_PRIVATE_KEY must be a minisign key box or its base64 encoding.",
    );
  }
  // Tauri reads base64 of the two-line minisign box, even from a file path.
  return Buffer.from(`${lines[0]}\n${payload.toString("base64")}\n`).toString(
    "base64",
  );
}

function runnerTemp(env) {
  if (
    !env.RUNNER_TEMP ||
    !isAbsolute(env.RUNNER_TEMP) ||
    /[\r\n]/.test(env.RUNNER_TEMP)
  ) {
    throw new Error("RUNNER_TEMP must be an absolute runner directory.");
  }
  return resolve(env.RUNNER_TEMP);
}

export function prepareSigningKey(env = process.env) {
  const path = join(runnerTemp(env), preparedFilename);
  if (!env.GITHUB_ENV) throw new Error("GITHUB_ENV is required.");
  writeFileSync(path, normalizeSigningKey(env.RELEASE_SIGNING_KEY_SECRET), {
    flag: "wx",
    mode: 0o600,
  });
  appendFileSync(env.GITHUB_ENV, `TAURI_SIGNING_PRIVATE_KEY=${path}\n`);
  return path;
}

export function cleanSigningKey(env = process.env) {
  rmSync(join(runnerTemp(env), preparedFilename), { force: true });
}

function minisignKeyId(packet, length, algorithms, message) {
  // Both public keys and signatures start with the algorithm and 8-byte key ID.
  if (
    packet?.length !== length ||
    !algorithms.includes(packet.subarray(0, 2).toString())
  ) {
    throw new Error(message);
  }
  return packet.subarray(2, 10);
}

export function readUpdaterKeyId(
  config = JSON.parse(readFileSync("src-tauri/tauri.conf.json", "utf8")),
) {
  const pubkey = config.plugins?.updater?.pubkey;
  const lines = boxLines(
    decodeBase64(typeof pubkey === "string" ? pubkey : undefined)?.toString(
      "utf8",
    ),
  );
  return minisignKeyId(
    lines.length === 2 && lines[0].startsWith(commentPrefix)
      ? decodeBase64(lines[1])
      : null,
    42,
    ["Ed"],
    "Invalid minisign public key in src-tauri/tauri.conf.json.",
  );
}

export function requireUpdaterSignature(signature, updaterKeyId, name) {
  const lines = boxLines(decodeBase64(signature)?.toString("utf8"));
  const keyId = minisignKeyId(
    lines.length === 4 &&
      lines[0].startsWith(commentPrefix) &&
      lines[2].startsWith("trusted comment: ") &&
      decodeBase64(lines[3])?.length === 64
      ? decodeBase64(lines[1])
      : null,
    74,
    ["Ed", "ED"],
    `Invalid updater signature: ${name}.`,
  );
  if (!keyId.equals(updaterKeyId)) {
    throw new Error(
      `${name} does not match the configured Tauri updater public key.`,
    );
  }
}

function signProbe({ env, path, probe }) {
  const signerEnv = {
    ...env,
    TAURI_SIGNING_PRIVATE_KEY_PASSWORD:
      env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? "",
  };
  delete signerEnv.RELEASE_SIGNING_KEY_SECRET;
  // The signer CLI uses a distinct file flag from the build environment.
  delete signerEnv.TAURI_SIGNING_PRIVATE_KEY;
  delete signerEnv.TAURI_SIGNING_PRIVATE_KEY_PATH;
  try {
    execFileSync(
      process.execPath,
      [
        resolve("node_modules/@tauri-apps/cli/tauri.js"),
        "signer",
        "sign",
        "--private-key-path",
        path,
        probe,
      ],
      {
        env: signerEnv,
        stdio: ["ignore", "pipe", "pipe"],
        timeout: 30000,
        windowsHide: true,
      },
    );
  } catch {
    throw new Error(
      "Tauri could not sign the release probe. Check the updater signing key and password.",
    );
  }
}

export function checkSigningKey({
  env = process.env,
  updaterKeyId = readUpdaterKeyId(),
  sign = signProbe,
} = {}) {
  const normalized = normalizeSigningKey(env.RELEASE_SIGNING_KEY_SECRET);
  const dir = mkdtempSync(
    join(runnerTemp(env), "ccswitchmulti-signing-probe-"),
  );
  const path = join(dir, preparedFilename);
  const probe = join(dir, "probe.txt");
  const signature = `${probe}.sig`;
  try {
    writeFileSync(path, normalized, { flag: "wx", mode: 0o600 });
    writeFileSync(probe, "Tauri updater signing check.\n", { flag: "wx" });
    sign({ env, path, probe });
    requireUpdaterSignature(
      readFileSync(signature, "utf8"),
      updaterKeyId,
      "Signing probe",
    );
  } finally {
    for (const file of [path, probe, signature]) rmSync(file, { force: true });
    rmdirSync(dir);
  }
}

if (import.meta.main) {
  try {
    switch (process.argv[2]) {
      case "--check":
        checkSigningKey();
        break;
      case "--prepare":
        prepareSigningKey();
        break;
      case "--clean":
        cleanSigningKey();
        break;
      default:
        throw new Error("Expected --check, --prepare, or --clean.");
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
