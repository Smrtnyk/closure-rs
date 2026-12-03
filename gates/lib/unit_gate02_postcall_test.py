#!/usr/bin/env python3
"""Unit tests for the stale-entry checks of the gate 0.2 post-call audit (gates/lib/unit_gate02.py,
post_call_audit): corpus/unit/postcall/ entries and corpus/unit/rust_unit_tests/ lines that name a
test method or class the recording no longer has. Runs post_call_audit on a small fixture corpus
with a fake static scan.

  python3 gates/lib/unit_gate02_postcall_test.py
"""

import gzip
import json
import os
import sys
import tempfile
import types
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import unit_gate02 as G  # noqa: E402

FLAGGED = {"x.A": {"testFlagged": {}}}  # the fake scan flags one method of A and none of B


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def write_records(rec_dir, cls, methods):
    os.makedirs(rec_dir, exist_ok=True)
    with gzip.open(os.path.join(rec_dir, f"{cls}.jsonl.gz"), "wt", encoding="utf-8") as f:
        for m in methods:
            f.write(json.dumps({"class": f"x.{cls}", "method": m, "call": 0}) + "\n")


def postcall(cls, methods):
    return json.dumps({"v": 1, "class": f"x.{cls}", "methods": methods})


RUT_A = {"method": "testFlagged", "status": "rust_unit_test", "category": "jstype",
         "reason": "asserts JSType objects of the output AST", "fragment": "corpus/unit/rust_unit_tests/A.md"}


class StalePostcallTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = self.tmp.name
        self.saved = {k: getattr(G, k) for k in ("ROOT", "REC", "DESC", "POSTCALL", "RUST_FRAG", "TEST_CLASSES")}
        G.ROOT = root
        G.REC = f"{root}/corpus/unit/records"
        G.DESC = f"{root}/corpus/unit/descriptors"
        G.POSTCALL = f"{root}/corpus/unit/postcall"
        G.RUST_FRAG = f"{root}/corpus/unit/rust_unit_tests"
        G.TEST_CLASSES = f"{root}/all_test_classes.txt"
        self.saved_scan = sys.modules.get("unit_postassert_scan")
        sys.modules["unit_postassert_scan"] = types.SimpleNamespace(
            scan=lambda rec: FLAGGED, self_test=lambda flagged: None, RECFILE={"x.A": "A"})
        write_records(G.REC, "A", ["testFlagged"])
        write_records(G.REC, "B", ["testNow", "testParam[0]"])
        write(G.TEST_CLASSES, "x.A\nx.B\nx.C\n")
        write(f"{G.POSTCALL}/A.json", postcall("A", [RUT_A]))
        write(f"{G.RUST_FRAG}/A.md", "## A\n\n- A#testFlagged: checks the JSType of the output\n")
        write(f"{G.RUST_FRAG}/_non_harness.md", "## Non-harness\n\n- x.C: a class without records\n")

    def tearDown(self):
        for k, v in self.saved.items():
            setattr(G, k, v)
        if self.saved_scan is None:
            sys.modules.pop("unit_postassert_scan", None)
        else:
            sys.modules["unit_postassert_scan"] = self.saved_scan
        self.tmp.cleanup()

    def errors(self):
        pca, _, _, _ = G.post_call_audit({}, {}, {})
        self.assertEqual(pca["schemaErrorCount"], len(pca["schemaErrors"]))
        return pca["schemaErrors"]

    def test_clean_fixture_has_no_errors(self):
        self.assertEqual(self.errors(), [])

    def test_stale_entry_in_a_class_without_flagged_methods(self):
        # B has no flagged method and no unclassified post state: its file used to be loaded only after
        # the extra-entry check, so an entry for a method upstream renamed passed unnoticed.
        write(f"{G.POSTCALL}/B.json", postcall("B", [{"method": "testRenamed_knownBug", "status": "captured",
                                                      "via": ["outcome"]}]))
        errs = self.errors()
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("B: entry x.B#testRenamed_knownBug is stale: the method has no record in B.jsonl.gz", errs[0])

    def test_recorded_but_unflagged_entry(self):
        write(f"{G.POSTCALL}/B.json", postcall("B", [{"method": "testNow", "status": "captured", "via": ["outcome"]},
                                                     {"method": "testParam", "status": "captured", "via": ["outcome"]}]))
        errs = self.errors()
        self.assertEqual(errs, [
            "B: entry x.B#testNow names a method that is neither flagged by the scan nor has unclassified post state",
            "B: entry x.B#testParam names a method that is neither flagged by the scan nor has unclassified post state"])

    def test_stale_entry_next_to_a_flagged_method(self):
        write(f"{G.POSTCALL}/A.json", postcall("A", [RUT_A, {"method": "testGone", "status": "captured",
                                                             "via": ["outcome"]}]))
        errs = self.errors()
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("A: entry x.A#testGone is stale", errs[0])

    def test_stale_fragment_method_line(self):
        # The postcall entry of testOld was dropped, its fragment line stayed.
        write(f"{G.RUST_FRAG}/A.md", "## A\n\n- A#testFlagged: checks the JSType\n- A#testOld: checks a Node prop\n")
        errs = self.errors()
        self.assertEqual(len(errs), 1, errs)
        self.assertIn("corpus/unit/rust_unit_tests/A.md:4: stale line '- A#testOld'", errs[0])

    def test_stale_fragment_class_line_and_file(self):
        write(f"{G.RUST_FRAG}/_non_harness.md", "## Non-harness\n\n- x.C: kept\n- x.Removed: deleted upstream\n")
        write(f"{G.RUST_FRAG}/Gone.md", "## Gone\n\nExplanatory text only.\n")
        errs = self.errors()
        self.assertEqual(len(errs), 2, errs)
        self.assertIn("corpus/unit/rust_unit_tests/Gone.md: stale fragment: no record file Gone.jsonl.gz", errs[0])
        self.assertIn("corpus/unit/rust_unit_tests/_non_harness.md:4: stale line '- x.Removed'", errs[1])


if __name__ == "__main__":
    unittest.main()
