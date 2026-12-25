#!/usr/bin/env python3
"""Regression tests for the check gates. All input is synthetic."""
import datetime
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import audit_gate  # noqa: E402
import coverage_gate  # noqa: E402
import release_notes  # noqa: E402

TODAY = datetime.date(2026, 1, 10)


class Coverage(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "src").mkdir()

    def source(self, name="lib.rs", text="pub fn a() {}\n"):
        (self.root / "src" / name).write_text(text)

    def check(self, covered, count, files=("src/lib.rs",), floor=80):
        report = {"data": [{
            "files": [{"filename": str(self.root / f)} for f in files],
            "totals": {"lines": {"count": count, "covered": covered}},
        }]}
        return coverage_gate.problems(report, {"lines": floor}, self.root)

    def test_below_floor_fails(self):
        self.source()
        self.assertIn("below", self.check(799, 1000)[0])

    def test_exact_floor_passes(self):
        self.source()
        self.assertEqual(self.check(800, 1000), [])

    def test_code_without_tests_fails(self):
        self.source()
        self.assertIn("below", self.check(0, 1000)[0])

    def test_empty_denominator_fails(self):
        self.source()
        self.assertIn("no lines", self.check(0, 0)[0])

    def test_uninstrumented_source_fails(self):
        self.source()
        self.source("hidden.rs", "pub(crate) async fn b() {}\n")
        self.assertIn("src/hidden.rs", self.check(1000, 1000)[0])

    def test_source_without_functions_is_not_required(self):
        self.source()
        self.source("types.rs", "pub struct A;\n")
        self.assertEqual(self.check(1000, 1000), [])

    def test_test_only_module_is_not_required(self):
        self.source(text='pub fn a() {}\n#[cfg(test)]\n#[path = "a_tests.rs"]\nmod tests;\n')
        self.source("a_tests.rs", "fn b() {}\n")
        self.assertEqual(self.check(1000, 1000), [])

    def test_name_alone_does_not_make_a_test_module(self):
        self.source(text='pub fn a() {}\n#[path = "a_tests.rs"]\nmod tests;\n')
        self.source("a_tests.rs", "fn b() {}\n")
        self.assertIn("src/a_tests.rs", self.check(1000, 1000)[0])

    def test_missing_report_fails(self):
        result = subprocess.run(
            [sys.executable, HERE / "coverage_gate.py", self.root / "none.json"],
            capture_output=True, check=False,
        )
        self.assertNotEqual(result.returncode, 0)


class Audit(unittest.TestCase):
    def report(self, *ids):
        return {
            "database": {"advisory-count": 5},
            "lockfile": {"dependency-count": 3},
            "vulnerabilities": {"list": [
                {"advisory": {"id": i, "title": "t"},
                 "package": {"name": "p", "version": "1.0.0"}} for i in ids
            ]},
        }

    def exception(self, **changes):
        return {"id": "RUSTSEC-1", "package": "p", "finding": "f", "scope": "s",
                "rationale": "r", "mitigation": "m", "owner": "o",
                "expires": datetime.date(2026, 1, 10), **changes}

    def test_clean_report_passes(self):
        self.assertEqual(audit_gate.problems(self.report(), [], TODAY), [])

    def test_unknown_vulnerability_fails(self):
        self.assertIn("RUSTSEC-1", audit_gate.problems(self.report("RUSTSEC-1"), [], TODAY)[0])

    def test_exception_passes_through_its_expiry_date(self):
        self.assertEqual(
            audit_gate.problems(self.report("RUSTSEC-1"), [self.exception()], TODAY), [])

    def test_expired_exception_fails(self):
        old = self.exception(expires=datetime.date(2026, 1, 9))
        self.assertIn("expired", audit_gate.problems(self.report("RUSTSEC-1"), [old], TODAY)[0])

    def test_exception_is_for_one_package(self):
        other = self.exception(package="q")
        self.assertTrue(audit_gate.problems(self.report("RUSTSEC-1"), [other], TODAY))

    def test_unused_exception_fails(self):
        self.assertIn(
            "not needed", audit_gate.problems(self.report(), [self.exception()], TODAY)[0])

    def test_incomplete_exception_fails(self):
        self.assertIn("owner", audit_gate.problems(
            self.report("RUSTSEC-1"), [self.exception(owner="")], TODAY)[0])

    def test_empty_inventory_fails(self):
        empty = self.report()
        empty["lockfile"]["dependency-count"] = 0
        self.assertTrue(audit_gate.problems(empty, [], TODAY))

    def test_missing_scanner_fails(self):
        with tempfile.TemporaryDirectory() as empty:
            result = subprocess.run(
                [sys.executable, HERE / "audit_gate.py"], capture_output=True, text=True,
                env={**os.environ, "PATH": empty}, check=False,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cargo-audit", result.stderr)


class Release(unittest.TestCase):
    CARGO = '[package]\nname = "x"\nversion = "1.2.3"\n'
    LOG = "# Changelog\n\n## Unreleased\n\n## 1.2.3 - 2026-01-10\n\n- A fix.\n\n## 1.2.2\n\n- Old.\n"

    def test_notes_are_the_section_of_the_tag(self):
        self.assertEqual(release_notes.notes("v1.2.3", self.CARGO, self.LOG), "- A fix.\n")

    def test_tag_must_match_the_package_version(self):
        with self.assertRaises(ValueError):
            release_notes.notes("v1.2.4", self.CARGO, self.LOG)

    def test_missing_section_fails(self):
        with self.assertRaises(ValueError):
            release_notes.notes("v1.2.3", self.CARGO, "# Changelog\n\n## Unreleased\n\n- A.\n")

    def test_empty_section_fails(self):
        with self.assertRaises(ValueError):
            release_notes.notes("v1.2.3", self.CARGO, "## 1.2.3\n\n## 1.2.2\n\n- Old.\n")


if __name__ == "__main__":
    unittest.main()
