"""Unit tests for .github/scripts/release.py."""

from __future__ import annotations

import hashlib
import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent / "release.py"
SPEC = importlib.util.spec_from_file_location("loom_release", SCRIPT_PATH)
assert SPEC and SPEC.loader
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)


class ReleaseScriptTests(unittest.TestCase):
    def test_extract_initial_release_without_compare_url(self) -> None:
        changelog = (
            "# Changelog\n\n"
            "## Unreleased\n\n"
            "## 0.1.0 - 2026-12-01\n\n"
            "Initial Windows release of Loom.\n\n"
            "### Highlights\n\n"
            "- Fast startup.\n\n"
            "### Contributors\n\n"
            "- [@wangdiandao](https://github.com/wangdiandao)\n"
        )
        date, body, compare_url = release.extract_changelog_section(changelog, "0.1.0")
        self.assertEqual(date, "2026-12-01")
        self.assertIn("Initial Windows release of Loom.", body)
        self.assertEqual(compare_url, "")

    def test_extract_subsequent_release_with_compare_url(self) -> None:
        changelog = (
            "# Changelog\n\n"
            "## Unreleased\n\n"
            "## 0.1.1 - 2026-12-10\n\n"
            "Changes since [v0.1.0](https://github.com/wangdiandao/Loom/releases/tag/v0.1.0).\n\n"
            "### Fixes\n\n"
            "- Fix tooltip placement.\n\n"
            "**Full Changelog** [`v0.1.0...v0.1.1`](https://github.com/wangdiandao/Loom/compare/v0.1.0...v0.1.1)\n\n"
            "## 0.1.0 - 2026-12-01\n\n"
            "Initial release.\n"
        )
        date, body, compare_url = release.extract_changelog_section(changelog, "0.1.1")
        self.assertEqual(date, "2026-12-10")
        self.assertIn("Fix tooltip placement.", body)
        self.assertEqual(
            compare_url,
            "https://github.com/wangdiandao/Loom/compare/v0.1.0...v0.1.1",
        )

    def test_rejects_mismatched_compare_url(self) -> None:
        changelog = (
            "## 0.1.1 - 2026-12-10\n\n"
            "**Full Changelog** [`v0.1.0...v0.1.9`](https://github.com/wangdiandao/Loom/compare/v0.1.0...v0.1.9)\n"
        )
        with self.assertRaises(SystemExit):
            release.extract_changelog_section(changelog, "0.1.1")

    def test_verify_checksums_validates_exact_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dist = Path(tmp)
            setup = dist / "loom-0.1.0-windows-x64-setup.exe"
            portable = dist / "loom-0.1.0-windows-x64-portable.zip"
            setup.write_bytes(b"nsis-setup-bytes")
            portable.write_bytes(b"portable-zip-bytes")

            h_portable = hashlib.sha256(portable.read_bytes()).hexdigest()
            h_setup = hashlib.sha256(setup.read_bytes()).hexdigest()
            (dist / "SHA256SUMS.txt").write_text(
                f"{h_portable}  {portable.name}\n{h_setup}  {setup.name}\n",
                encoding="utf-8",
            )

            verified = release.verify_checksums(dist, [setup.name, portable.name])
            self.assertEqual(len(verified), 2)
            self.assertEqual(verified[0][0], portable.name)
            self.assertEqual(verified[1][0], setup.name)

            # Corrupting an artifact must fail verification.
            setup.write_bytes(b"tampered")
            with self.assertRaises(SystemExit):
                release.verify_checksums(dist, [setup.name, portable.name])

    def test_nsis_installer_uses_utf8_bom_and_inputcharset(self) -> None:
        repo_root = Path(__file__).resolve().parents[2]
        nsi_bytes = (repo_root / "packaging" / "windows" / "nsis" / "installer.nsi").read_bytes()
        self.assertTrue(
            nsi_bytes.startswith(b"\xef\xbb\xbf"),
            "installer.nsi must include a UTF-8 BOM so makensis parses CJK LangStrings cleanly",
        )
        nsi_text = nsi_bytes.decode("utf-8-sig")
        self.assertIn("Loom 任务管理器（必需）", nsi_text)

        pkg_script = (
            repo_root / "packaging" / "windows" / "package-release.ps1"
        ).read_text(encoding="utf-8")
        self.assertIn("/INPUTCHARSET UTF8", pkg_script)


if __name__ == "__main__":
    unittest.main()
