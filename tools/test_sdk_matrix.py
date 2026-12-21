import copy
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("sdk_matrix", Path(__file__).with_name("sdk-matrix.py"))
matrix = importlib.util.module_from_spec(spec)
spec.loader.exec_module(matrix)


class MatrixTests(unittest.TestCase):
    def setUp(self):
        self.definition = json.loads(matrix.DEFINITION.read_text())
        with matrix.MANIFEST.open("rb") as source:
            self.manifest = tomllib.load(source)

    def test_selected_and_failed_cases_are_distinct_from_untested(self):
        with patch.object(matrix.subprocess, "run", return_value=subprocess.CompletedProcess([], 1)) as cargo:
            result = matrix.run(self.definition, self.manifest, "blocking")
        self.assertEqual([c["status"] for c in result["cases"]], ["untested", "untested", "fail", "untested", "untested"])
        self.assertEqual(cargo.call_count, 1)
        self.assertIn("| blocking | fail |", matrix.markdown(result))
        self.assertIn("--offline", cargo.call_args.args[0])
        self.assertIn("--locked", cargo.call_args.args[0])

    def test_drift_prevents_misleading_passes(self):
        manifest = copy.deepcopy(self.manifest)
        manifest["features"]["default"] = []
        with patch.object(matrix.subprocess, "run") as cargo:
            result = matrix.run(self.definition, manifest)
        self.assertTrue(result["drift"])
        self.assertTrue(all(c["status"] == "untested" for c in result["cases"]))
        cargo.assert_not_called()

    def test_missing_feature_combination_is_drift(self):
        definition = copy.deepcopy(self.definition)
        definition["cases"].pop()
        self.assertTrue(matrix.drift(definition, self.manifest))

    def test_list_and_unknown_case(self):
        result = matrix.run(self.definition, self.manifest, execute=False)
        self.assertTrue(all(c["status"] == "untested" for c in result["cases"]))
        with self.assertRaises(ValueError):
            matrix.run(self.definition, self.manifest, "not-a-case")

    def baseline(self):
        result = matrix.run(self.definition, self.manifest, execute=False)
        result.update(sdk_version="1.0.0", cargo_lock_sha256="a" * 64,
                      toolchain={"channel": "stable"}, features=copy.deepcopy(self.manifest["features"]))
        for case in result["cases"]:
            case["status"] = "pass"
        return result

    def test_comparison_distinguishes_fail_untested_removed_and_renamed(self):
        baseline = self.baseline()
        current = copy.deepcopy(baseline)
        current["cases"][0]["status"] = "fail"
        current["cases"][1]["status"] = "untested"
        current["cases"][2]["id"] = "renamed"
        current["cases"].pop(3)
        current["features"]["default"] = []
        current["sdk_version"] = "2.0.0"
        comparison = matrix.compare(baseline, current)
        self.assertEqual([c["status"] for c in comparison["lost_passing_coverage"]],
                         ["fail", "untested", "removed"])
        self.assertEqual(comparison["feature_changes"][0]["feature"], "default")
        self.assertEqual(comparison["provenance_changes"]["sdk_version"]["baseline"], "1.0.0")

    def test_partial_and_legacy_baselines_are_honest(self):
        baseline = self.baseline()
        del baseline["features"]
        baseline["cases"][0]["status"] = "untested"
        baseline["cases"][1]["status"] = "fail"
        current = self.baseline()
        current["cases"][0]["status"] = "fail"
        current["cases"][1]["status"] = "untested"
        comparison = matrix.compare(baseline, current)
        self.assertFalse(comparison["feature_definitions_compared"])
        self.assertEqual(comparison["baseline_status_counts"], {"pass": 3, "fail": 1, "untested": 1})
        self.assertEqual(comparison["lost_passing_coverage"], [])

    def test_rejects_malformed_and_misleading_baselines(self):
        for mutation in (
            lambda b: b.update(schema_version=True),
            lambda b: b.update(drift=["broken"]),
            lambda b: b.update(features=None),
            lambda b: b["cases"].pop(),
            lambda b: b["cases"][1].update(id=b["cases"][0]["id"]),
            lambda b: b["cases"][1].update(args=[]),
            lambda b: b["cases"][0].update(status="success"),
            lambda b: b["cases"][0].update(command=["true"]),
            lambda b: b.update(cargo_lock_sha256="invalid"),
        ):
            baseline = self.baseline()
            mutation(baseline)
            with self.subTest(baseline=baseline):
                with self.assertRaises(ValueError):
                    matrix.validate_baseline(baseline)
        with self.assertRaises(ValueError):
            json.loads('{"cases": [], "cases": []}', object_pairs_hook=matrix.unique_object)

    def test_feature_additions_and_removals(self):
        baseline = self.baseline()
        current = self.baseline()
        del current["features"]["rustls"]
        current["features"]["new"] = []
        comparison = matrix.compare(baseline, current)
        self.assertEqual(comparison["feature_changes"],
                         [{"feature": "new", "change": "added"},
                          {"feature": "rustls", "change": "removed"}])

    def test_cli_comparison_and_baseline_overwrite_guard(self):
        with tempfile.TemporaryDirectory() as directory:
            baseline = Path(directory) / "baseline.json"
            output = Path(directory) / "current.json"
            baseline.write_text(json.dumps(self.baseline()))
            with patch.object(sys, "argv", ["sdk-matrix.py", "--list", "--baseline", str(baseline), "--json", str(output)]):
                self.assertEqual(matrix.main(), 1)
            result = json.loads(output.read_text())
            self.assertEqual([case["status"] for case in result["comparison"]["lost_passing_coverage"]],
                             ["untested"] * len(self.definition["cases"]))
            with patch.object(sys, "argv", ["sdk-matrix.py", "--list", "--baseline", str(baseline), "--json", str(baseline)]):
                with self.assertRaises(SystemExit) as error:
                    matrix.main()
                self.assertEqual(error.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
