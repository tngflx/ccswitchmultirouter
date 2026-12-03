import assert from "node:assert/strict";
import { test } from "node:test";
import { releasePreflight } from "./release-preflight.mjs";

const version = "3.20.4-18";
const tag = `v${version}`;
const sha = "a".repeat(40);
const repository = "test-owner/test-repo";
const workflowRuns = "/actions/workflows/ci.yml/runs";
const tagRef = { ref: `refs/tags/${tag}`, object: { type: "commit", sha } };
const run = {
  id: 1234,
  run_attempt: 1,
  head_branch: "main",
  head_sha: sha,
  event: "push",
  status: "completed",
  conclusion: "success",
};
const runners = ["ubuntu-22.04", "windows-latest", "macos-latest"];

function backendJob(
  runner,
  {
    attempt = 1,
    testResult = "success",
    runId = run.id,
    conclusion = "success",
  } = {},
) {
  return {
    name: `Backend Checks (${runner})`,
    run_id: runId,
    run_attempt: attempt,
    head_sha: sha,
    status: "completed",
    conclusion,
    steps: [{ name: "Run tests", status: "completed", conclusion: testResult }],
  };
}

function manifests(value = version) {
  return {
    "package.json": JSON.stringify({ version: value }),
    "src-tauri/tauri.conf.json": JSON.stringify({ version: value }),
    "src-tauri/Cargo.toml": `[package]\r\nname = "cc-switch"\r\nversion = "${value}"\r\n\r\n[dependencies]\r\n`,
    "src-tauri/Cargo.lock": [
      `[[package]]\nname = "other-project"\nversion = "0.0.1"`,
      `[[package]]\nname = "cc-switch"\nversion = "${value}"`,
      `[[package]]\nname = "other-project"\nversion = "0.0.2"`,
    ].join("\n\n"),
  };
}

function fixture({
  runs = [run],
  jobsByAttempt = { 1: runners.map((runner) => backendJob(runner)) },
  env = {},
  files = manifests(),
  release,
  existingRef,
  createdRef = tagRef,
  statuses = {},
} = {}) {
  const calls = [];
  const outputs = [];
  const execute = (options) =>
    releasePreflight({
      ...options,
      env: {
        GITHUB_REF: "refs/heads/main",
        GITHUB_SHA: sha,
        GITHUB_REPOSITORY: repository,
        GITHUB_OUTPUT: "test-output",
        GH_TOKEN: "synthetic-placeholder",
        ...env,
      },
      readFile: (path) => files[path],
      appendFile: (path, text) => outputs.push({ path, text }),
      fetch: async (url, options) => {
        const target = new URL(url);
        const base = `/repos/${repository}`;
        assert.equal(target.origin, "https://api.github.com");
        assert.ok(target.pathname.startsWith(base));
        const path = target.pathname.slice(base.length);
        const page = Number(target.searchParams.get("page"));
        const body = options.body ? JSON.parse(options.body) : undefined;
        calls.push({ path, method: options.method, page, body });
        if (statuses[path])
          return new Response("private-response-placeholder", {
            status: statuses[path],
          });
        if (path === workflowRuns) {
          assert.equal(target.searchParams.get("branch"), "main");
          assert.equal(target.searchParams.get("head_sha"), sha);
          assert.equal(target.searchParams.get("status"), "success");
          return Response.json({
            workflow_runs: runs.slice((page - 1) * 100, page * 100),
          });
        }
        const attempt = path.match(
          /^\/actions\/runs\/\d+\/attempts\/(\d+)\/jobs$/,
        )?.[1];
        if (attempt) {
          const jobs = jobsByAttempt[attempt] ?? [];
          return Response.json({
            jobs: jobs.slice((page - 1) * 100, page * 100),
          });
        }
        if (path === `/releases/tags/${tag}`)
          return release
            ? Response.json(release)
            : new Response(null, { status: 404 });
        if (path === `/git/ref/tags/${tag}`)
          return existingRef
            ? Response.json(existingRef)
            : new Response(null, { status: 404 });
        if (path === "/git/refs")
          return Response.json(createdRef, { status: 201 });
        throw new Error(`Unexpected API call to ${path}`);
      },
    });
  return { execute, calls, outputs };
}

async function rejectedWithoutTag(options, reason) {
  const { execute, calls, outputs } = fixture(options);
  await assert.rejects(execute, reason);
  assert.equal(
    calls.some(({ method }) => method !== "GET"),
    false,
  );
  assert.deepEqual(outputs, []);
  return calls;
}

test("checks the CI-verified SHA and writes the release output without creating a tag", async () => {
  const { execute, calls, outputs } = fixture();
  assert.equal(await execute(), tag);
  assert.deepEqual(
    calls.map(({ method, path }) => `${method} ${path}`),
    [
      `GET ${workflowRuns}`,
      `GET /actions/runs/${run.id}/attempts/1/jobs`,
      `GET /releases/tags/${tag}`,
      `GET /git/ref/tags/${tag}`,
    ],
  );
  assert.deepEqual(outputs, [{ path: "test-output", text: `tag=${tag}\n` }]);
});

