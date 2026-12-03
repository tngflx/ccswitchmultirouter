import { appendFileSync, readFileSync } from "node:fs";

const BACKEND_JOBS = ["ubuntu-22.04", "windows-latest", "macos-latest"].map(
  (runner) => `Backend Checks (${runner})`,
);
const SEMVER =
  /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

function tomlValue(table, key) {
  return table?.match(new RegExp(`^${key}\\s*=\\s*"([^"\\r\\n]+)"`, "m"))?.[1];
}

function releaseTag(readFile) {
  const sources = {
    "package.json": (text) => JSON.parse(text).version,
    "src-tauri/tauri.conf.json": (text) => JSON.parse(text).version,
    "src-tauri/Cargo.toml": (text) =>
      tomlValue(
        text
          .split(/(?=^\[)/m)
          .find((part) => /^\[package\][ \t]*\r?$/m.test(part)),
        "version",
      ),
    "src-tauri/Cargo.lock": (text) => {
      const matches = text
        .split(/^\[\[package\]\][ \t]*\r?$/m)
        .filter((table) => tomlValue(table, "name") === "cc-switch");
      return matches.length === 1
        ? tomlValue(matches[0], "version")
        : undefined;
    },
  };
  const versions = Object.entries(sources).map(([path, parse]) => {
    let version;
    try {
      version = parse(readFile(path, "utf8"));
    } catch {
      throw new Error(`Could not read the release version from ${path}.`);
    }
    const match = typeof version === "string" && version.match(SEMVER);
    if (
      !match ||
      match[0] !== version ||
      match[1]?.split(".").some((part) => /^0\d+$/.test(part))
    ) {
      throw new Error(`Expected a valid SemVer release version in ${path}.`);
    }
    return version;
  });
  if (new Set(versions).size !== 1) {
    throw new Error(
      `Release versions must match across ${Object.keys(sources).join(", ")}.`,
    );
  }
  return `v${versions[0]}`;
}

function githubApi(fetch, repository, token) {
  return async (path, { body, allowMissing = false } = {}) => {
    const method = body ? "POST" : "GET";
    const operation = `${method} /repos/${repository}${path}`;
    let response;
    try {
      response = await fetch(
        `https://api.github.com/repos/${repository}${path}`,
        {
          method,
          headers: {
            Accept: "application/vnd.github+json",
            Authorization: `Bearer ${token}`,
            "Content-Type": "application/json",
            "X-GitHub-Api-Version": "2022-11-28",
          },
          body: body && JSON.stringify(body),
          redirect: "manual",
          signal: AbortSignal.timeout(30_000),
        },
      );
    } catch {
      throw new Error(`${operation} failed before receiving an HTTP response.`);
    }
    if (allowMissing && response.status === 404) return null;
    if (response.status !== (body ? 201 : 200)) {
      throw new Error(`${operation} failed with HTTP ${response.status}.`);
    }
    let result;
    try {
      result = await response.json();
    } catch {
      throw new Error(
        `${operation} returned invalid JSON (HTTP ${response.status}).`,
      );
    }
    if (!result || typeof result !== "object" || Array.isArray(result)) {
      throw new Error(
        `${operation} returned invalid metadata (HTTP ${response.status}).`,
      );
    }
    return result;
  };
}

async function* records(api, path, key, filters = {}) {
  for (let page = 1; ; page++) {
    const query = new URLSearchParams({
      ...filters,
      per_page: "100",
      page: String(page),
    });
    const data = await api(`${path}?${query}`);
    const items = data[key];
    if (!Array.isArray(items))
      throw new Error(`GitHub omitted ${key} from ${path}.`);
    yield* items;
    if (items.length < 100) return;
  }
}

async function completedBackendTests(api, run, sha) {
  const pending = new Set(BACKEND_JOBS);
  // A failed-jobs rerun leaves successful jobs in their earlier attempts.
  // Use the most recent execution of each required job in this run.
  for (let attempt = run.run_attempt; attempt > 0; attempt--) {
    const path = `/actions/runs/${run.id}/attempts/${attempt}/jobs`;
    for await (const job of records(api, path, "jobs")) {
      if (!pending.has(job?.name)) continue;
      const tests = Array.isArray(job.steps)
        ? job.steps.filter((step) => step?.name === "Run tests")
        : [];
      if (
        job.run_id !== run.id ||
        (job.run_attempt !== undefined && job.run_attempt !== attempt) ||
        job.head_sha !== sha ||
        job.status !== "completed" ||
        job.conclusion !== "success" ||
        tests.length !== 1 ||
        tests[0].status !== "completed" ||
        tests[0].conclusion !== "success"
      ) {
        return false;
      }
      pending.delete(job.name);
    }
    if (pending.size === 0) return true;
  }
  return false;
}

async function requireCi(api, sha) {
  const path = "/actions/workflows/ci.yml/runs";
  for await (const run of records(api, path, "workflow_runs", {
    branch: "main",
    head_sha: sha,
    status: "success",
  })) {
    if (
      run?.head_sha === sha &&
      run.head_branch === "main" &&
      ["push", "workflow_dispatch"].includes(run.event) &&
      run.status === "completed" &&
      run.conclusion === "success" &&
      Number.isSafeInteger(run.id) &&
      run.id > 0 &&
      Number.isSafeInteger(run.run_attempt) &&
      run.run_attempt > 0 &&
      (await completedBackendTests(api, run, sha))
    ) {
      return;
    }
  }
  throw new Error(
    `No passing full CI run found for main at ${sha}. All three Backend Checks must pass the Run tests step.`,
  );
}

function requireTagTarget(ref, name, sha) {
  if (
    ref.ref !== name ||
    ref.object?.type !== "commit" ||
    ref.object.sha !== sha
  ) {
    throw new Error(
      `Release requires ${name} to be a lightweight tag on ${sha}.`,
    );
  }
}

export async function releasePreflight({
  reserveTag = false,
  env = process.env,
  fetch = globalThis.fetch,
  readFile = readFileSync,
  appendFile = appendFileSync,
} = {}) {
  const {
    GITHUB_REF: ref,
    GITHUB_SHA: sha,
    GITHUB_REPOSITORY: repository,
    GITHUB_OUTPUT: output,
    GH_TOKEN: token,
    RELEASE_TAG: validatedTag,
  } = env;
  if (ref !== "refs/heads/main")
    throw new Error("Run the release workflow on main.");
  if (!sha || !/^[a-f0-9]{40}$/.test(sha) || sha.length !== 40)
    throw new Error("Missing or invalid GITHUB_SHA.");
  if (
    !repository ||
    !/^[\w-]+\/[\w.-]+$/.test(repository) ||
    /[\r\n]/.test(repository)
  ) {
    throw new Error("Missing or invalid GITHUB_REPOSITORY.");
  }
  if (!token) throw new Error("GH_TOKEN is required.");
  if (!reserveTag && !output) throw new Error("GITHUB_OUTPUT is required.");

  const tag = releaseTag(readFile);
  if (reserveTag && validatedTag !== tag) {
    throw new Error("RELEASE_TAG must match the checked-out release version.");
  }
  const api = githubApi(fetch, repository, token);
  if (!reserveTag) await requireCi(api, sha);

  const release = await api(`/releases/tags/${encodeURIComponent(tag)}`, {
    allowMissing: true,
  });
  if (release !== null) {
    if (release.tag_name !== tag || typeof release.draft !== "boolean") {
      throw new Error(`GitHub returned invalid release metadata for ${tag}.`);
    }
    if (!release.draft) {
      throw new Error(`Release ${tag} already exists as a published release.`);
    }
  }
  const name = `refs/tags/${tag}`;
  const existing = await api(`/git/ref/tags/${encodeURIComponent(tag)}`, {
    allowMissing: true,
  });
  if (existing) {
    requireTagTarget(existing, name, sha);
  } else if (reserveTag) {
    const created = await api("/git/refs", { body: { ref: name, sha } });
    requireTagTarget(created, name, sha);
  }
  if (!reserveTag) appendFile(output, `tag=${tag}\n`);
  return tag;
}

if (import.meta.main) {
  try {
    const args = process.argv.slice(2);
    const reserveTag = args.length === 1 && args[0] === "--reserve-tag";
    if (args.length && !reserveTag) {
      throw new Error(
        "Usage: node scripts/ci/release-preflight.mjs [--reserve-tag]",
      );
    }
    const tag = await releasePreflight({ reserveTag });
    console.log(
      reserveTag
        ? `Release tag ${tag} is reserved.`
        : `Release preflight passed for ${tag}.`,
    );
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
