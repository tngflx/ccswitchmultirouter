"""Keep major upgrades and Tauri compatibility changes out of bulk updates."""

from pathlib import Path
import re
import unittest


CONFIG = Path(__file__).resolve().parents[2] / ".github/dependabot.yml"


class DependabotTests(unittest.TestCase):
    def test_bulk_updates_exclude_major_versions_and_tauri(self):
        config = CONFIG.read_text(encoding="utf-8")
        for group_name, excluded in (
            ("frontend-deps", ("@tauri-apps/*",)),
            ("cargo-deps", ("tauri", "tauri-*", "tao")),
        ):
            with self.subTest(group=group_name):
                group = re.search(
                    rf"^      {group_name}:\n((?: {{8,}}\S.*\n)+)", config, re.M
                )
                self.assertIsNotNone(group)
                update_types = re.search(
                    r"^        update-types:\n((?:          - .+\n)+)",
                    group[1],
                    re.M,
                )
                self.assertIsNotNone(update_types)
                self.assertCountEqual(
                    re.findall(r"- (\w+)", update_types[1].replace('"', "")),
                    ("minor", "patch"),
                )
                exclude_patterns = re.search(
                    r"^        exclude-patterns:\n((?:          - .+\n)+)",
                    group[1],
                    re.M,
                )
                self.assertIsNotNone(exclude_patterns)
                self.assertCountEqual(
                    re.findall(r"- \"?([^\n\"]+)\"?", exclude_patterns[1]),
                    excluded,
                )
