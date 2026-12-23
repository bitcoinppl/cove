"""Tests how ci.yml splits the Linux tests into parts and how the required check, test
(ubuntu-24.04), reports them, by running that check's own condition and script

    python3 -I -m unittest discover -s .github/scripts -p "test_*.py"
"""

import re
import subprocess
import textwrap
import unittest
from dataclasses import dataclass
from pathlib import Path
from typing import Final

from test_ci_stack import job_blocks

CI: Final = Path(__file__).resolve().parent.parent / "workflows" / "ci.yml"

PARTS_JOB: Final = "test-ubuntu-part"
CHECK_JOB: Final = "test-ubuntu"


@dataclass(frozen=True, slots=True)
class CiRun:
    """The results in one CI run that decide the check"""

    # what the changes job ended with and its `test` output, empty when it never wrote one
    changes: str
    test: str
    # the parts' combined result, as GitHub reports a matrix job to the jobs that need it
    parts: str
    cancelled: bool = False


def runs(job: str, run: CiRun) -> bool:
    """Whether `job`'s if lets it start in `run`"""
    found = re.search(r"(?m)^    if: \$\{\{ (.+) \}\}$", job)
    assert found is not None

    expression = found[1].replace("&&", " and ").replace("||", " or ")
    expression = re.sub(r"!(?!=)", " not ", expression)
    values = {
        "always()": "True",
        "cancelled()": repr(run.cancelled),
        "needs.changes.result": repr(run.changes),
        "needs.changes.outputs.test": repr(run.test),
    }
    for name, value in values.items():
        expression = re.sub(rf"(?<![\w.]){re.escape(name)}(?![\w.])", value, expression)

    # a name this doesn't know fails here, so a new condition has to be added above
    return bool(eval(expression, {"__builtins__": {}}))


def conclusion(check: str, run: CiRun) -> str:
    """What the check reports for `run`: skipped, or how its script ends as GitHub runs it"""
    if not runs(check, run):
        return "skipped"

    script = re.search(r"(?m)^        run: \|\n((?:          .+\n)+)", check)
    assert script is not None
    ended = subprocess.run(
        ["bash", "--noprofile", "--norc", "-e", "-c", textwrap.dedent(script[1])],
        env={"PARTS": run.parts},
        capture_output=True,
        check=False,
    )
    return "success" if ended.returncode == 0 else "failure"


class LinuxTestsTests(unittest.TestCase):
    def setUp(self) -> None:
        if not CI.exists():
            self.skipTest(f"{CI} isn't checked out")

        jobs = job_blocks(CI.read_text(encoding="utf-8"))
        self.parts, self.check, self.macos = jobs[PARTS_JOB], jobs[CHECK_JOB], jobs["test-macos"]

    def test_the_parts_cover_every_slice_once_and_the_doctests_once(self) -> None:
        listed = re.search(r"(?m)^        part: \[(.+)\]$", self.parts)
        assert listed is not None
        parts = [int(part) for part in listed[1].split(",")]

        # a gap or a repeat in this list would skip tests or run them twice
        self.assertEqual(parts, list(range(1, len(parts) + 1)))
        self.assertIn(
            "      TEST_PARTITION: slice:${{ matrix.part }}/${{ strategy.job-total }}\n", self.parts
        )
        self.assertIn('${TEST_PARTITION:+--partition "$TEST_PARTITION"}\n', self.parts)
        self.assertIn("      RUN_DOCTESTS: ${{ matrix.part == 1 }}\n", self.parts)

    def test_macos_shares_the_steps_and_runs_them_whole(self) -> None:
        self.assertIn("    steps: &rust-test-steps\n", self.parts)
        self.assertIn("    steps: *rust-test-steps\n", self.macos)
        for name in ("TEST_PARTITION", "RUN_DOCTESTS", "strategy:"):
            with self.subTest(name=name):
                self.assertNotIn(name, self.macos)

    def test_the_check_has_the_required_name_and_waits_on_the_parts(self) -> None:
        self.assertIn("    name: test (ubuntu-24.04)\n", self.check)
        self.assertIn(f"    needs: [changes, {PARTS_JOB}]\n", self.check)
        self.assertIn(f"          PARTS: ${{{{ needs.{PARTS_JOB}.result }}}}\n", self.check)

    def test_the_check_passes_only_when_every_part_passed(self) -> None:
        cases = {
            "every part passed": (CiRun("success", "true", "success"), "success"),
            "a part failed": (CiRun("success", "true", "failure"), "failure"),
            "a part timed out or was cancelled": (
                CiRun("success", "true", "cancelled"),
                "failure",
            ),
            "the parts were skipped": (CiRun("success", "true", "skipped"), "failure"),
            "the parts have no result": (CiRun("success", "true", ""), "failure"),
            "the planner failed and every part passed": (
                CiRun("failure", "", "success"),
                "success",
            ),
            "the planner failed and a part failed": (CiRun("failure", "", "failure"), "failure"),
            "the run was cancelled while planning": (
                CiRun("cancelled", "", "skipped", cancelled=True),
                "failure",
            ),
            "the run was cancelled during the parts": (
                CiRun("success", "true", "cancelled", cancelled=True),
                "failure",
            ),
        }

        for name, (run, expected) in cases.items():
            with self.subTest(name):
                self.assertEqual(conclusion(self.check, run), expected)

    def test_the_check_skips_with_the_parts_when_the_change_needs_no_tests(self) -> None:
        filtered = CiRun("success", "false", "skipped")

        self.assertFalse(runs(self.parts, filtered))
        # branch protection counts a skipped check as passed
        self.assertEqual(conclusion(self.check, filtered), "skipped")


if __name__ == "__main__":
    unittest.main()
