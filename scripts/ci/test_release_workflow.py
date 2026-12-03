"""Guard the manual release workflow and exercise draft promotion offline."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

from test_workflow import ROOT, bash_path, job_block, step_blocks, step_script


WORKFLOW = ROOT / ".github/workflows/release.yml"
TAG = "v1.2.3"
SHA = "a" * 40
INSTALLER = f"CCSwitchMulti-{TAG}-Windows-Setup.exe"
ASSETS = (INSTALLER, "latest.json")
ASSET_BYTES = b"synthetic asset\n"
ASSET_DIGEST = f"sha256:{hashlib.sha256(ASSET_BYTES).hexdigest()}"


def uploaded_asset(name, state="uploaded", digest=ASSET_DIGEST):
    return f"{name}\t{state}\t{digest}"

# Capture each attempted API call. Keep real gh off PATH even if the step changes.
GH_STUB = r'''
grep_bin=$(command -v grep)
sha256sum_bin=$(command -v sha256sum)
PATH="$PWD/empty-path"
grep() { "$grep_bin" "$@"; }
sha256sum() { "$sha256sum_bin" "$@"; }
gh() {
    local repo="repos/$GITHUB_REPOSITORY"
    local release="${repo}/releases/123"
    case "$*" in
        "api $repo/git/ref/tags/$RELEASE_TAG --jq .object | select(.type == \"commit\") | .sha")
            printf 'tag\n' >> calls.txt
            printf '%s\n' "$STUB_TAG_SHA" ;;
        "api $release --jq \"\(.draft) \(.tag_name)\"")
            printf 'draft\n' >> calls.txt
            printf '%s\n' "$STUB_RELEASE_STATE" ;;
        "api --paginate $release/assets --jq .[] | [.name, .state, .digest] | @tsv")
            printf 'assets\n' >> calls.txt
            printf '%s\n' "$STUB_ASSETS" ;;
        "api --method PATCH $release -F draft=false --jq .html_url")
            printf 'publish\n' >> calls.txt ;;
        *)
            printf 'unexpected %s\n' "$*" >> calls.txt
            return 64 ;;
    esac
}
'''


def named_step(job, name):
    return next(step for step in step_blocks(job) if step.splitlines()[0] == name)


class ReleaseWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source = WORKFLOW.read_text(encoding="utf-8")
        cls.preflight = job_block(cls.source, "preflight")
        cls.matrix = job_block(cls.source, "release")
        cls.publish = job_block(cls.source, "publish-release")

    def test_manual_main_preflight_gates_the_matrix(self):
        triggers = self.source.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        self.assertEqual(triggers, "  workflow_dispatch:")
        self.assertRegex(self.source, r"\npermissions:\n  contents: read\n\n")
        self.assertIn("\n    if: github.ref == 'refs/heads/main'\n", "\n" + self.preflight)
        self.assertRegex(
            self.preflight, r"\n    permissions:\n      actions: read\n      contents: read\n    outputs:"
        )
        self.assertIn("      tag: ${{ steps.release.outputs.tag }}", self.preflight)
        verify = named_step(self.preflight, "Verify versions and full CI before packaging")
        self.assertIn("id: release", verify)
        self.assertIn("run: node scripts/ci/release-preflight.mjs\n", verify)
        self.assertNotIn("--reserve-tag", self.preflight)
        self.assertIn("\n    needs: preflight\n", "\n" + self.matrix)
        self.assertNotRegex(self.matrix, r"(?m)^    (permissions|if):")
        for platform in ("windows", "ubuntu", "macos"):
            self.assertRegex(self.matrix, rf"(?m)^          - os: {platform}-\S+$")

    def test_matrix_and_publishing_share_validated_tag_and_immutable_checkout(self):
        for job in (self.preflight, self.matrix, self.publish):
            with self.subTest(job=job.splitlines()[0]):
                checkout = step_blocks(job)[0]
                self.assertIn("uses: actions/checkout@", checkout)
                self.assertIn("ref: ${{ github.sha }}", checkout)
                self.assertIn("persist-credentials: false", checkout)
        for job in (self.matrix, self.publish):
            self.assertEqual(
                re.findall(r"(?m)^\s+RELEASE_TAG: (.*)$", job),
                ["${{ needs.preflight.outputs.tag }}"],
            )

    def test_signing_secrets_stay_in_step_environments_and_are_probed_before_builds(self):
        check = named_step(self.preflight, "Verify the updater signing key and password")
        verify_ci = named_step(self.preflight, "Verify versions and full CI before packaging")
        self.assertGreater(step_blocks(self.preflight).index(check), step_blocks(self.preflight).index(verify_ci))
        self.assertIn("run: node scripts/ci/release-signing.mjs --check", check)
        prepare = named_step(self.matrix, "Prepare Tauri signing key")
        self.assertIn("run: node scripts/ci/release-signing.mjs --prepare", prepare)
        self.assertIn("if: always()", named_step(self.matrix, "Clean up Tauri signing key"))
        for step in (check, prepare):
            self.assertIn("RELEASE_SIGNING_KEY_SECRET: ${{ secrets.TAURI_SIGNING_PRIVATE_KEY }}", step)
        for platform in ("macOS", "Windows", "Linux"):
            build = named_step(self.matrix, f"Build Tauri App ({platform})")
            self.assertIn("TAURI_SIGNING_PRIVATE_KEY_PASSWORD: ${{ secrets.TAURI_SIGNING_PRIVATE_KEY_PASSWORD }}", build)
        for job in (self.preflight, self.matrix):
            for step in step_blocks(job):
                if "run: |" in step:
                    self.assertNotIn("secrets.TAURI_SIGNING_PRIVATE_KEY", step_script(step))

    def test_upload_skips_recompressing_packaged_artifacts(self):
        upload = named_step(self.matrix, "Upload release artifacts to workflow")
        self.assertIn("path: release-assets/*\n", upload)
        self.assertIn("if-no-files-found: error\n", upload)
        self.assertIn("compression-level: 0\n", upload)

    def test_publish_reserves_the_tag_after_asset_validation_and_stages_a_draft(self):
        self.assertIn("    needs: [preflight, release]\n", self.publish)
        self.assertNotRegex(self.publish, r"(?m)^    if:")
        self.assertIn("    permissions:\n      contents: write\n", self.publish)
        steps = step_blocks(self.publish)
        download = named_step(self.publish, "Download built release artifacts")
        validate = named_step(self.publish, "Validate signed release assets and generate latest.json")
        reserve = named_step(self.publish, "Reserve the tag on the verified commit")
        draft = named_step(self.publish, "Upload installers and updater manifest to a draft release")
        promote = named_step(self.publish, "Verify and publish the draft release")
        stages = [steps.index(step) for step in (download, validate, reserve, draft, promote)]
        self.assertEqual(stages, sorted(stages))
        self.assertIn("path: release-assets", download)
        self.assertIn("run: node scripts/ci/release-updater-manifest.mjs", validate)
        self.assertIn("run: node scripts/ci/release-preflight.mjs --reserve-tag", reserve)
        self.assertEqual(self.source.count("--reserve-tag"), 1)
        for line in (
            "id: draft",
            "tag_name: ${{ env.RELEASE_TAG }}",
            "draft: true",
            "files: release-assets/*",
            "overwrite_files: true",
            "fail_on_unmatched_files: true",
        ):
            self.assertIn(f"{line}\n", draft)
        self.assertNotIn("target_commitish:", draft)
        self.assertIn("shell: bash", promote)
        self.assertIn("DRAFT_ID: ${{ steps.draft.outputs.id }}", promote)

    def test_windows_packaging_requires_the_portable_executable(self):
        prepare = named_step(self.matrix, "Prepare Windows Assets")
        self.assertIn("throw 'Portable ARM64 exe not found'", prepare)
        self.assertIn("throw 'Portable x64 exe not found'", prepare)
        self.assertNotIn("Write-Warning 'Portable exe not found'", prepare)

    def test_promotion_requires_matching_tag_draft_and_complete_uploads(self):
        promote = named_step(self.publish, "Verify and publish the draft release")
        script = GH_STUB + step_script(promote)
        bash = bash_path()
        installer, manifest = map(uploaded_asset, ASSETS)
        cases = (
            ("publish", {}, "", ("tag", "draft", "assets", "publish")),
            ("tag changed", {"STUB_TAG_SHA": "b" * 40}, "no longer points", ("tag",)),
            ("invalid draft ID", {"DRAFT_ID": "bad"}, "valid draft release ID", ("tag",)),
            ("wrong draft tag", {"STUB_RELEASE_STATE": "true v1.2.4"}, "to be a draft", ("tag", "draft")),
            ("published retry", {"STUB_RELEASE_STATE": f"false {TAG}"}, "to be a draft", ("tag", "draft")),
            ("installer missing", {"STUB_ASSETS": manifest}, INSTALLER, ("tag", "draft", "assets")),
            ("manifest missing", {"STUB_ASSETS": installer}, "latest.json", ("tag", "draft", "assets")),
            (
                "stale installer",
                {"STUB_ASSETS": "\n".join((uploaded_asset(INSTALLER, digest="sha256:" + "b" * 64), manifest))},
                INSTALLER,
                ("tag", "draft", "assets"),
            ),
            (
                "incomplete upload",
                {"STUB_ASSETS": "\n".join((uploaded_asset(INSTALLER, state="starter"), manifest))},
                INSTALLER,
                ("tag", "draft", "assets"),
            ),
            (
                "unexpected draft asset",
                {"STUB_ASSETS": "\n".join((installer, manifest, uploaded_asset("old-installer.exe")))},
                "unexpected assets",
                ("tag", "draft", "assets"),
            ),
        )
        with tempfile.TemporaryDirectory(prefix="ci-release-promotion ") as scratch:
            for name, overrides, error, expected_calls in cases:
                with self.subTest(case=name):
                    case_dir = Path(scratch) / name
                    asset_dir = case_dir / "release-assets"
                    asset_dir.mkdir(parents=True)
                    (case_dir / "empty-path").mkdir()
                    for asset in ASSETS:
                        (asset_dir / asset).write_bytes(ASSET_BYTES)
                    call_log = case_dir / "calls.txt"
                    call_log.touch()
                    env = {
                        key: value for key, value in os.environ.items()
                        if key not in ("BASH_ENV", "GH_TOKEN", "GITHUB_TOKEN")
                    }
                    env.update(
                        GITHUB_REPOSITORY="sample/repo",
                        GITHUB_SHA=SHA,
                        RELEASE_TAG=TAG,
                        DRAFT_ID="123",
                        STUB_TAG_SHA=SHA,
                        STUB_RELEASE_STATE=f"true {TAG}",
                        STUB_ASSETS="\n".join((installer, manifest)),
                    )
                    env.update(overrides)
                    run = subprocess.run(
                        [bash, "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", script],
                        cwd=case_dir,
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=20,
                        creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
                    )
                    self.assertEqual(run.returncode, int(bool(error)), run.stderr or run.stdout)
                    if error:
                        self.assertIn(error, run.stdout)
                    self.assertEqual(tuple(call_log.read_text().splitlines()), expected_calls)


if __name__ == "__main__":
    unittest.main()
