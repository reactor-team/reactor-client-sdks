#!/usr/bin/env python3
"""Tests for check-privacy-manifest.py. Run: python3 scripts/test_check_privacy_manifest.py"""

from __future__ import annotations

import importlib.util
import plistlib
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "check_privacy_manifest", Path(__file__).with_name("check-privacy-manifest.py")
)
assert _spec is not None and _spec.loader is not None
check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(check)

SHIPPED = (
    Path(__file__).resolve().parent.parent / "sdks/swift/Sources/Reactor/PrivacyInfo.xcprivacy"
)


def problems(manifest: dict) -> list[str]:
    return check.problems(manifest)


def shipped() -> dict:
    """The manifest the package ships, freshly loaded, so a test can change it."""
    with SHIPPED.open("rb") as file:
        return plistlib.load(file)


def accessed(manifest: dict, category: str) -> dict:
    """The `NSPrivacyAccessedAPITypes` entry for one category."""
    for entry in manifest["NSPrivacyAccessedAPITypes"]:
        if entry["NSPrivacyAccessedAPIType"] == category:
            return entry
    raise AssertionError(f"the shipped manifest has no {category} entry")


def boot_time(manifest: dict) -> dict:
    return accessed(manifest, "NSPrivacyAccessedAPICategorySystemBootTime")


def file_timestamp(manifest: dict) -> dict:
    return accessed(manifest, "NSPrivacyAccessedAPICategoryFileTimestamp")


class Shipped(unittest.TestCase):
    def test_the_shipped_manifest_has_no_problems(self):
        self.assertEqual(problems(shipped()), [])


class Changed(unittest.TestCase):
    def test_a_missing_reason_is_named(self):
        manifest = shipped()
        boot_time(manifest)["NSPrivacyAccessedAPITypeReasons"].remove("8FFB.1")
        found = problems(manifest)
        self.assertEqual(len(found), 1)
        self.assertIn("NSPrivacyAccessedAPICategorySystemBootTime", found[0])
        self.assertIn("8FFB.1", found[0])

    def test_a_reason_under_the_wrong_category_is_a_problem(self):
        manifest = shipped()
        boot_time(manifest)["NSPrivacyAccessedAPITypeReasons"].remove("35F9.1")
        file_timestamp(manifest)["NSPrivacyAccessedAPITypeReasons"].append("35F9.1")
        self.assertEqual(len(problems(manifest)), 2)

    def test_a_key_apple_does_not_define_is_named(self):
        manifest = shipped()
        manifest["NSPrivacyNotes"] = "anything"
        self.assertIn("NSPrivacyNotes", problems(manifest)[0])

    def test_tracking_must_be_off(self):
        manifest = shipped()
        manifest["NSPrivacyTracking"] = True
        self.assertEqual(len(problems(manifest)), 1)

    def test_a_collected_type_must_not_be_linked(self):
        manifest = shipped()
        manifest["NSPrivacyCollectedDataTypes"][0]["NSPrivacyCollectedDataTypeLinked"] = True
        self.assertEqual(len(problems(manifest)), 1)


if __name__ == "__main__":
    unittest.main()
