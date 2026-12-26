"""Exercise the CI quarantine commands against an Xcode project with shared UI sources"""

import io
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import date, timedelta
from pathlib import Path
from unittest.mock import patch

from ci_ios_quarantine import load, main

TODAY = date(2026, 12, 26)
ISSUE = "https://github.com/bitcoinppl/cove/issues/1"


def entry(identifier: str, expires: date = TODAY) -> str:
    return f"""
[[test]]
id = "{identifier}"
issue = "{ISSUE}"
expires = {expires}
reason = "timeout 10%0A"
"""


def project_target(target: str, suite: str) -> str:
    return f"""
\t\t{target} /* {target} */ = {{
\t\t\tisa = PBXNativeTarget;
\t\t\tbuildPhases = (
\t\t\t\t{target}ID /* Sources */,
\t\t\t);
\t\t\tname = {target};
\t\t}};
\t\t{target}ID /* Sources */ = {{
\t\t\tisa = PBXSourcesBuildPhase;
\t\t\tfiles = (
\t\t\t\t123 /* {suite}.swift in Sources */,
\t\t\t);
\t\t}};
"""


class QuarantineTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.ios = Path(tmp.name) / "ios"
        self.manifest = self.ios / "test-quarantine.toml"
        project = self.ios / "Cove.xcodeproj/project.pbxproj"
        project.parent.mkdir(parents=True)
        project.write_text(
            project_target("CoveTests", "Unit")
            + project_target("CoveUITests", "Launch")
            + project_target("CoveCloudBackupUITests", "Backup"),
            encoding="utf-8",
        )
        for suite in ("Unit", "Launch", "Backup"):
            folder = self.ios / ("CoveTests" if suite == "Unit" else "CoveUITests")
            folder.mkdir(exist_ok=True)
            (folder / f"{suite}.swift").write_text(
                "    func testOne() async throws {}\n    func testTwo() {}\n", encoding="utf-8"
            )

    def command(self, contents: str, *args: str, expected: int = 0) -> tuple[str, str]:
        self.manifest.write_text(contents, encoding="utf-8")
        stdout, stderr = io.StringIO(), io.StringIO()
        with (
            patch.dict("os.environ", GITHUB_ACTIONS="true"),
            redirect_stdout(stdout),
            redirect_stderr(stderr),
        ):
            result = main(self.ios, TODAY, list(args))

        self.assertEqual(result, expected, stderr.getvalue())
        return stdout.getvalue(), stderr.getvalue()

    def test_empty_and_inclusive_expiry_limits(self) -> None:
        empty, _ = self.command("# none", "check")
        self.assertIn("0 quarantined iOS test(s)", empty)

        stdout, _ = self.command(
            entry("CoveTests/Unit/testOne")
            + entry("CoveUITests/Launch/testTwo", TODAY + timedelta(days=60)),
            "check",
        )
        self.assertEqual(stdout.count("::notice title=Quarantined iOS test::"), 2)
        self.assertIn(f"(timeout 10%250A), see {ISSUE}", stdout)

    def test_check_reports_both_date_errors_but_expired_tests_still_skip(self) -> None:
        contents = (
            entry("CoveTests/Unit/testOne", TODAY - timedelta(days=1))
            + entry("CoveCloudBackupUITests/Backup/testTwo", TODAY + timedelta(days=61))
            + entry("CoveTests/Unit/testTwo")
        )
        stdout, stderr = self.command(contents, "check", expected=1)
        self.assertEqual(stdout.count("::error title=Quarantined iOS test::"), 2)
        self.assertIn("Expired quarantine", stderr)
        self.assertIn("more than 60 days", stderr)

        stdout, stderr = self.command(contents, "skip-args", "--target", "CoveTests")
        self.assertEqual(
            stdout,
            "-skip-testing:CoveTests/Unit/testOne\n-skip-testing:CoveTests/Unit/testTwo\n",
        )
        self.assertIn(ISSUE, stderr)
        self.assertIn("expired", stderr)

    def test_a_wrong_ui_target_or_missing_method_fails_before_printing_any_skips(self) -> None:
        for identifier in ("CoveUITests/Backup/testOne", "CoveTests/Unit/testOn"):
            with self.subTest(identifier=identifier):
                stdout, stderr = self.command(
                    entry("CoveTests/Unit/testOne") + entry(identifier),
                    "skip-args",
                    "--target",
                    "CoveTests",
                    expected=1,
                )
                self.assertEqual(stdout, "")
                self.assertIn("Invalid ios/test-quarantine.toml", stderr)

    def test_rejects_malformed_or_duplicate_entries(self) -> None:
        valid = entry("CoveTests/Unit/testOne")
        for invalid in (
            valid + valid,
            "tests = []",
            "test = 1",
            "[[test]]",
            valid + "extra = 1",
            valid.replace("CoveTests", "Other"),
            valid.replace("/testOne", ""),
            valid.replace("testOne", "one"),
            valid.replace("testOne", "testOne -only-testing:Other"),
            valid.replace("testOne", "testÖne"),
            valid.replace(ISSUE, ISSUE + "a"),
            valid.replace(ISSUE, ISSUE[:-1] + "01"),
            valid.replace(str(TODAY), f'"{TODAY}"'),
            valid.replace(str(TODAY), f"{TODAY}T00:00:00Z"),
            valid.replace("timeout 10%0A", "   "),
            valid.replace("timeout", r"first\nsecond"),
        ):
            with self.subTest(contents=invalid):
                self.manifest.write_text(invalid, encoding="utf-8")
                with self.assertRaises(ValueError):
                    load(self.ios)
