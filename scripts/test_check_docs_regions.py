#!/usr/bin/env python3
"""Tests for check-docs-regions.py. Run: python3 scripts/test_check_docs_regions.py"""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "check_docs_regions", Path(__file__).with_name("check-docs-regions.py")
)
assert _spec is not None and _spec.loader is not None
check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(check)

EXAMPLE = "sdks/python/examples/01_connect_and_receive.py"


def errors(text: str, path: str = EXAMPLE) -> list[str]:
    return check.check_text(path, text)


class WellFormed(unittest.TestCase):
    def test_no_markers(self) -> None:
        self.assertEqual(errors("print('hi')\n"), [])

    def test_each_comment_style(self) -> None:
        cases = {
            "sdks/python/examples/a.py": "# docs:start a\nx\n# docs:end a\n",
            "sdks/js/examples/q/src/main.ts": "// docs:start a\nx\n// docs:end a\n",
            "sdks/js/examples/q/index.html": "<!-- docs:start a -->\nx\n<!-- docs:end a -->\n",
            "sdks/js/examples/q/src/App.tsx": "{/* docs:start a */}\nx\n{/* docs:end a */}\n",
            "sdks/cpp/examples/CMakeLists.txt": "# docs:start a\nx\n# docs:end a\n",
            "sdks/swift/Examples/00_quickstart/main.swift": "// docs:start a\nx\n// docs:end a\n",
        }
        for path, text in cases.items():
            with self.subTest(path=path):
                self.assertEqual(errors(text, path), [])

    def test_indented_markers(self) -> None:
        self.assertEqual(errors("    # docs:start a\n    x\n    # docs:end a\n"), [])

    def test_nested_regions(self) -> None:
        text = "# docs:start outer\n# docs:start inner\nx\n# docs:end inner\n# docs:end outer\n"
        self.assertEqual(errors(text), [])

    def test_sibling_regions(self) -> None:
        text = "# docs:start a\nx\n# docs:end a\n# docs:start b-2\ny\n# docs:end b-2\n"
        self.assertEqual(errors(text), [])


class Broken(unittest.TestCase):
    def assert_one(self, text: str, fragment: str, path: str = EXAMPLE) -> None:
        found = errors(text, path)
        self.assertEqual(len(found), 1, found)
        self.assertIn(fragment, found[0])

    def test_start_without_end(self) -> None:
        self.assert_one("# docs:start a\nx\n", "docs:start a has no matching docs:end")

    def test_end_without_start(self) -> None:
        self.assert_one("x\n# docs:end a\n", "docs:end a has no matching docs:start")

    def test_end_with_other_name(self) -> None:
        found = errors("# docs:start a\nx\n# docs:end b\n")
        self.assertEqual(len(found), 2, found)
        self.assertIn("docs:end b has no matching docs:start", found[0])
        self.assertIn("docs:start a has no matching docs:end", found[1])

    def test_repeated_name(self) -> None:
        text = "# docs:start a\nx\n# docs:end a\n# docs:start a\ny\n# docs:end a\n"
        found = errors(text)
        self.assertIn("region 'a' is already used in this file (line 1)", found[0])

    def test_overlap(self) -> None:
        text = "# docs:start a\n# docs:start b\n# docs:end a\n# docs:end b\n"
        self.assert_one(text, "closes over 'b'")

    def test_missing_name(self) -> None:
        self.assert_one("# docs:start\nx\n", "needs a region name")

    def test_bad_name(self) -> None:
        for name in ("Connect", "send_command", "two words", "-a"):
            with self.subTest(name=name):
                found = errors(f"# docs:start {name}\nx\n# docs:end {name}\n")
                self.assertTrue(any("lowercase-kebab-case" in e for e in found), found)

    def test_two_markers_on_one_line(self) -> None:
        found = errors("# docs:start a docs:end a\n")
        self.assertIn("more than one docs marker on a line", found[0])

    def test_outside_examples(self) -> None:
        self.assert_one(
            "# docs:start a\nx\n# docs:end a\n",
            "belong in an SDK's examples directory",
            path="sdks/python/reactor_sdk/client.py",
        )

    def test_line_numbers(self) -> None:
        found = errors("x\ny\n# docs:start a\n")
        self.assertTrue(found[0].startswith(f"{EXAMPLE}:3:"), found)


if __name__ == "__main__":
    unittest.main()
