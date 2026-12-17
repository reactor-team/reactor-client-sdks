#!/usr/bin/env python3
"""Tests for check-privacy-manifest.py. Run: python3 scripts/test_check_privacy_manifest.py"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import plistlib
import tempfile
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "check_privacy_manifest", Path(__file__).with_name("check-privacy-manifest.py")
)
assert _spec is not None and _spec.loader is not None
check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(check)

REPO_ROOT = Path(__file__).resolve().parent.parent
SHIPPED = REPO_ROOT / "sdks/swift/Sources/Reactor/PrivacyInfo.xcprivacy"
README = REPO_ROOT / "sdks/swift/README.md"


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

    def test_an_integer_is_not_a_boolean(self):
        manifest = shipped()
        manifest["NSPrivacyTracking"] = 0
        self.assertEqual(len(problems(manifest)), 1)

    def test_a_category_the_sdk_does_not_declare_is_named(self):
        manifest = shipped()
        manifest["NSPrivacyAccessedAPITypes"].append(
            {
                "NSPrivacyAccessedAPIType": "NSPrivacyAccessedAPICategoryUserDefaults",
                "NSPrivacyAccessedAPITypeReasons": ["CA92.1"],
            }
        )
        found = problems(manifest)
        self.assertEqual(len(found), 1)
        self.assertIn("NSPrivacyAccessedAPICategoryUserDefaults", found[0])

    def test_a_missing_category_is_named(self):
        manifest = shipped()
        manifest["NSPrivacyAccessedAPITypes"].remove(boot_time(manifest))
        found = problems(manifest)
        self.assertEqual(len(found), 1)
        self.assertIn("NSPrivacyAccessedAPICategorySystemBootTime", found[0])

    def test_a_category_declared_twice_is_a_problem(self):
        manifest = shipped()
        manifest["NSPrivacyAccessedAPITypes"].append(dict(boot_time(manifest)))
        self.assertEqual(len(problems(manifest)), 1)

    def test_a_key_apple_does_not_define_in_an_entry_is_named(self):
        manifest = shipped()
        boot_time(manifest)["NSPrivacyNotes"] = "anything"
        self.assertIn("NSPrivacyNotes", problems(manifest)[0])

    def test_a_repeated_reason_or_purpose_is_a_problem(self):
        manifest = shipped()
        boot_time(manifest)["NSPrivacyAccessedAPITypeReasons"].append("35F9.1")
        found = problems(manifest)
        self.assertEqual(len(found), 1)
        self.assertIn("NSPrivacyAccessedAPITypeReasons", found[0])
        self.assertIn("35F9.1", found[0])

        manifest = shipped()
        purposes = manifest["NSPrivacyCollectedDataTypes"][0]["NSPrivacyCollectedDataTypePurposes"]
        purposes.append("NSPrivacyCollectedDataTypePurposeAnalytics")
        found = problems(manifest)
        self.assertEqual(len(found), 1)
        self.assertIn("NSPrivacyCollectedDataTypePurposes", found[0])
        self.assertIn("NSPrivacyCollectedDataTypePurposeAnalytics", found[0])


class CommandLine(unittest.TestCase):
    """The exit status is what scripts/swift.sh acts on."""

    def run_main(self, path: Path) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            status = check.main([str(path)])
        return status, out.getvalue(), err.getvalue()

    def test_the_shipped_manifest_exits_zero(self):
        self.assertEqual(self.run_main(SHIPPED), (0, f"privacy manifest ok: {SHIPPED}\n", ""))

    def test_a_problem_exits_one_with_one_line_for_it(self):
        manifest = shipped()
        manifest["NSPrivacyTracking"] = True
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "PrivacyInfo.xcprivacy"
            with path.open("wb") as file:
                plistlib.dump(manifest, file)
            status, out, err = self.run_main(path)
        self.assertEqual((status, out), (1, ""))
        self.assertEqual(len(err.splitlines()), 1)

    def test_a_file_that_is_not_a_property_list_exits_one(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "PrivacyInfo.xcprivacy"
            path.write_text("not a property list")
            status, out, err = self.run_main(path)
        self.assertEqual((status, out), (1, ""))
        self.assertEqual(len(err.splitlines()), 1)

    def run_bytes(self, data: bytes) -> tuple[int, str, str]:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "PrivacyInfo.xcprivacy"
            path.write_bytes(data)
            return self.run_main(path)

    def shipped_text_with(self, before: str, added: str) -> bytes:
        """The shipped manifest's text with `added` put in front of `before`."""
        text = SHIPPED.read_text(encoding="utf-8")
        self.assertEqual(text.count(before), 1, f"the shipped manifest has one {before!r}")
        return text.replace(before, added + before).encode()

    def test_a_top_level_key_given_twice_exits_one(self):
        # A property list reader keeps one value of a repeated key and says
        # nothing. Here it is the declared array that is kept, so the content
        # alone compares equal.
        accessed_key = "    <key>NSPrivacyAccessedAPITypes</key>\n"
        data = self.shipped_text_with(accessed_key, accessed_key + "    <array/>\n")
        status, out, err = self.run_bytes(data)
        self.assertEqual((status, out), (1, ""))
        self.assertEqual(len(err.splitlines()), 1)
        self.assertIn("NSPrivacyAccessedAPITypes", err)

    def test_a_key_given_twice_inside_an_entry_exits_one(self):
        reasons_key = "            <key>NSPrivacyAccessedAPITypeReasons</key>\n"
        array = "            <array>\n"
        boot_time_reasons = reasons_key + array + "                <string>35F9.1</string>\n"
        other_reasons = (
            reasons_key + array + "                <string>E174.1</string>\n            </array>\n"
        )
        status, out, err = self.run_bytes(self.shipped_text_with(boot_time_reasons, other_reasons))
        self.assertEqual((status, out), (1, ""))
        self.assertEqual(len(err.splitlines()), 1)
        self.assertIn("NSPrivacyAccessedAPITypeReasons", err)

    def test_a_binary_property_list_is_read_too(self):
        status, out, err = self.run_bytes(plistlib.dumps(shipped(), fmt=plistlib.FMT_BINARY))
        self.assertEqual((status, err), (0, ""))


class Readme(unittest.TestCase):
    def test_the_entries_to_copy_are_the_ones_the_manifest_declares(self):
        blocks = [
            block.split("```", 1)[0]
            for block in README.read_text(encoding="utf-8").split("```xml\n")[1:]
        ]
        found = [block for block in blocks if "NSPrivacyAccessedAPITypes" in block]
        self.assertEqual(len(found), 1, "the README has one XML block of entries to copy")
        copied = plistlib.loads(f'<plist version="1.0"><dict>{found[0]}</dict></plist>'.encode())
        self.assertEqual(
            copied, {"NSPrivacyAccessedAPITypes": shipped()["NSPrivacyAccessedAPITypes"]}
        )


if __name__ == "__main__":
    unittest.main()
