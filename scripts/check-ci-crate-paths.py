#!/usr/bin/env python3
"""Check that each workflow's path filters name exactly the crates it builds.

A change to a crate must run the jobs of every SDK whose library links that
crate, and only those. `crates/**` in an SDK's filter breaks the second half:
a change only to the robot crates then runs the Swift, Java and C++ jobs and
releases. A list that misses a crate breaks the first half, which is worse: a
change that breaks an SDK's library does not run its jobs.

So every path list that names a crate is declared below, with the libraries
it builds, and checked against the dependency graph read from the workspace's
Cargo.toml files:

* EXACT: the list covers every workspace crate those libraries are built from,
  and touches no other crate.
* SUBSET: the list touches no crate outside them, and may name fewer: a
  deliberately narrow pull_request trigger, or an anchor that is one part of a
  filter.

A crate is "covered" when the list matches both its Cargo.toml and a file in
its src/, and "touched" when it matches either.

A new filter in ci.yml, or a new workflow whose trigger paths name a crate,
fails here until it is declared below.

Dependency-free (tomllib, Python 3.11+) and text-only, so it runs in the repo
lints job without a Rust toolchain. Exits non-zero with a message per problem.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11
    sys.exit("check-ci-crate-paths.py needs Python 3.11 or later (tomllib); run it with mise")

ROOT = Path(__file__).resolve().parent.parent

EXACT = "exact"
SUBSET = "subset"

# Every workspace member: `rust` tests the whole workspace.
ALL = "*"

# The cargo packages each list builds. Package names, not directories.
LIBFFI = ["reactor-ffi"]
LIBROBOT = ["reactor-robot-lib"]
WASM = ["reactor-wasm"]

# ci.yml's dorny/paths-filter filters, anchors included (an anchor is a filter
# too). Every filter must be listed here.
CI_FILTERS: dict[str, tuple[list[str] | str, str]] = {
    "shared": ([], EXACT),
    "cargo": ([], EXACT),
    "native": (LIBFFI, EXACT),
    # libreactor_robot's own crates only; a filter that uses it adds `native`.
    "robot": (LIBROBOT, SUBSET),
    "wasm": (WASM, EXACT),
    "integration": ([], EXACT),
    "rust": (ALL, EXACT),
    "python": (LIBFFI, EXACT),
    # reactor_robot loads libreactor_robot; its tests load libreactor_ffi
    # beside it, to check that the two coexist in one process.
    "robot_python": (LIBROBOT + LIBFFI, EXACT),
    "js": (WASM, EXACT),
    "cpp": (LIBFFI, EXACT),
    "java": (LIBFFI, EXACT),
    "android": (LIBFFI, EXACT),
    "swift": (LIBFFI, EXACT),
    "swift_privacy_manifest": ([], EXACT),
    "swift_package": (LIBFFI, EXACT),
}

# The `on.<event>.paths` lists of the other workflows that name a crate.
WORKFLOW_PATHS: dict[str, dict[str, tuple[list[str] | str, str]]] = {
    "release-android.yml": {"push": (LIBFFI, EXACT), "pull_request": (LIBFFI, SUBSET)},
    "release-java.yml": {"push": (LIBFFI, EXACT), "pull_request": (LIBFFI, SUBSET)},
    "release-cpp.yml": {"push": (LIBFFI, EXACT), "pull_request": (LIBFFI, SUBSET)},
    "release-swift.yml": {"push": (LIBFFI, EXACT), "pull_request": (LIBFFI, SUBSET)},
    "release-js.yml": {"push": (WASM, EXACT), "pull_request": (WASM, SUBSET)},
    "release-python.yml": {"push": (LIBFFI, EXACT), "pull_request": (LIBFFI, SUBSET)},
    "js-consumer-tests.yml": {"pull_request": (WASM, SUBSET)},
    # The wheel carries libreactor_robot only.
    "release-robot-python.yml": {"push": (LIBROBOT, EXACT), "pull_request": (LIBROBOT, EXACT)},
}


# ── The workspace ────────────────────────────────────────────────────────────


def workspace() -> dict[str, tuple[str, set[str]]]:
    """Each member's package name -> (its directory, the members it depends on).

    Normal and build dependencies count, target-specific ones included: they
    are what a library is built from. Dev-dependencies do not.
    """
    root = tomllib.loads((ROOT / "Cargo.toml").read_text())
    manifests = {}
    for member in root["workspace"]["members"]:
        manifest = tomllib.loads((ROOT / member / "Cargo.toml").read_text())
        manifests[manifest["package"]["name"]] = (member, manifest)

    def dep_names(table: dict) -> set[str]:
        names = set()
        for key, value in table.items():
            name = value.get("package", key) if isinstance(value, dict) else key
            names.add(name)
        return names

    members = {}
    for name, (member, manifest) in manifests.items():
        deps = set()
        tables = [manifest]
        tables += manifest.get("target", {}).values()
        for table in tables:
            for section in ("dependencies", "build-dependencies"):
                deps |= dep_names(table.get(section, {}))
        members[name] = (member, deps & manifests.keys())
    return members


def closure(members: dict[str, tuple[str, set[str]]], libs: list[str] | str) -> set[str]:
    """The packages `libs` are built from, themselves included."""
    if libs == ALL:
        return set(members)
    seen: set[str] = set()
    todo = list(libs)
    while todo:
        name = todo.pop()
        if name not in members:
            raise SystemExit(f"check-ci-crate-paths.py names {name!r}, not a workspace member")
        if name not in seen:
            seen.add(name)
            todo += members[name][1]
    return seen


# ── Globs ────────────────────────────────────────────────────────────────────


def glob_regex(pattern: str) -> re.Pattern[str]:
    """GitHub's and paths-filter's glob: `**` crosses `/`, `*` and `?` do not."""
    out = ""
    i = 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out += "(?:.*/)?"
            i += 3
        elif pattern.startswith("**", i):
            out += ".*"
            i += 2
        elif pattern[i] == "*":
            out += "[^/]*"
            i += 1
        elif pattern[i] == "?":
            out += "[^/]"
            i += 1
        else:
            out += re.escape(pattern[i])
            i += 1
    return re.compile(out + r"\Z")


def matches(patterns: list[str], path: str) -> bool:
    """Whether `path` is in the list; a later `!pattern` takes it out again."""
    hit = False
    for pattern in patterns:
        if pattern.startswith("!"):
            if glob_regex(pattern[1:]).match(path):
                hit = False
        elif glob_regex(pattern).match(path):
            hit = True
    return hit


def probes(directory: str) -> list[str]:
    return [f"{directory}/Cargo.toml", f"{directory}/src/lib.rs"]


# ── Reading the workflows ────────────────────────────────────────────────────

ITEM = re.compile(r"""^\s*-\s+(?:'([^']*)'|"([^"]*)"|\*([\w-]+)|([^\s#'"][^#]*?))\s*(?:#.*)?$""")


def indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def significant(line: str) -> bool:
    stripped = line.strip()
    return bool(stripped) and not stripped.startswith("#")


def ci_filters(text: str) -> dict[str, list[str]]:
    """ci.yml's paths-filter filters, with every anchor expanded."""
    lines = text.splitlines()
    starts = [i for i, line in enumerate(lines) if re.match(r"^\s*filters:\s*\|\s*$", line)]
    if len(starts) != 1:
        raise SystemExit(f"ci.yml: expected one `filters: |` block, found {len(starts)}")
    start = starts[0]
    base = indent(lines[start])
    raw: dict[str, list[tuple[str, str]]] = {}
    current = None
    for line in lines[start + 1 :]:
        if not significant(line):
            continue
        if indent(line) <= base:
            break
        key = re.match(r"^\s*([\w-]+):\s*(?:&([\w-]+))?\s*$", line)
        if key:
            current = key.group(1)
            if key.group(2) and key.group(2) != current:
                raise SystemExit(f"ci.yml: anchor &{key.group(2)} must be named as its filter")
            raw[current] = []
            continue
        item = ITEM.match(line)
        if not item or current is None:
            raise SystemExit(f"ci.yml: cannot read filter line {line.strip()!r}")
        quoted = item.group(1) if item.group(1) is not None else item.group(2)
        if item.group(3):
            raw[current].append(("alias", item.group(3)))
        else:
            raw[current].append(("path", quoted if quoted is not None else item.group(4)))

    def expand(name: str, stack: tuple[str, ...] = ()) -> list[str]:
        if name in stack:
            raise SystemExit(f"ci.yml: anchor cycle through {name}")
        if name not in raw:
            raise SystemExit(f"ci.yml: alias *{name} names no filter")
        out = []
        for kind, value in raw[name]:
            out += expand(value, stack + (name,)) if kind == "alias" else [value]
        return out

    return {name: expand(name) for name in raw}


