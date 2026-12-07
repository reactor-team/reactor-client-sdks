#!/usr/bin/env python3
"""Check the docs region markers in the SDK examples.

The docs site copies code samples out of the examples instead of keeping its
own copy. It finds a sample by file and region name, between two marker
comments written in the file's own comment style:

    # docs:start connect
    ...
    # docs:end connect

(`//`, `<!-- -->` and `{/* */}` work the same way: only the marker text
matters.) The docs read these files at a released tag, so a broken region
breaks a docs page silently. This check fails when:

* a region is opened and never closed, or closed without being opened;
* regions overlap instead of nesting (an end must close the innermost open one);
* a region name repeats in one file;
* a marker has no name, or a name that is not lowercase-kebab-case;
* a file outside the example directories has a marker. CI builds every example,
  so a region there is code that compiles; anywhere else it would not be.

A region name is part of the contract with the docs: rename one only together
with the docs page that reads it.

Usage: check-docs-regions.py [FILE ...]   (default: every file git knows about)
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# A marker anywhere on a line: the comment syntax around it is the language's.
MARKER = re.compile(r"docs:(start|end)\b(.*)")
NAME = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
# A comment closer that may follow the name: HTML's, or JSX's `*/}`.
CLOSER = re.compile(r"\s*(?:-->|\*/\s*\}?)\s*$")

# The directories CI builds or type-checks: every example in them, per SDK.
EXAMPLE_DIRS = re.compile(r"^sdks/[^/]+/(?:examples|Examples)/")

# Files that talk about the markers rather than mark anything.
SELF = {"scripts/check-docs-regions.py", "scripts/test_check_docs_regions.py"}


def check_text(path: str, text: str) -> list[str]:
    """Every problem with the markers in one file's `text`, as `path:line: message`."""
    errors: list[str] = []
    open_regions: list[tuple[str, int]] = []
    seen: dict[str, int] = {}
    has_marker = False

    for number, line in enumerate(text.splitlines(), start=1):
        match = MARKER.search(line)
        if match is None:
            continue
        has_marker = True
        kind, rest = match.group(1), match.group(2)
        where = f"{path}:{number}"

        if MARKER.search(rest):
            errors.append(f"{where}: more than one docs marker on a line")
            continue
        # What is left once the comment's own closer, if any, is taken off: the name.
        name = CLOSER.sub("", rest).strip()
        if not name:
            errors.append(f"{where}: docs:{kind} needs a region name")
            continue
        if not NAME.fullmatch(name):
            errors.append(
                f"{where}: region name {name!r} must be one lowercase-kebab-case word "
                "(a-z, 0-9, '-')"
            )
            continue

        if kind == "start":
            if name in seen:
                errors.append(
                    f"{where}: region {name!r} is already used in this file (line {seen[name]})"
                )
                continue
            seen[name] = number
            open_regions.append((name, number))
        else:
            if not open_regions or all(open_name != name for open_name, _ in open_regions):
                errors.append(f"{where}: docs:end {name} has no matching docs:start")
                continue
            innermost, started = open_regions[-1]
            if innermost != name:
                errors.append(
                    f"{where}: docs:end {name} closes over {innermost!r} (opened on line "
                    f"{started}); regions must nest"
                )
            # Close it either way, so one mistake reports once.
            open_regions = [(n, line_no) for n, line_no in open_regions if n != name]

    for name, started in open_regions:
        errors.append(f"{path}:{started}: docs:start {name} has no matching docs:end")

    if has_marker and not EXAMPLE_DIRS.match(path):
        errors.append(
            f"{path}: docs regions belong in an SDK's examples directory, which CI builds"
        )
    return errors


def tracked_files() -> list[str]:
    """Every file in the work tree git knows about or would add, relative to ROOT."""
    out = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"],
        cwd=ROOT,
        check=True,
        capture_output=True,
    ).stdout
    return sorted({p for p in out.decode().split("\0") if p})


def main(argv: list[str]) -> int:
    paths = argv or tracked_files()
    errors: list[str] = []
    regions = 0
    for rel in paths:
        if rel in SELF:
            continue
        file = ROOT / rel
        if not file.is_file():
            continue
        try:
            text = file.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue  # binary
        if "docs:" not in text:
            continue
        errors.extend(check_text(rel, text))
        regions += sum(1 for line in text.splitlines() if re.search(r"docs:start\b", line))

    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        print(f"docs regions: {len(errors)} problem(s)", file=sys.stderr)
        return 1
    print(f"docs regions: {regions} region(s), all well formed")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
