"""Exercise the release workflow's Apple signing checks without Apple credentials."""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest

from test_release_workflow import WORKFLOW, named_step
from test_workflow import bash_path, job_block


APPLE_SECRETS = {
    "APPLE_CERTIFICATE": "b2ZmbGluZS1jZXJ0",
    "APPLE_CERTIFICATE_PASSWORD": "offline certificate password",
    "KEYCHAIN_PASSWORD": "offline keychain password",
    "APPLE_ID": "offline@example.invalid",
    "APPLE_PASSWORD": "offline Apple password",
    "APPLE_TEAM_ID": "OFFLINETEST",
}
IDENTITY = "Developer ID Application: Offline Test"

# Restrict executable lookup to the utilities this step needs and mock all
# security commands. Log action names only, since their arguments can be secrets.
IMPORT_STUBS = r'''
set -euo pipefail
mktemp_bin=$(command -v mktemp)
rm_bin=$(command -v rm)
awk_bin=$(command -v awk)
PATH="$PWD/empty-path"
mktemp() { "$mktemp_bin" "$@"; }
rm() { "$rm_bin" "$@"; }
awk() { "$awk_bin" "$@"; }
base64() {
    local encoded
    printf 'decode\n' >> calls.txt
    [[ "$*" == '-D' ]] || return 64
    IFS= read -r -d '' encoded || :
    [[ "$encoded" == 'b2ZmbGluZS1jZXJ0' ]] || return 65
    printf 'offline-cert'
}
security() {
    printf '%s\n' "$1" >> calls.txt
    case "$1" in
        default-keychain)
            if [[ "$#" -eq 3 ]]; then
                printf '    "original login keychain"\n'
            fi ;;
        list-keychains)
            if [[ "$#" -eq 3 ]]; then
                printf '    "original login keychain"\n    "other keychain"\n'
            else
                [[ "$5" == "$RUNNER_TEMP/build.keychain-db" &&
                   "$6" == 'original login keychain' && "$7" == 'other keychain' ]]
            fi ;;
        create-keychain|set-keychain-settings|unlock-keychain|set-key-partition-list) ;;
        import)
            [[ "$(<"$2")" == 'offline-cert' && "$4" == "$RUNNER_TEMP/build.keychain-db" &&
               "$6" == "$APPLE_CERTIFICATE_PASSWORD" ]] || return 64
            [[ "$STUB_IMPORT_RESULT" != 'import-failed' ]] ;;
        find-identity)
            printf '  1) HASH "Apple Development: Offline Test"\n'
            if [[ "$STUB_IMPORT_RESULT" != 'no-identity' ]]; then
                printf '  2) HASH "Developer ID Application: Offline Test"\n'
            fi ;;
        *) return 64 ;;
    esac
}
'''


# Keep the real pnpm and sleep off PATH. The old retry loop can run offline
# too, so the regression detects multiple attempts and a masked exit status.
BUILD_STUBS = r'''
PATH="$PWD/empty-path"
seq() { printf '%s\n' 1 2 3; }
sleep() { :; }
pnpm() {
    printf '%s\n' "$*" >> calls.txt
    printf '%s\n' "${APPLE_SIGNING_IDENTITY+x}${APPLE_ID+x}${APPLE_PASSWORD+x}${APPLE_TEAM_ID+x}" >> signing.txt
    return "${STUB_BUILD_STATUS:-0}"
}
'''


def inline_script(step):
    # Keep unindented blank lines inside the YAML literal block.
    match = re.search(r"^        run: \|\n((?:          [^\n]*\n|\n)+)", step, re.M)
    if not match:
        raise AssertionError(f"Missing inline Bash script for {step.splitlines()[0]}")
    return textwrap.dedent(match.group(1))


class AppleReleaseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        source = WORKFLOW.read_text(encoding="utf-8")
        cls.preflight = job_block(source, "preflight")
        cls.check = named_step(cls.preflight, "Verify Apple signing configuration")
        matrix = job_block(source, "release")
        cls.import_step = named_step(matrix, "Import Apple signing certificate")
        cls.build_step = named_step(matrix, "Build Tauri App (macOS)")
        cls.bash = bash_path()
        scratch = tempfile.TemporaryDirectory(prefix="ccsm-release-apple-")
        cls.addClassCleanup(scratch.cleanup)
        cls.scratch_root = Path(scratch.name)

    def setUp(self):
        self.scratch = self.scratch_root / self._testMethodName
        (self.scratch / "runner temp").mkdir(parents=True)
        (self.scratch / "empty-path").mkdir()

    def run_script(self, script, variables):
        env = {
            key: value
            for key, value in os.environ.items()
            if key.upper() in {"PATH", "SYSTEMROOT", "WINDIR"}
        }
        env.update(variables)
        env.update(GITHUB_OUTPUT="output.txt", GITHUB_ENV="environment.txt", RUNNER_TEMP="./runner temp")
        return subprocess.run(
            [self.bash, "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", script],
            cwd=self.scratch,
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        )

    def test_macos_import_depends_on_apple_preflight_output(self):
        self.assertIn("id: apple\n", self.check)
        self.assertIn("apple_signing: ${{ steps.apple.outputs.enabled }}", self.preflight)
        self.assertIn(
            "if: runner.os == 'macOS' && needs.preflight.outputs.apple_signing == 'true'\n",
            self.import_step,
        )
        for secret in APPLE_SECRETS:
            self.assertIn(f"{secret}: ${{{{ secrets.{secret} }}}}", self.check)

    def test_signed_build_only_bundles_the_app_and_keeps_apple_configuration(self):
        run = self.run_script(
            BUILD_STUBS + inline_script(self.build_step),
            APPLE_SECRETS | {"APPLE_SIGNING_ENABLED": "true", "APPLE_SIGNING_IDENTITY": IDENTITY},
        )
        self.assertEqual(run.returncode, 0, run.stderr or run.stdout)
        self.assertEqual(
            (self.scratch / "calls.txt").read_text().splitlines(),
            ["tauri build --target universal-apple-darwin --bundles app -- --locked"],
        )
        self.assertEqual((self.scratch / "signing.txt").read_text(), "xxxx\n")

    def test_unsigned_build_bundles_the_app_and_dmg_without_apple_configuration(self):
        run = self.run_script(
            BUILD_STUBS + inline_script(self.build_step),
            APPLE_SECRETS | {"APPLE_SIGNING_ENABLED": "false", "APPLE_SIGNING_IDENTITY": IDENTITY},
        )
        self.assertEqual(run.returncode, 0, run.stderr or run.stdout)
        self.assertEqual(
            (self.scratch / "calls.txt").read_text().splitlines(),
            ["tauri build --target universal-apple-darwin --bundles app,dmg -- --locked"],
        )
        self.assertEqual((self.scratch / "signing.txt").read_text(), "\n")

    def test_signed_build_requires_a_signing_identity(self):
        run = self.run_script(
            BUILD_STUBS + inline_script(self.build_step),
            APPLE_SECRETS | {"APPLE_SIGNING_ENABLED": "true"},
        )
        self.assertEqual(run.returncode, 1)
        self.assertIn("the signing identity is unavailable", run.stdout)
        self.assertFalse((self.scratch / "calls.txt").exists())

    def test_build_failure_preserves_the_exit_status_and_does_not_retry(self):
        run = self.run_script(
            BUILD_STUBS + inline_script(self.build_step),
            {"APPLE_SIGNING_ENABLED": "false", "STUB_BUILD_STATUS": "23"},
        )
        self.assertEqual(run.returncode, 23, run.stdout + run.stderr)
        self.assertEqual(len((self.scratch / "calls.txt").read_text().splitlines()), 1)

    def test_preflight_allows_unsigned_release_without_secrets(self):
        run = self.run_script(inline_script(self.check), dict.fromkeys(APPLE_SECRETS, ""))
        self.assertEqual(run.returncode, 0, run.stderr or run.stdout)
        self.assertEqual((self.scratch / "output.txt").read_text(), "enabled=false\n")

    def test_preflight_enables_signing_with_all_secrets(self):
        run = self.run_script(inline_script(self.check), APPLE_SECRETS)
        self.assertEqual(run.returncode, 0, run.stderr or run.stdout)
        self.assertEqual((self.scratch / "output.txt").read_text(), "enabled=true\n")

    def test_preflight_rejects_partial_signing_without_disclosing_secrets(self):
        missing = ("APPLE_CERTIFICATE_PASSWORD", "APPLE_TEAM_ID")
        variables = APPLE_SECRETS | dict.fromkeys(missing, "")
        run = self.run_script(inline_script(self.check), variables)
        self.assertEqual(run.returncode, 1)
        self.assertIn("Missing secrets: " + " ".join(missing), run.stdout)
        self.assertFalse((self.scratch / "output.txt").exists())
        for value in APPLE_SECRETS.values():
            self.assertNotIn(value, run.stdout + run.stderr)

    def assert_import_result(self, scenario, error, expected_calls, certificate=None):
        variables = APPLE_SECRETS | {"STUB_IMPORT_RESULT": scenario}
        if certificate is not None:
            variables["APPLE_CERTIFICATE"] = certificate
        run = self.run_script(IMPORT_STUBS + inline_script(self.import_step), variables)
        self.assertEqual(run.returncode, int(bool(error)), run.stderr or run.stdout)
        if error:
            self.assertIn(error, run.stdout)
        for value in APPLE_SECRETS.values():
            self.assertNotIn(value, run.stdout + run.stderr)
        self.assertEqual((self.scratch / "calls.txt").read_text().splitlines(), expected_calls)
        self.assertEqual(list((self.scratch / "runner temp").glob("apple-signing.*")), [])
        env_file = self.scratch / "environment.txt"
        lines = env_file.read_text().splitlines() if env_file.exists() else []
        identities = [line for line in lines if line.startswith("APPLE_SIGNING_IDENTITY=")]
        self.assertEqual(identities, [] if error else [f"APPLE_SIGNING_IDENTITY={IDENTITY}"])

    def test_import_exports_only_developer_id_application_identity(self):
        self.assert_import_result(
            "success",
            None,
            [
                "decode", "default-keychain", "list-keychains", "create-keychain",
                "set-keychain-settings", "unlock-keychain", "import", "find-identity",
                "set-key-partition-list", "list-keychains", "default-keychain",
            ],
        )

    def test_import_rejects_invalid_base64_before_touching_keychains(self):
        self.assert_import_result(
            "bad-certificate", "must be a base64-encoded .p12", ["decode"], certificate="!invalid",
        )

    def test_import_failure_stops_before_searching_for_identity(self):
        self.assert_import_result(
            "import-failed",
            "Apple certificate import failed",
            [
                "decode", "default-keychain", "list-keychains", "create-keychain",
                "set-keychain-settings", "unlock-keychain", "import",
            ],
        )

    def test_import_requires_a_developer_id_application_identity(self):
        self.assert_import_result(
            "no-identity",
            "does not contain a valid Developer ID Application signing identity",
            [
                "decode", "default-keychain", "list-keychains", "create-keychain",
                "set-keychain-settings", "unlock-keychain", "import", "find-identity",
            ],
        )


if __name__ == "__main__":
    unittest.main()
