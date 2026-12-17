#!/usr/bin/env python3
"""Check a privacy manifest against what the Swift SDK declares.

The Swift package ships `sdks/swift/Sources/Reactor/PrivacyInfo.xcprivacy`.
This compares a manifest with that one declaration, `EXPECTED` below, and with
nothing looser:

* the top-level keys are exactly Apple's four, because Apple rejects a
  manifest with a key or value it does not define;
* no dictionary gives a key twice, because a reader keeps one of the two
  values and does not say which;
* tracking is off, and there are no tracking domains;
* the collected data types are exactly Performance Data and Other Diagnostic
  Data, each not linked to the user, not used for tracking, and collected for
  App Functionality and Analytics;
* the accessed API categories are exactly File Timestamp (`C617.1`, `3B52.1`)
  and System Boot Time (`35F9.1`, `8FFB.1`).

Reasons and purposes are compared as sets: their order means nothing, but a
value given twice is a problem. A change to what the SDK declares changes
`EXPECTED`, the manifest and the block the README gives to copy
(`sdks/swift/README.md`) together, and a test holds that block to the manifest.

`scripts/swift.sh privacy-manifest` runs this on the manifest inside the built
package, which is what proves the package carries it.

Usage: check-privacy-manifest.py PATH
"""

from __future__ import annotations

import plistlib
import sys
from typing import Any
from xml.etree import ElementTree
from xml.parsers.expat import ExpatError

TRACKING = "NSPrivacyTracking"
TRACKING_DOMAINS = "NSPrivacyTrackingDomains"
COLLECTED = "NSPrivacyCollectedDataTypes"
ACCESSED = "NSPrivacyAccessedAPITypes"

COLLECTED_TYPE = "NSPrivacyCollectedDataType"
PURPOSES = "NSPrivacyCollectedDataTypePurposes"
CATEGORY = "NSPrivacyAccessedAPIType"
REASONS = "NSPrivacyAccessedAPITypeReasons"

# The fields both collected types share. Both are client stats.
_STATS = {
    "NSPrivacyCollectedDataTypeLinked": False,
    "NSPrivacyCollectedDataTypeTracking": False,
    PURPOSES: [
        "NSPrivacyCollectedDataTypePurposeAppFunctionality",
        "NSPrivacyCollectedDataTypePurposeAnalytics",
    ],
}

EXPECTED: dict[str, Any] = {
    TRACKING: False,
    TRACKING_DOMAINS: [],
    COLLECTED: [
        {COLLECTED_TYPE: "NSPrivacyCollectedDataTypePerformanceData", **_STATS},
        {COLLECTED_TYPE: "NSPrivacyCollectedDataTypeOtherDiagnosticData", **_STATS},
    ],
    ACCESSED: [
        {CATEGORY: "NSPrivacyAccessedAPICategoryFileTimestamp", REASONS: ["C617.1", "3B52.1"]},
        {CATEGORY: "NSPrivacyAccessedAPICategorySystemBootTime", REASONS: ["35F9.1", "8FFB.1"]},
    ],
}

# The fields whose values are compared as sets.
_SETS = {PURPOSES, REASONS}


def _same(got: Any, want: Any) -> bool:
    """Equal and of the same type: a plist's `<integer>0</integer>` is not `<false/>`."""
    return type(got) is type(want) and got == want


def _strings(value: Any) -> set[str] | None:
    """`value` as a set of strings, or None when it is not an array of strings."""
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        return None
    return set(value)


def _set_difference(field: str, got: Any, want: list[str]) -> str | None:
    """How an array compared as a set differs from `want`, or None when it does not."""
    found = _strings(got)
    if found is None:
        return f"{field} is not an array of strings"
    missing = sorted(set(want) - found)
    extra = sorted(found - set(want))
    repeated = sorted(item for item in found if got.count(item) > 1)
    if not missing and not extra and not repeated:
        return None
    parts = []
    if missing:
        parts.append(f"lacks {', '.join(missing)}")
    if extra:
        parts.append(f"has unexpected {', '.join(extra)}")
    if repeated:
        parts.append(f"repeats {', '.join(repeated)}")
    return f"{field} {' and '.join(parts)}"


