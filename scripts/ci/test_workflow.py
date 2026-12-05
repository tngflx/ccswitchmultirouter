"""Guard required check identities and execute the workflow's prerequisite gates."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

from changed_files import classify_event


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/ci.yml"
DOCS_CONDITION = "needs.scope.outputs.scope != 'docs'"


def job_block(source, name):
    match = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  \S|\Z)", source, re.M | re.S)
    if not match:
        raise AssertionError(f"Missing CI job: {name}")
    return match.group(1)


def step_blocks(job):
    return re.split(r"^      - name: ", job, flags=re.M)[1:]


def step_script(step):
    match = re.search(r"^        run: \|\n((?:          .*\n)+)", step, re.M)
    if not match:
        raise AssertionError(f"Missing inline Bash script for {step.splitlines()[0]}")
    return "\n".join(line[10:] for line in match.group(1).splitlines())


def prerequisite_gate(job):
    return step_script(step_blocks(job)[0])


def bash_path():
    if os.name == "nt":
        git = shutil.which("git")
        if git:
            candidate = Path(git).resolve().parents[1] / "bin/bash.exe"
            if candidate.is_file():
                return str(candidate)
    bash = shutil.which("bash")
    if not bash:
        raise RuntimeError("Bash is required to exercise GitHub Actions result gates")
    return bash


class WorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source = WORKFLOW.read_text(encoding="utf-8")

    def test_release_has_one_publishing_workflow(self):
        workflows = {
            path.name
            for path in (ROOT / ".github/workflows").iterdir()
            if path.is_file()
        }
        self.assertEqual(workflows, {"ci.yml", "release.yml"})

    def test_scope_fetches_complete_history_and_tests_classifier(self):
        scope = job_block(self.source, "scope")
        self.assertIn("fetch-depth: 0", scope)
        self.assertIn("python3 -B -m unittest discover -s scripts/ci -p 'test_*.py'", scope)
        self.assertIn("python3 -B scripts/ci/changed_files.py", scope)
        self.assertIn("scope: ${{ steps.changes.outputs.scope }}", scope)

    def test_main_manual_dispatch_runs_full_ci(self):
        triggers = self.source.split("on:\n", 1)[1].split("concurrency:\n", 1)[0]
        self.assertIn("  pull_request:\n    branches: [main]", triggers)
        self.assertIn("  push:\n    branches: [main]", triggers)
        self.assertRegex(triggers, r"(?m)^  workflow_dispatch:\s*$")
        self.assertEqual(
            classify_event("workflow_dispatch", {"ref": "refs/heads/main", "inputs": {}}),
            "full",
        )

    def test_windows_javascript_lifecycle_suite_installs_dependencies_first(self):
        backend = job_block(self.source, "backend")
        steps = step_blocks(backend)
        positions = []
        for command in (
            "uses: actions/setup-node@",
            "uses: pnpm/action-setup@",
            "run: pnpm install --frozen-lockfile",
            "run: npm run test:lifecycle",
        ):
            with self.subTest(command=command):
                position = next(index for index, step in enumerate(steps) if command in step)
                self.assertIn(f"if: {DOCS_CONDITION} && runner.os == 'Windows'", steps[position])
                positions.append(position)
        self.assertEqual(positions, sorted(positions))

    def test_windows_lifecycle_suite_covers_codex_native_query_liveness(self):
        package = json.loads((ROOT / "package.json").read_text(encoding="utf-8"))
        self.assertIn(
            "scripts/codex-native-query-liveness.node-test.mjs",
            package["scripts"]["test:lifecycle"].split(),
        )

    def test_frontend_retains_every_existing_gate(self):
        frontend = job_block(self.source, "frontend")
        self.assertIn("name: Frontend Checks", frontend)
        self.assertIn("needs: scope", frontend)
        self.assertIn("if: ${{ always() }}", frontend)
        for command in (
            "pnpm install --frozen-lockfile",
            "node --test scripts/check-vendored-tao.node-test.mjs",
            "node --test scripts/ci/release-preflight.node-test.mjs",
            "pnpm remote:assets:check",
            "pnpm typecheck",
            "pnpm format:check",
            "pnpm test:runner",
            "pnpm catalog:verify --with-unit-suite",
            "pnpm contract:check",
            "pnpm contract:test",
            "python -m unittest discover -s scripts/tests -p test_hosted_web_search_canary.py",
        ):
            with self.subTest(command=command):
                step = next(block for block in step_blocks(frontend) if command in block)
                self.assertIn(f"if: {DOCS_CONDITION}", step)

    def test_frontend_runs_catalog_and_unit_suites_once(self):
        frontend = job_block(self.source, "frontend")
        test_commands = re.findall(
            r"^\s*run: pnpm (catalog:verify.*|test:unit.*)$", frontend, re.M
        )
        self.assertEqual(test_commands, ["catalog:verify --with-unit-suite"])

    def test_rustfmt_is_a_standalone_gate(self):
        rustfmt = job_block(self.source, "rustfmt")
        self.assertIn("needs: scope", rustfmt)
        self.assertIn("if: ${{ always() }}", rustfmt)
        step = next(block for block in step_blocks(rustfmt) if "cargo fmt --check" in block)
        self.assertIn(f"if: {DOCS_CONDITION}", step)
        self.assertIn("cargo fmt --check --manifest-path src-tauri/Cargo.toml", step)

    def test_backend_retains_names_matrix_and_heavy_checks(self):
        backend = job_block(self.source, "backend")
        self.assertIn("name: Backend Checks (${{ matrix.os }})", backend)
        self.assertIn("needs: [scope, frontend, rustfmt]", backend)
        self.assertIn("if: ${{ always() }}", backend)
        self.assertIn("os: [ubuntu-22.04, windows-latest, macos-latest]", backend)
        runner = re.search(r"    runs-on: >-\n(.*?)    strategy:", backend, re.S).group(1)
        for condition in (
            "needs.scope.result == 'success'",
            DOCS_CONDITION,
            "needs.frontend.result == 'success'",
            "needs.rustfmt.result == 'success'",
            "matrix.os || 'ubuntu-latest'",
        ):
            self.assertIn(condition, runner)
        steps = step_blocks(backend)
        self.assertNotIn("cargo fmt", backend)
        self.assertTrue(any("cargo clippy --locked --manifest-path src-tauri/Cargo.toml -- -D warnings" in step for step in steps))
        self.assertTrue(any("cargo test --locked --manifest-path src-tauri/Cargo.toml" in step for step in steps))
        for step in steps[1:]:
            with self.subTest(step=step.splitlines()[0]):
                self.assertIn(f"if: {DOCS_CONDITION}", step)

    def run_rust_test_step(self, status, stdout, stderr="", tee_status=0):
        step = next(
            block for block in step_blocks(job_block(self.source, "backend"))
            if block.splitlines()[0] == "Run tests"
        )
        self.assertIn("shell: bash", step)
        cargo_stub = r'''
cargo() {
    if [[ "$*" != "test --locked --manifest-path src-tauri/Cargo.toml" ]]; then
      return 64
    fi
    printf '%s' "$MOCK_CARGO_STDOUT"
    printf '%s' "$MOCK_CARGO_STDERR" >&2
    return "$MOCK_CARGO_STATUS"
}
tee() {
    command tee "$@" || return "$?"
    return "$MOCK_TEE_STATUS"
}
'''
        with tempfile.TemporaryDirectory(prefix="ci-rust-test-step ") as scratch:
            run = subprocess.run(
                [bash_path(), "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", cargo_stub + step_script(step)],
                env=dict(
                    os.environ,
                    RUNNER_TEMP=scratch,
                    MOCK_CARGO_STATUS=str(status),
                    MOCK_CARGO_STDOUT=stdout,
                    MOCK_CARGO_STDERR=stderr,
                    MOCK_TEE_STATUS=str(tee_status),
                ),
                capture_output=True,
                text=True,
                creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
            )
            self.assertEqual(list(Path(scratch).iterdir()), [])
        return run

    def rust_annotations(self, output):
        lines = output.splitlines()
        stop_markers = [line for line in lines if line.startswith("::stop-commands::")]
        self.assertEqual(len(stop_markers), 1)
        token = stop_markers[0].split("::")[-1]
        self.assertRegex(token, r"^[a-f0-9]{32}$")
        resume_at = lines.index(f"::{token}::")
        self.assertLess(lines.index(stop_markers[0]), resume_at)
        return [line for line in lines[resume_at + 1:] if line.startswith("::error")]

    def test_rust_test_step_preserves_success(self):
        run = self.run_rust_test_step(0, "test stable ... ok\n")
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("test stable ... ok", run.stdout)
        self.assertEqual(self.rust_annotations(run.stdout), [])

    def test_rust_test_step_annotates_only_safe_failed_test_names(self):
        run = self.run_rust_test_step(
            101,
            "test module::failing_case ... FAILED\r\n"
            "test module::failing_case ... FAILED\n"
            "test other_case ... FAILED\n"
            "test module::long_case ... ok\n"
            "test malformed%candidate ... FAILED\n"
            "test invalid:name ... FAILED\n"
            "test malformed ... FAILED with message\n",
            "::error::synthetic failure detail\n",
        )
        self.assertEqual(run.returncode, 101, run.stderr)
        self.assertIn("::error::synthetic failure detail", run.stdout)
        self.assertFalse(run.stderr)
        self.assertEqual(self.rust_annotations(run.stdout), [
            "::error title=Rust test failed::module::failing_case",
            "::error title=Rust test failed::other_case",
        ])

    def test_rust_test_step_reports_generic_failure_without_libtest_result(self):
        for cargo_status, tee_status, expected in ((101, 0, 101), (101, 2, 101), (0, 2, 2)):
            with self.subTest(cargo_status=cargo_status, tee_status=tee_status):
                run = self.run_rust_test_step(
                    cargo_status, "", "synthetic compiler detail", tee_status,
                )
                self.assertEqual(run.returncode, expected, run.stderr)
                self.assertEqual(self.rust_annotations(run.stdout), [
                    "::error title=Rust tests failed::See the Run tests step log for details.",
                ])

    def test_prerequisite_gates_fail_closed_and_docs_stay_green(self):
        statuses = ("success", "failure", "cancelled", "skipped")
        shell = bash_path()
        for job_name in ("frontend", "rustfmt", "backend"):
            script = prerequisite_gate(job_block(self.source, job_name))
            cases = [
                ("success", "docs", "success", "success", True),
                ("success", "full", "success", "success", True),
                ("success", "", "success", "success", True),
                ("success", "unknown", "success", "success", True),
            ]
            cases.extend((state, "docs", "success", "success", False) for state in statuses[1:])
            if job_name == "backend":
                for change_scope in ("docs", "full", ""):
                    cases.extend(("success", change_scope, state, "success", False) for state in statuses[1:])
                    cases.extend(("success", change_scope, "success", state, False) for state in statuses[1:])
            for scope, change, frontend, rustfmt, succeeds in cases:
                with self.subTest(job=job_name, scope=scope, change=change, frontend=frontend, rustfmt=rustfmt):
                    env = dict(os.environ, SCOPE_RESULT=scope, CHANGE_SCOPE=change, FRONTEND_RESULT=frontend, RUSTFMT_RESULT=rustfmt)
                    result = subprocess.run([shell, "--noprofile", "--norc", "-e", "-c", script], env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode == 0, succeeds, result.stderr)


if __name__ == "__main__":
    unittest.main()