def trigger_paths(text: str, workflow: str) -> dict[str, list[str]]:
    """`on.<event>.paths` of a workflow, by event."""
    lines = text.splitlines()
    out: dict[str, list[str]] = {}
    in_on = False
    event = None
    paths_indent = None
    for line in lines:
        if not significant(line):
            continue
        if indent(line) == 0:
            in_on = re.match(r"^['\"]?on['\"]?:", line) is not None
            event = None
            paths_indent = None
            continue
        if not in_on:
            continue
        if paths_indent is not None:
            if indent(line) > paths_indent:
                item = ITEM.match(line)
                if not item or item.group(3):
                    raise SystemExit(f"{workflow}: cannot read path {line.strip()!r}")
                value = next(
                    g for g in (item.group(1), item.group(2), item.group(4)) if g is not None
                )
                out[event].append(value)
                continue
            paths_indent = None
        key = re.match(r"^(\s*)([\w-]+):", line)
        if not key:
            continue
        if indent(line) == 2:
            event = key.group(2)
        elif key.group(2) in ("paths", "paths-ignore") and event is not None:
            if key.group(2) == "paths-ignore":
                raise SystemExit(f"{workflow}: paths-ignore is not understood by this check")
            paths_indent = indent(line)
            out[event] = []
    return out


# ── The check ────────────────────────────────────────────────────────────────


def check(
    where: str,
    patterns: list[str],
    spec: tuple[list[str] | str, str],
    members: dict[str, tuple[str, set[str]]],
) -> list[str]:
    libs, mode = spec
    wanted = closure(members, libs)
    problems = []
    for name, (directory, _) in sorted(members.items()):
        hits = [matches(patterns, probe) for probe in probes(directory)]
        touched, covered = any(hits), all(hits)
        if touched and name not in wanted:
            problems.append(
                f"{where}: matches {directory}/, but {name} is not a crate it builds"
                f" ({', '.join(sorted(wanted)) or 'none'})"
            )
        if mode == EXACT and name in wanted and not covered:
            problems.append(f"{where}: misses {directory}/, which its library is built from")
    return problems


def main() -> int:
    members = workspace()
    workflows = ROOT / ".github" / "workflows"
    problems = []

    filters = ci_filters((workflows / "ci.yml").read_text())
    for name in sorted(filters.keys() - CI_FILTERS.keys()):
        problems.append(f"ci.yml: filter {name!r} is not declared in check-ci-crate-paths.py")
    for name in sorted(CI_FILTERS.keys() - filters.keys()):
        problems.append(f"check-ci-crate-paths.py: declares ci.yml filter {name!r}, which is gone")
    for name in sorted(filters.keys() & CI_FILTERS.keys()):
        problems += check(f"ci.yml filter {name!r}", filters[name], CI_FILTERS[name], members)

    any_crate = [p for directory, _ in members.values() for p in probes(directory)]
    for path in sorted(workflows.glob("*.y*ml")):
        if path.name == "ci.yml":
            continue
        declared = WORKFLOW_PATHS.get(path.name, {})
        for event, patterns in trigger_paths(path.read_text(), path.name).items():
            where = f"{path.name} on.{event}.paths"
            if event in declared:
                problems += check(where, patterns, declared[event], members)
            elif any(matches(patterns, probe) for probe in any_crate):
                problems.append(
                    f"{where}: names a crate, but is not declared in check-ci-crate-paths.py"
                )
        for event in sorted(declared.keys() - trigger_paths(path.read_text(), path.name).keys()):
            problems.append(
                f"check-ci-crate-paths.py: declares {path.name} on.{event}.paths, which is gone"
            )
    for name in sorted(WORKFLOW_PATHS.keys() - {p.name for p in workflows.glob("*.y*ml")}):
        problems.append(f"check-ci-crate-paths.py: declares {name}, which is gone")

    if problems:
        print("CI crate paths drifted from the Cargo dependency graph:", file=sys.stderr)
        for problem in problems:
            print(f"  {problem}", file=sys.stderr)
        return 1
    checked = len(filters) + sum(len(events) for events in WORKFLOW_PATHS.values())
    print(
        f"CI crate paths OK — {checked} path lists checked against {len(members)} workspace crates"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
