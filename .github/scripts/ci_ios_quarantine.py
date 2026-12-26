"""Check ios/test-quarantine.toml or print Xcode skip arguments without building xtask

Keep the file rules and test discovery in sync with rust/xtask/src/ios/quarantine.rs
and rust/xtask/src/ios.rs, which the UI shards and local runs use
"""

import argparse
import os
import re
import sys
import tomllib
from dataclasses import dataclass
from datetime import UTC, date, datetime
from pathlib import Path
from typing import Final

# -I leaves the script's own directory off the import path
sys.path.insert(0, str(Path(__file__).resolve().parent))

from ci_quarantine import ISSUE_URL, MAX_DAYS_AHEAD

SOURCES: Final = {
    "CoveTests": "CoveTests",
    "CoveUITests": "CoveUITests",
    "CoveCloudBackupUITests": "CoveUITests",
}
TEST_ID: Final = re.compile(r"(\w+)/(\w+)/(test\w*)", re.ASCII)


@dataclass(frozen=True, slots=True)
class Entry:
    target: str
    suite: str
    method: str
    issue: str
    expires: date
    reason: str

    @property
    def identifier(self) -> str:
        return f"{self.target}/{self.suite}/{self.method}"

    def summary(self) -> str:
        return f"{self.identifier} until {self.expires} ({self.reason}), see {self.issue}"


def parse(raw: object) -> Entry:
    if not isinstance(raw, dict) or raw.keys() != {"id", "issue", "expires", "reason"}:
        raise ValueError("each [[test]] needs exactly id, issue, expires and reason")

    identifier, issue, expires, reason = (raw[k] for k in ("id", "issue", "expires", "reason"))
    match = TEST_ID.fullmatch(identifier) if isinstance(identifier, str) else None
    if not match or match[1] not in SOURCES:
        raise ValueError(f"expected Target/Class/testMethod, got {identifier!r}")

    if not isinstance(issue, str) or not ISSUE_URL.fullmatch(issue):
        raise ValueError(f"{identifier}: expected a bitcoinppl/cove issue URL")

    # datetime is a subclass of date, but a timestamp is not an expiry day
    if type(expires) is not date:
        raise ValueError(f"{identifier}: expires must be an unquoted TOML date")

    if not isinstance(reason, str) or not reason.strip() or "\n" in reason or "\r" in reason:
        raise ValueError(f"{identifier}: expected a nonempty, single-line reason")

    return Entry(match[1], match[2], match[3], issue, expires, reason)


def target_sources(project: str, target: str) -> set[str]:
    """Files in the target's Sources phase, since both UI targets use the same directory"""
    objects = dict(
        re.findall(r"^\t\t(\S+) [^\n]*= \{\n(.*?)^\t\t\};$", project, re.MULTILINE | re.DOTALL)
    )
    for body in objects.values():
        lines = {line.strip() for line in body.splitlines()}
        if "isa = PBXNativeTarget;" not in lines or f"name = {target};" not in lines:
            continue

        phase = re.search(r"^\s*(\S+) /\* Sources \*/,\s*$", body, re.MULTILINE)
        if phase and phase[1] in objects:
            return set(re.findall(r"/\* (.+?) in Sources \*/,$", objects[phase[1]], re.MULTILINE))

    raise ValueError(f"cannot find the Sources phase for {target}")


def load(ios: Path) -> list[Entry]:
    with (ios / "test-quarantine.toml").open("rb") as file:
        document = tomllib.load(file)

    tests = document.get("test", [])
    if document.keys() - {"test"} or not isinstance(tests, list):
        raise ValueError("expected only [[test]] entries")

    project = (ios / "Cove.xcodeproj/project.pbxproj").read_text(encoding="utf-8")
    entries: dict[str, Entry] = {}
    for raw in tests:
        entry = parse(raw)
        if entry.identifier in entries:
            raise ValueError(f"{entry.identifier} is listed twice")

        filename = f"{entry.suite}.swift"
        if filename not in target_sources(project, entry.target):
            raise ValueError(f"{entry.target} doesn't build {filename}")

        path = ios / SOURCES[entry.target] / filename
        source = path.read_text(encoding="utf-8")
        if not any(
            line.lstrip().startswith(f"func {entry.method}()") for line in source.splitlines()
        ):
            raise ValueError(f"{entry.identifier} names no test method in {path}")

        entries[entry.identifier] = entry

    return list(entries.values())


def check(entries: list[Entry], today: date) -> int:
    failed = False
    for entry in entries:
        days = (entry.expires - today).days
        if days < 0:
            problem = "Expired quarantine"
        elif days > MAX_DAYS_AHEAD:
            problem = f"Quarantine expires more than {MAX_DAYS_AHEAD} days ahead"
        else:
            problem = None

        if problem:
            failed = True
            print(f"{problem}: {entry.summary()}", file=sys.stderr)
        else:
            print(f"Quarantined: {entry.summary()}")

        if os.environ.get("GITHUB_ACTIONS") == "true":
            level = "error" if problem else "notice"
            message = entry.summary().replace("%", "%25")
            print(f"::{level} title=Quarantined iOS test::{message}")

    if not failed:
        print(f"{len(entries)} quarantined iOS test(s), none expired")

    return int(failed)


def main(ios: Path, today: date, argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check")
    commands.add_parser("skip-args").add_argument("--target", required=True, choices=SOURCES)
    args = parser.parse_args(argv)
    try:
        entries = load(ios)
    except (OSError, ValueError) as error:
        print(f"Invalid ios/test-quarantine.toml: {error}", file=sys.stderr)
        return 1

    if args.command == "check":
        return check(entries, today)

    # only check fails on expiry: running the flaky test again would break an unrelated job
    for entry in entries:
        if entry.target == args.target:
            print(f"Skipping quarantined {entry.summary()}", file=sys.stderr)
            if today > entry.expires:
                print("Its quarantine has expired; ios-quarantine fails", file=sys.stderr)
            print(f"-skip-testing:{entry.identifier}")

    return 0


if __name__ == "__main__":
    sys.exit(main(Path("ios"), datetime.now(UTC).date(), sys.argv[1:]))