def _entry_differences(entry: dict, want: dict) -> list[str]:
    """Every field of one array entry that differs from `want`."""
    differences: list[str] = []
    for field in want:
        if field not in entry:
            differences.append(f"{field} is missing")
        elif field in _SETS:
            difference = _set_difference(field, entry[field], want[field])
            if difference:
                differences.append(difference)
        elif not _same(entry[field], want[field]):
            differences.append(f"{field} is {entry[field]!r}, expected {want[field]!r}")
    for field in entry:
        if field not in want:
            differences.append(f"{field} is not a key Apple defines here")
    return differences


def _array_problems(key: str, name_field: str, value: Any) -> list[str]:
    """One problem for each entry of `key` that is missing, unexpected or differs.

    An array of dictionaries named by `name_field`: a collected data type, or an
    accessed API category.
    """
    if not isinstance(value, list) or not all(isinstance(entry, dict) for entry in value):
        return [f"{key} is not an array of dictionaries"]
    expected = {entry[name_field]: entry for entry in EXPECTED[key]}
    found: list[str] = []
    seen: set[str] = set()
    for entry in value:
        name = entry.get(name_field)
        if not isinstance(name, str) or name not in expected:
            found.append(f"{key}: an entry named {name!r} is not one the SDK declares")
            continue
        if name in seen:
            found.append(f"{key}: {name} appears more than once")
            continue
        seen.add(name)
        differences = _entry_differences(entry, expected[name])
        if differences:
            found.append(f"{key}: {name}: {'; '.join(differences)}")
    for name in expected:
        if name not in seen:
            found.append(f"{key}: {name} is missing")
    return found


def problems(manifest: dict) -> list[str]:
    """Every way `manifest` differs from `EXPECTED`, one line each."""
    found: list[str] = []
    for key in manifest:
        if key not in EXPECTED:
            found.append(f"{key} is not a key Apple defines for a privacy manifest")
    for key in EXPECTED:
        if key not in manifest:
            found.append(f"{key} is missing")

    for key in (TRACKING, TRACKING_DOMAINS):
        if key in manifest and not _same(manifest[key], EXPECTED[key]):
            found.append(f"{key} is {manifest[key]!r}, expected {EXPECTED[key]!r}")
    if COLLECTED in manifest:
        found.extend(_array_problems(COLLECTED, COLLECTED_TYPE, manifest[COLLECTED]))
    if ACCESSED in manifest:
        found.extend(_array_problems(ACCESSED, CATEGORY, manifest[ACCESSED]))
    return found


def repeated_keys(data: bytes) -> list[str]:
    """One line for each key an XML property list gives twice in one dictionary.

    `plistlib` keeps the last value of a repeated key and reports nothing, so
    a manifest with a second, different array beside the declared one can
    compare equal. A binary property list has no text to scan and gives none.
    """
    if data.startswith(b"bplist00"):
        return []
    found: list[str] = []
    for dictionary in ElementTree.fromstring(data).iter("dict"):
        seen: set[str] = set()
        for child in dictionary:
            if child.tag != "key":
                continue
            name = child.text or ""
            line = f"{name} is given more than once in one dictionary, and only one value is read"
            if name in seen and line not in found:
                found.append(line)
            seen.add(name)
    return found


def main(argv: list[str]) -> int:
    if len(argv) != 1:
        print("usage: check-privacy-manifest.py PATH", file=sys.stderr)
        return 2
    path = argv[0]
    try:
        with open(path, "rb") as file:
            data = file.read()
        manifest = plistlib.loads(data)
        repeated = repeated_keys(data)
    except (OSError, ValueError, ExpatError, ElementTree.ParseError) as error:
        print(f"{path}: cannot read a property list: {error}", file=sys.stderr)
        return 1
    if not isinstance(manifest, dict):
        print(f"{path}: the top level is not a dictionary", file=sys.stderr)
        return 1

    found = repeated + problems(manifest)
    for problem in found:
        print(f"{path}: {problem}", file=sys.stderr)
    if found:
        return 1
    print(f"privacy manifest ok: {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
