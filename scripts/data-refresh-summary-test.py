# /// script
# requires-python = ">=3.11"
# ///
"""Fixture tests for data-refresh-summary.py. Run: `uv run scripts/data-refresh-summary-test.py`."""

import importlib.util
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "summary", Path(__file__).resolve().parent / "data-refresh-summary.py"
)
summary = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(summary)


class DiffTest(unittest.TestCase):
    def test_headerless(self):
        old = "AA,AAL\nBB,BBL\nCC,CCL\n"
        # BB moved and quoted (unchanged), CC changed, AA removed, DD added
        new = '"BB","BBL"\nCC,XXX\nDD,DDL\n'
        self.assertEqual(summary.diff("f", old, new, False), (3, 0, 1, 1, 1))

    def test_headed(self):
        old = '"id","name"\n1,"a"\n2,"b"\n3,"c"\n'
        # 2 quoting-only and moved, 3 changed, 1 removed, 4 and 5 added
        new = 'id,name\n3,"z"\n2,b\n4,d\n5,e\n'
        self.assertEqual(summary.diff("f", old, new, True), (4, 1, 2, 1, 1))

    def test_headed_column_reorder_is_unchanged(self):
        old = "id,name\n1,a\n"
        new = "name,id\na,1\n"
        self.assertEqual(summary.diff("f", old, new, True), (1, 0, 0, 0, 0))

    def test_new_file(self):
        self.assertEqual(summary.diff("f", None, "id,x\n1,a\n2,b\n", True), (2, 2, 2, 0, 0))

    def test_duplicate_key(self):
        with self.assertRaisesRegex(summary.SummaryError, "duplicate key 'AA'"):
            summary.diff("f", "", "AA,1\nAA,2\n", False)

    def test_missing_key_column(self):
        with self.assertRaisesRegex(summary.SummaryError, "no `id` column"):
            summary.diff("f", None, "ident,x\n1,a\n", True)
        with self.assertRaisesRegex(summary.SummaryError, "missing key column"):
            summary.diff("f", None, "AA,1\n,2\n", False)

    def test_render(self):
        title, body = summary.render(
            [("a.csv", (10, 0, 0, 0, 0)), ("b.csv", (86517, 34, 41, 7, 118))], "12"
        )
        self.assertEqual(title, f"{summary.SUBJECT} (+41 −7 ~118)")
        self.assertIn("(run #12)", body)
        self.assertIn("| a.csv | 10 | 0 | 0 | 0 |", body)
        self.assertIn("| b.csv | 86517 (+34) | 41 | 7 | 118 |", body)


if __name__ == "__main__":
    unittest.main()
