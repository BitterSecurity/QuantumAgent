import copy
import importlib.util
import json
from pathlib import Path
import tempfile
import sys
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("sdk_inventory", Path(__file__).with_name("sdk-inventory.py"))
inv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(inv)


def fixture():
    registry = "registry+https://user:secret@example.test/index"
    def package(ident, name, source=None, license="MIT"):
        return {"id": ident, "name": name, "version": "1.0.0", "source": source, "license": license}
    def edge(target, kind=None, condition=None, name=None):
        return {"pkg": target, "name": name or target, "dep_kinds": [{"kind": kind, "target": condition}]}
    packages = [package("root", "quantum-agent-sdk"), package("a", "a", registry),
                package("b", "b", registry, None), package("c", "c", registry),
                package("d", "d", registry), package("unused", "unused", registry)]
    nodes = [{"id": "root", "features": ["default"], "deps": [edge("a"), edge("b", "dev"), edge("c", "build", 'cfg(unix)')]},
             {"id": "a", "features": ["z", "a"], "deps": [edge("d"), edge("unused", "dev")]},
             *[{"id": n, "features": [], "deps": []} for n in ("b", "c", "d", "unused")]]
    metadata = {"packages": packages, "resolve": {"nodes": nodes}, "workspace_members": ["root"]}
    lock = {"package": [{"name": p["name"], "version": p["version"], **({"source": p["source"], "checksum": "a" * 64} if p["source"] else {})} for p in packages]}
    return metadata, lock