test("uses the newest job result across attempts of a failed-jobs rerun", async () => {
  const { execute, calls } = fixture({
    runs: [{ ...run, run_attempt: 2, event: "workflow_dispatch" }],
    jobsByAttempt: {
      1: [
        backendJob(runners[0]),
        backendJob(runners[1]),
        backendJob(runners[2], {
          conclusion: "failure",
          testResult: "failure",
        }),
      ],
      2: [backendJob(runners[2], { attempt: 2 })],
    },
  });
  assert.equal(await execute(), tag);
  assert.match(calls[1].path, /attempts\/2\/jobs$/);
  assert.match(calls[2].path, /attempts\/1\/jobs$/);
});

test("accepts omitted job attempt metadata from the attempt-scoped endpoint", async () => {
  const jobs = runners.map((runner) => backendJob(runner));
  for (const job of jobs) delete job.run_attempt;
  const { execute } = fixture({ jobsByAttempt: { 1: jobs } });
  assert.equal(await execute(), tag);
});

test("rejects a job whose attempt metadata contradicts the scoped endpoint", async () => {
  await rejectedWithoutTag(
    {
      jobsByAttempt: {
        1: runners.map((runner) => backendJob(runner, { attempt: 2 })),
      },
    },
    /No passing full CI run/,
  );
});

test("a successful docs-only workflow does not satisfy the full CI gate", async () => {
  await rejectedWithoutTag(
    {
      jobsByAttempt: {
        1: runners.map((runner) =>
          backendJob(runner, { testResult: "skipped" }),
        ),
      },
    },
    /No passing full CI run/,
  );
});

test("requires a positive Run tests result for each platform and never borrows a prior attempt's replaced result", async () => {
  await rejectedWithoutTag(
    {
      runs: [{ ...run, run_attempt: 2 }],
      jobsByAttempt: {
        1: runners.map((runner) => backendJob(runner)),
        2: [backendJob(runners[0], { attempt: 2, testResult: "skipped" })],
      },
    },
    /No passing full CI run/,
  );
  await rejectedWithoutTag(
    {
      jobsByAttempt: {
        1: runners.slice(1).map((runner) => backendJob(runner)),
      },
    },
    /No passing full CI run/,
  );
  await rejectedWithoutTag(
    {
      jobsByAttempt: {
        1: runners.map((runner) => backendJob(runner, { runId: 99 })),
      },
    },
    /No passing full CI run/,
  );
});

test("ignores another branch, event, SHA, uncompleted run, and failure", async () => {
  const calls = await rejectedWithoutTag(
    {
      runs: [
        { ...run, head_branch: "feature" },
        { ...run, head_sha: "b".repeat(40) },
        { ...run, event: "pull_request" },
        { ...run, status: "in_progress" },
        { ...run, conclusion: "failure" },
      ],
    },
    /No passing full CI run/,
  );
  assert.deepEqual(
    calls.map(({ path }) => path),
    [workflowRuns],
  );
});

test("follows pagination for the CI runs and their jobs", async () => {
  const { execute, calls } = fixture({
    runs: [...Array(100).fill({ ...run, event: "pull_request" }), run],
    jobsByAttempt: {
      1: [
        ...Array(100).fill({ name: "unrelated" }),
        ...runners.map((runner) => backendJob(runner)),
      ],
    },
  });
  assert.equal(await execute(), tag);
  assert.deepEqual(
    calls.slice(0, 4).map(({ page }) => page),
    [1, 2, 1, 2],
  );
});

test("rejects version drift or unsafe versions before contacting GitHub", async () => {
  const files = manifests();
  const lockfile = "src-tauri/Cargo.lock";
  const calls = await rejectedWithoutTag(
    {
      files: {
        ...files,
        [lockfile]: files[lockfile].replace(version, "3.20.4-19"),
      },
    },
    /Release versions must match/,
  );
  assert.deepEqual(calls, []);
  await rejectedWithoutTag(
    { files: manifests(`${version}\nother=value`) },
    /valid SemVer/,
  );
  await rejectedWithoutTag({ files: manifests("3.20.4-018") }, /valid SemVer/);
  await rejectedWithoutTag(
    { files: { ...files, [lockfile]: files[lockfile].repeat(2) } },
    /valid SemVer release version in src-tauri\/Cargo.lock/,
  );
  await rejectedWithoutTag(
    {
      files: {
        ...files,
        "src-tauri/Cargo.toml": `[package]\nname = "cc-switch"\n[workspace.package]\nversion = "${version}"\n`,
      },
    },
    /valid SemVer release version in src-tauri\/Cargo.toml/,
  );
});

test("starts only on main with the required GitHub metadata", async () => {
  const calls = await rejectedWithoutTag(
    { env: { GITHUB_REF: `refs/tags/${tag}` } },
    /workflow on main/,
  );
  assert.deepEqual(calls, []);
  await rejectedWithoutTag(
    { env: { GITHUB_SHA: "a".repeat(7) } },
    /invalid GITHUB_SHA/,
  );
  await rejectedWithoutTag(
    { env: { GITHUB_REPOSITORY: "bad/owner/extra" } },
    /invalid GITHUB_REPOSITORY/,
  );
  await rejectedWithoutTag({ env: { GH_TOKEN: "" } }, /GH_TOKEN is required/);
});

test("reuses an exact-SHA tag before the release has been published", async () => {
  const { execute, calls, outputs } = fixture({
    existingRef: tagRef,
  });
  assert.equal(await execute(), tag);
  assert.equal(
    calls.every(({ method }) => method === "GET"),
    true,
  );
  assert.deepEqual(outputs, [{ path: "test-output", text: `tag=${tag}\n` }]);
});

test("refuses published, wrong-SHA, and annotated tag collisions without touching the ref", async () => {
  await rejectedWithoutTag(
    { release: { tag_name: tag, draft: false }, existingRef: tagRef },
    /already exists as a published release/,
  );
  await rejectedWithoutTag(
    {
      existingRef: {
        ...tagRef,
        object: { type: "commit", sha: "b".repeat(40) },
      },
    },
    /lightweight tag on/,
  );
  await rejectedWithoutTag(
    { existingRef: { ...tagRef, object: { type: "tag", sha } } },
    /lightweight tag on/,
  );
});

test("shows GitHub operation and status without exposing response bodies or tokens", async () => {
  for (const path of [
    workflowRuns,
    `/releases/tags/${tag}`,
    `/git/ref/tags/${tag}`,
  ]) {
    const calls = await rejectedWithoutTag(
      { statuses: { [path]: 403 } },
      (error) => {
        assert.ok(error.message.includes(`GET /repos/${repository}${path}`));
        assert.match(error.message, /HTTP 403/);
        assert.doesNotMatch(
          error.message,
          /private-response-placeholder|synthetic-placeholder/,
        );
        return true;
      },
    );
    assert.equal(calls.at(-1).path, path);
  }
});

test("reserves the tag on the verified SHA in publish mode without rerunning CI or writing outputs", async () => {
  const { execute, calls, outputs } = fixture({
    env: { RELEASE_TAG: tag, GITHUB_OUTPUT: undefined },
  });
  assert.equal(await execute({ reserveTag: true }), tag);
  assert.deepEqual(
    calls.map(({ method, path }) => `${method} ${path}`),
    [`GET /releases/tags/${tag}`, `GET /git/ref/tags/${tag}`, "POST /git/refs"],
  );
  assert.deepEqual(calls.at(-1).body, { ref: `refs/tags/${tag}`, sha });
  assert.deepEqual(outputs, []);
});

test("requires the publish tag to match the checkout version before contacting GitHub", async () => {
  for (const env of [{}, { RELEASE_TAG: "v3.20.4-19" }]) {
    const { execute, calls, outputs } = fixture({ env });
    await assert.rejects(
      execute({ reserveTag: true }),
      /RELEASE_TAG must match/,
    );
    assert.deepEqual(calls, []);
    assert.deepEqual(outputs, []);
  }
});

test("permits an unpublished draft and reuses its exact-SHA tag when resuming publication", async () => {
  const { execute, calls, outputs } = fixture({
    env: { RELEASE_TAG: tag },
    release: { tag_name: tag, draft: true },
    existingRef: tagRef,
  });
  assert.equal(await execute({ reserveTag: true }), tag);
  assert.deepEqual(
    calls.map(({ method, path }) => `${method} ${path}`),
    [`GET /releases/tags/${tag}`, `GET /git/ref/tags/${tag}`],
  );
  assert.deepEqual(outputs, []);
});

test("rejects published releases and malformed release metadata during publication", async () => {
  for (const [release, expected] of [
    [{ tag_name: tag, draft: false }, /already exists as a published release/],
    [{ tag_name: tag }, /invalid release metadata/],
    [{ tag_name: "wrong-tag", draft: true }, /invalid release metadata/],
    [{ tag_name: tag, draft: "true" }, /invalid release metadata/],
  ]) {
    const { execute, calls, outputs } = fixture({
      env: { RELEASE_TAG: tag },
      release,
      existingRef: tagRef,
    });
    await assert.rejects(execute({ reserveTag: true }), expected);
    assert.deepEqual(
      calls.map(({ method, path }) => `${method} ${path}`),
      [`GET /releases/tags/${tag}`],
    );
    assert.deepEqual(outputs, []);
  }
});

test("never overwrites a tag that appears during creation and emits no output on errors", async () => {
  const { execute, calls, outputs } = fixture({
    env: { RELEASE_TAG: tag },
    statuses: { "/git/refs": 422 },
  });
  await assert.rejects(
    execute({ reserveTag: true }),
    /POST .*\/git\/refs failed with HTTP 422/,
  );
  assert.deepEqual(
    calls.filter(({ method }) => method !== "GET").map(({ method }) => method),
    ["POST"],
  );
  assert.deepEqual(outputs, []);
  const unexpected = fixture({
    env: { RELEASE_TAG: tag },
    createdRef: { ...tagRef, object: { type: "commit", sha: "b".repeat(40) } },
  });
  await assert.rejects(
    unexpected.execute({ reserveTag: true }),
    /lightweight tag on/,
  );
  assert.deepEqual(unexpected.outputs, []);
});