class InventoryTests(unittest.TestCase):
    def report(self, kinds=("normal", "build")):
        metadata, lock = fixture()
        return inv.inventory(metadata, lock, {"id": "default", "args": []}, kinds, "f" * 64)

    def test_closure_kinds_features_and_sanitization(self):
        result = self.report()
        packages = {p["name"]: p for p in result["packages"]}
        self.assertEqual(set(packages), {"quantum-agent-sdk", "a", "c", "d"})
        self.assertEqual(packages["a"]["relationship"], "direct")
        self.assertEqual(packages["d"]["relationship"], "transitive")
        self.assertEqual(packages["a"]["features"], ["a", "z"])
        self.assertEqual(packages["a"]["checksum"], "a" * 64)
        self.assertIn('cfg(unix)', inv.markdown(result))
        self.assertNotIn("secret", json.dumps(result))
        self.assertNotIn("example.test", inv.markdown(result))

    def test_root_dev_only_and_missing_license(self):
        result = self.report(("normal", "dev"))
        packages = {p["name"]: p for p in result["packages"]}
        self.assertEqual(set(packages), {"quantum-agent-sdk", "a", "b", "d"})
        self.assertIsNone(packages["b"]["license_expression"])
        self.assertIn("—", inv.markdown(result))

    def test_direct_and_transitive_dependency_classified_direct(self):
        metadata, lock = fixture()
        metadata["resolve"]["nodes"][1]["deps"].append({"pkg": "c", "name": "c", "dep_kinds": [{"kind": None, "target": None}]})
        result = inv.inventory(metadata, lock, {"id": "default", "args": []}, ("normal", "build"), "f" * 64)
        self.assertEqual(next(p for p in result["packages"] if p["name"] == "c")["relationship"], "direct")

    def test_incomplete_graph_or_lock_fails(self):
        metadata, lock = fixture()
        metadata["resolve"]["nodes"] = metadata["resolve"]["nodes"][:-2]
        with self.assertRaisesRegex(ValueError, "missing"):
            inv.inventory(metadata, lock, {}, ("normal",), "")
        metadata, lock = fixture()
        lock["package"] = lock["package"][:1]
        with self.assertRaisesRegex(ValueError, "lockfile"):
            inv.inventory(metadata, lock, {}, ("normal",), "")

    def test_ambiguous_redacted_sources_fail_closed(self):
        metadata, lock = fixture()
        clone = dict(metadata["packages"][1], id="second", source="registry+https://other.test")
        metadata["packages"].append(clone)
        metadata["resolve"]["nodes"].append({"id": "second", "features": [], "deps": []})
        metadata["resolve"]["nodes"][0]["deps"].append({"pkg": "second", "name": "second", "dep_kinds": [{"kind": None, "target": None}]})
        lock["package"].append({"name": "a", "version": "1.0.0", "source": clone["source"], "checksum": "b" * 64})
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            inv.inventory(metadata, lock, {}, ("normal",), "")

    def test_invalid_checksum_fails(self):
        metadata, lock = fixture()
        lock["package"][1]["checksum"] = "bad"
        with self.assertRaisesRegex(ValueError, "checksum"):
            inv.inventory(metadata, lock, {}, ("normal",), "")

    def test_selected_tree_limits_workspace_metadata_and_unions_features(self):
        metadata, lock = fixture()
        tree = inv.parse_tree(
            "0quantum-agent-sdk v1.0.0 (/private/path) ||\n"
            "1a v1.0.0 |first|\n"
            "2d v1.0.0 ||\n"
            "1a v1.0.0 |second|\n"
            "2d v1.0.0 ||\n", metadata)
        result = inv.inventory(metadata, lock, {"id": "no-default"}, ("normal",), "f" * 64, tree)
        packages = {p["name"]: p for p in result["packages"]}
        self.assertEqual(set(packages), {"quantum-agent-sdk", "a", "d"})
        self.assertEqual(packages["quantum-agent-sdk"]["features"], [])
        self.assertEqual(packages["a"]["features"], ["first", "second"])
        self.assertNotIn("/private/path", json.dumps(result))

    def test_tree_rejects_incomplete_or_ambiguous_resolution(self):
        metadata, lock = fixture()
        with self.assertRaisesRegex(ValueError, "depth"):
            inv.parse_tree("0quantum-agent-sdk v1.0.0 ||\n2a v1.0.0 ||", metadata)
        metadata["packages"].append(dict(metadata["packages"][1], id="another"))
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            inv.parse_tree("0a v1.0.0 ||", metadata)
        metadata, lock = fixture()
        tree = inv.parse_tree("0quantum-agent-sdk v1.0.0 ||\n1d v1.0.0 ||", metadata)
        with self.assertRaisesRegex(ValueError, "disagree"):
            inv.inventory(metadata, lock, {}, ("normal",), "", tree)


    def test_cyclonedx_graph_identity_and_privacy(self):
        metadata, lock = fixture()
        metadata["packages"][1]["source"] = "registry+https://github.com/rust-lang/crates.io-index"
        lock["package"][1]["source"] = metadata["packages"][1]["source"]
        result = inv.inventory(metadata, lock, {"id": "default", "args": []}, ("normal", "build"), "f" * 64)
        bom = inv.cyclonedx(result, metadata)
        self.assertEqual(bom, inv.cyclonedx(result, metadata))
        self.assertEqual((bom["bomFormat"], bom["specVersion"]), ("CycloneDX", "1.6"))
        root = bom["metadata"]["component"]
        components = {p["name"]: p for p in [root, *bom["components"]]}
        self.assertEqual(root["name"], "quantum-agent-sdk")
        self.assertEqual(components["a"]["purl"], "pkg:cargo/a@1.0.0")
        self.assertNotIn("purl", components["c"])
        self.assertNotIn("hashes", root)
        self.assertEqual(components["a"]["hashes"], [{"alg": "SHA-256", "content": "a" * 64}])
        self.assertEqual(components["a"]["licenses"], [{"license": {"name": "MIT"}}])
        refs = {p["bom-ref"] for p in components.values()}
        self.assertEqual(len(refs), len(components))
        graph = {d["ref"]: set(d["dependsOn"]) for d in bom["dependencies"]}
        self.assertEqual(set(graph), refs)
        self.assertEqual(graph[root["bom-ref"]], {components["a"]["bom-ref"], components["c"]["bom-ref"]})
        self.assertEqual(graph[components["a"]["bom-ref"]], {components["d"]["bom-ref"]})
        self.assertEqual(graph[components["d"]["bom-ref"]], set())
        self.assertNotIn("secret", json.dumps(bom))
        self.assertNotIn("example.test", json.dumps(bom))

    def test_cyclonedx_unknown_and_ambiguous_metadata(self):
        metadata, lock = fixture()
        result = inv.inventory(metadata, lock, {"id": "dev"}, ("normal", "dev"), "f" * 64)
        metadata["packages"].append(dict(metadata["packages"][1], id="other",
                                         source="registry+https://github.com/rust-lang/crates.io-index"))
        components = {p["name"]: p for p in inv.cyclonedx(result, metadata)["components"]}
        self.assertNotIn("purl", components["a"])
        self.assertNotIn("licenses", components["b"])

    def test_comparison_tracks_multiple_versions_and_drift(self):
        baseline = self.report()
        current = copy.deepcopy(baseline)
        a = next(p for p in current["packages"] if p["name"] == "a")
        a["checksum"] = "b" * 64
        a["features"] = ["new"]
        c = next(p for p in current["packages"] if p["name"] == "c")
        c["source"] = "git"
        c["id"] = "c@1.0.0 (git)"
        d = next(p for p in current["packages"] if p["name"] == "d")
        current["packages"].append(dict(d, version="2.0.0", id="d@2.0.0 (registry)"))
        current["packages"] = [p for p in current["packages"] if p["name"] != "quantum-agent-sdk"] + [
            p for p in current["packages"] if p["name"] == "quantum-agent-sdk"]
        comparison = inv.compare(baseline, current)
        self.assertEqual(comparison["counts"], {"added": 1, "removed": 0, "version": 1,
                                                 "source": 1, "checksum": 1, "features": 1})
        self.assertEqual(comparison["changes"]["version"][0]["before"], ["1.0.0"])
        self.assertEqual(comparison["changes"]["version"][0]["after"], ["1.0.0", "2.0.0"])
        self.assertEqual(comparison, inv.compare(baseline, current))
        current["comparison"] = comparison
        self.assertIn("Baseline comparison", inv.markdown(current))
        self.assertNotIn("example.test", json.dumps(comparison))

    def test_baseline_validation_rejects_incompatible_and_malformed(self):
        current = self.report()
        for mutate in (
            lambda b: b.update(schema_version=2),
            lambda b: b["case"].update(id="other"),
            lambda b: b["selection"].update(kinds=["dev"]),
            lambda b: b["packages"].append(copy.deepcopy(b["packages"][0])),
            lambda b: b["packages"][0].update(checksum="bad"),
            lambda b: b["edges"][0].update(to="missing"),
            lambda b: b.update(edges=[]),
            lambda b: b["packages"][0].update(features=["https://secret.test"]),
        ):
            baseline = copy.deepcopy(current)
            mutate(baseline)
            with self.subTest(baseline=baseline), self.assertRaises(ValueError):
                inv.compare(baseline, current)

    def test_baseline_output_aliases_are_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            baseline = Path(tmp) / "baseline.json"
            baseline.write_text("{}")
            alias = Path(tmp) / "alias"
            alias.hardlink_to(baseline)
            with self.assertRaisesRegex(ValueError, "overwrite"):
                inv.validate_outputs((alias,), baseline)
            with self.assertRaisesRegex(ValueError, "overwrite"):
                inv.validate_outputs((baseline,), baseline)
            self.assertEqual(baseline.read_text(), "{}")

    def test_main_comparison_exit_status_and_output(self):
        baseline = self.report()
        current = copy.deepcopy(baseline)
        next(p for p in current["packages"] if p["name"] == "a")["features"] = ["changed"]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            baseline_path, output = tmp / "baseline.json", tmp / "current.json"
            baseline_path.write_text(json.dumps(baseline))
            definition = tmp / "matrix.json"
            definition.write_text(json.dumps({"cases": [baseline["case"]]}))
            manifest = tmp / "Cargo.toml"
            manifest.write_text('[package]\nname = "quantum-agent-sdk"\n')
            root = tmp / "root"
            root.mkdir()
            (root / "Cargo.lock").write_text("")
            fake_process = type("Process", (), {"returncode": 0, "stdout": "{}"})()
            with patch.object(inv, "ROOT", root), patch.object(inv.matrix, "DEFINITION", definition), \
                 patch.object(inv.matrix, "MANIFEST", manifest), patch.object(inv.matrix, "drift", return_value=[]), \
                 patch.object(inv.matrix, "case_key", return_value=[]), \
                 patch.object(inv.subprocess, "run", return_value=fake_process), \
                 patch.object(inv, "parse_tree", return_value=None), \
                 patch.object(inv, "inventory", return_value=current), \
                 patch.object(sys, "argv", ["sdk-inventory", "--baseline", str(baseline_path), "--json", str(output)]), \
                 patch("builtins.print"):
                self.assertEqual(inv.main(), 1)
                self.assertEqual(json.loads(output.read_text())["comparison"]["counts"]["features"], 1)
                current["packages"] = copy.deepcopy(baseline["packages"])
                self.assertEqual(inv.main(), 0)
                baseline_path.write_text('{"schema_version": 2}')
                with self.assertRaises(SystemExit) as error:
                    inv.main()
                self.assertEqual(error.exception.code, 2)

    def test_output_collisions_and_input_protection(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "output"
            alias = Path(tmp) / "alias"
            with self.assertRaisesRegex(ValueError, "collide"):
                inv.validate_outputs((path, Path(tmp) / "." / "output"))
            path.write_text("original")
            alias.hardlink_to(path)
            with self.assertRaisesRegex(ValueError, "collide"):
                inv.validate_outputs((path, alias))
            alias.unlink()
            alias.symlink_to(inv.ROOT / "Cargo.lock")
            with self.assertRaisesRegex(ValueError, "overwrite"):
                inv.validate_outputs((alias,))
            alias.unlink()
            alias.hardlink_to(path)
            with patch.object(inv.matrix, "MANIFEST", path):
                with self.assertRaisesRegex(ValueError, "overwrite"):
                    inv.validate_outputs((alias,))
            self.assertEqual(path.read_text(), "original")
            inv.validate_outputs((path, None))


if __name__ == "__main__":
    unittest.main()
