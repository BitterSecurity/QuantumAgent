#!/usr/bin/env python3
"""Report the locked, offline Cargo metadata graph reachable from the SDK."""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib
from urllib.parse import quote

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("sdk_matrix", ROOT / "tools/sdk-matrix.py")
matrix = importlib.util.module_from_spec(spec)
spec.loader.exec_module(matrix)
KINDS = {"normal", "build", "dev"}


def source_kind(source):
    if source is None:
        return "path"
    if not isinstance(source, str):
        raise ValueError("invalid package source")
    for prefix in ("registry+", "sparse+", "git+"):
        if source.startswith(prefix):
            return "registry" if prefix != "git+" else "git"
    raise ValueError("unsupported package source")


def parse_tree(text, metadata):
    """Extract the selected Cargo tree without publishing path-bearing tree lines."""
    identities = {}
    for package in metadata["packages"]:
        key = (package["name"], package["version"])
        identities.setdefault(key, []).append(package["id"])
    stack, pairs, features, root = [], set(), {}, None
    for line in text.splitlines():
        match = re.fullmatch(r"(\d+)([^ ]+) v([^ ]+)(?: .*?)? \|([^|]*)\|", line)
        if not match:
            raise ValueError("unexpected cargo tree output")
        depth, name, version, flags = match.groups()
        depth = int(depth)
        choices = identities.get((name, version), [])
        if len(choices) != 1:
            raise ValueError("cargo tree package missing or ambiguous in metadata")
        ident = choices[0]
        if depth > len(stack):
            raise ValueError("invalid cargo tree depth")
        stack = stack[:depth]
        if depth:
            pairs.add((stack[-1], ident))
        elif root is not None:
            raise ValueError("multiple cargo tree roots")
        else:
            root = ident
        stack.append(ident)
        features.setdefault(ident, set()).update(filter(None, flags.split(",")))
    if root is None:
        raise ValueError("empty cargo tree")
    return root, pairs, {key: sorted(value) for key, value in features.items()}


def inventory(metadata, lock, case, kinds, digest, tree=None):
    if not kinds or not set(kinds) <= KINDS:
        raise ValueError("invalid dependency kinds")
    packages = metadata["packages"]
    nodes = metadata["resolve"]["nodes"]
    by_id = {p["id"]: p for p in packages}
    graph = {n["id"]: n for n in nodes}
    if len(by_id) != len(packages) or len(graph) != len(nodes):
        raise ValueError("duplicate Cargo package or node ID")
    roots = [p for p in packages if p["name"] == "quantum-agent-sdk" and p["id"] in metadata["workspace_members"]]
    if len(roots) != 1:
        raise ValueError("expected exactly one workspace SDK root")
    root = roots[0]["id"]
    if tree is not None and tree[0] != root:
        raise ValueError("cargo tree root does not match SDK metadata")
    locked = {}
    for p in lock["package"]:
        key = (p["name"], p["version"], p.get("source"))
        if key in locked:
            raise ValueError("duplicate lockfile package")
        locked[key] = p.get("checksum")
    reachable, direct, edges = {root}, set(), []
    pending = [root]
    while pending:
        parent = pending.pop()
        if parent not in graph or parent not in by_id:
            raise ValueError("missing resolved package or node")
        for dep in graph[parent]["deps"]:
            target = dep["pkg"]
            if tree is not None and (parent, target) not in tree[1]:
                continue
            if target not in by_id or target not in graph:
                raise ValueError("resolved dependency is missing its package or node")
            selected = []
            for item in dep["dep_kinds"]:
                kind = item["kind"] or "normal"
                if kind not in KINDS:
                    raise ValueError("unknown dependency kind")
                # Cargo does not propagate a dependency's own dev dependencies.
                if kind in kinds and (kind != "dev" or parent == root):
                    selected.append({"kind": kind, "target": item["target"]})
            if not selected:
                continue
            selected.sort(key=lambda x: (x["kind"], x["target"] or ""))
            edges.append((parent, target, dep["name"], selected))
            if parent == root:
                direct.add(target)
            if target not in reachable:
                reachable.add(target)
                pending.append(target)
    if tree is not None and (reachable != set(tree[2]) or {(a, b) for a, b, _, _ in edges} != tree[1]):
        raise ValueError("cargo tree and metadata dependency graphs disagree")
    identities = {}
    public_ids = set()
    for ident in reachable:
        p = by_id[ident]
        key = (p["name"], p["version"], p.get("source"))
        if key not in locked:
            raise ValueError("resolved package missing from lockfile")
        checksum = locked[key]
        if checksum is not None and (not isinstance(checksum, str) or len(checksum) != 64 or any(c not in "0123456789abcdef" for c in checksum)):
            raise ValueError("invalid lockfile checksum")
        kind = source_kind(p.get("source"))
        # Do not expose local paths, registry URLs, git URLs, credentials, or fragments.
        public_id = f'{p["name"]}@{p["version"]} ({kind})'
        if public_id in public_ids:
            raise ValueError("ambiguous sanitized package identity")
        public_ids.add(public_id)
        identities[ident] = public_id
    records = []
    for ident in reachable:
        p = by_id[ident]
        license_expression = p.get("license")
        if license_expression is not None and not isinstance(license_expression, str):
            raise ValueError("invalid license metadata")
        records.append({"id": identities[ident], "name": p["name"], "version": p["version"],
                        "source": source_kind(p.get("source")),
                        "relationship": "root" if ident == root else "direct" if ident in direct else "transitive",
                        "features": tree[2][ident] if tree is not None else sorted(graph[ident]["features"]),
                        "license_expression": license_expression or None,
                        "checksum": locked[(p["name"], p["version"], p.get("source"))]})
    output_edges = [{"from": identities[a], "to": identities[b], "name": name, "kinds": selected}
                    for a, b, name, selected in edges]
    return {"schema_version": 1, "case": case, "cargo_lock_sha256": digest,
            "selection": {"kinds": sorted(kinds), "targets": "all resolved target conditions"},
            "resolution_note": "Cargo tree selects the SDK case across all targets; package features are the union across dependency contexts. Edge kinds and target conditions come from workspace metadata and may include additional conditions for a selected package pair. This is not a platform-specific build list.",
            "packages": sorted(records, key=lambda p: p["id"]),
            "edges": sorted(output_edges, key=lambda e: (e["from"], e["to"], e["name"]))}


def cyclonedx(result, metadata):
    """Convert the sanitized inventory into a deterministic CycloneDX BOM."""
    crates_io = {
        "registry+https://github.com/rust-lang/crates.io-index",
        "sparse+https://index.crates.io/",
    }
    registry_sources = {}
    for p in metadata["packages"]:
        source = p.get("source")
        if isinstance(source, str) and source.startswith(("registry+", "sparse+")):
            key = f'{p["name"]}@{p["version"]} (registry)'
            registry_sources.setdefault(key, set()).add(source)
    public_crates = {key for key, sources in registry_sources.items() if sources <= crates_io}
    refs = {p["id"]: "pkg-" + hashlib.sha256(p["id"].encode("utf-8")).hexdigest()
            for p in result["packages"]}

    def component(p):
        value = {"type": "library", "bom-ref": refs[p["id"]],
                 "name": p["name"], "version": p["version"]}
        if p["id"] in public_crates:
            value["purl"] = f'pkg:cargo/{quote(p["name"], safe="")}@{quote(p["version"], safe="")}'
        # Cargo's registry checksum identifies the downloaded crate archive,
        # not a built binary or the contents of a local path or git checkout.
        if p["source"] == "registry" and p["checksum"]:
            value["hashes"] = [{"alg": "SHA-256", "content": p["checksum"]}]
        if p["license_expression"]:
            # Cargo's metadata is not independently validated as SPDX here.
            value["licenses"] = [{"license": {"name": p["license_expression"]}}]
        return value

    root = next(p for p in result["packages"] if p["relationship"] == "root")
    dependencies = {ref: set() for ref in refs.values()}
    for edge in result["edges"]:
        dependencies[refs[edge["from"]]].add(refs[edge["to"]])
    return {
        "bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
        "metadata": {
            "component": component(root),
            "properties": [
                {"name": "cargo:lockfile:sha256", "value": result["cargo_lock_sha256"]},
                {"name": "cargo:inventory:case", "value": result["case"]["id"]},
                {"name": "cargo:inventory:kinds", "value": ",".join(result["selection"]["kinds"])},
                {"name": "cargo:inventory:scope", "value": result["resolution_note"]},
            ],
        },
        "components": [component(p) for p in result["packages"] if p is not root],
        "dependencies": [{"ref": ref, "dependsOn": sorted(dependencies[ref])}
                         for ref in sorted(dependencies)],
    }


def validate_baseline(value, current):
    """Validate untrusted inventory data before comparing or displaying it."""
    def fail():
        raise ValueError("malformed or incompatible baseline inventory")

    if not isinstance(value, dict) or type(value.get("schema_version")) is not int or value["schema_version"] != 1:
        fail()
    if value.get("case") != current["case"] or value.get("selection") != current["selection"]:
        fail()
    if not isinstance(value.get("cargo_lock_sha256"), str) or not re.fullmatch(r"[0-9a-f]{64}", value["cargo_lock_sha256"]):
        fail()
    if not isinstance(value.get("resolution_note"), str) or not isinstance(value.get("packages"), list) or not isinstance(value.get("edges"), list):
        fail()
    ids, relationships, root = set(), {}, None
    for p in value["packages"]:
        if not isinstance(p, dict):
            fail()
        name, version, source = p.get("name"), p.get("version"), p.get("source")
        if (not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9_-]+", name)
                or not isinstance(version, str) or not re.fullmatch(r"[A-Za-z0-9.+-]+", version)
                or source not in ("path", "registry", "git")):
            fail()
        ident = f"{name}@{version} ({source})"
        if p.get("id") != ident or ident in ids:
            fail()
        ids.add(ident)
        if p.get("relationship") not in ("root", "direct", "transitive"):
            fail()
        relationships[ident] = p["relationship"]
        if p["relationship"] == "root":
            if name != "quantum-agent-sdk" or root is not None:
                fail()
            root = ident
        features = p.get("features")
        if (not isinstance(features, list) or any(not isinstance(f, str) or not f or any(not (c.isalnum() or c in "_+.-") for c in f) for f in features)
                or len(features) != len(set(features))):
            fail()
        checksum = p.get("checksum")
        if checksum is not None and (not isinstance(checksum, str) or not re.fullmatch(r"[0-9a-f]{64}", checksum)):
            fail()
        if "checksum" not in p or "license_expression" not in p or (p["license_expression"] is not None and not isinstance(p["license_expression"], str)):
            fail()
    if root is None:
        fail()
    edges, graph = set(), {ident: set() for ident in ids}
    for edge in value["edges"]:
        if not isinstance(edge, dict) or edge.get("from") not in ids or edge.get("to") not in ids or not isinstance(edge.get("name"), str) or not edge["name"]:
            fail()
        key = (edge["from"], edge["to"], edge["name"])
        if key in edges:
            fail()
        edges.add(key)
        graph[edge["from"]].add(edge["to"])
        kinds = edge.get("kinds")
        if not isinstance(kinds, list) or not kinds:
            fail()
        seen = set()
        for kind in kinds:
            if (not isinstance(kind, dict) or kind.get("kind") not in current["selection"]["kinds"]
                    or "target" not in kind or (kind["target"] is not None and not isinstance(kind["target"], str))):
                fail()
            pair = (kind["kind"], kind["target"])
            if pair in seen:
                fail()
            seen.add(pair)
    reachable, pending = {root}, [root]
    while pending:
        parent = pending.pop()
        for target in graph[parent] - reachable:
            reachable.add(target)
            pending.append(target)
    if reachable != ids:
        fail()
    for ident in ids - {root}:
        if relationships[ident] != ("direct" if ident in graph[root] else "transitive"):
            fail()


def compare(baseline, current):
    """Compare version sets and per-version source, checksum and feature sets."""
    validate_baseline(baseline, current)
    def group(result):
        grouped = {}
        for p in result["packages"]:
            grouped.setdefault(p["name"], {}).setdefault(p["version"], {})[p["source"]] = p
        return grouped

    old, new = group(baseline), group(current)
    added, removed, versions, sources, checksums, features = [], [], [], [], [], []
    for name in sorted(old.keys() | new.keys()):
        before, after = old.get(name, {}), new.get(name, {})
        for version in sorted(after.keys() - before.keys()):
            added.append({"name": name, "version": version})
        for version in sorted(before.keys() - after.keys()):
            removed.append({"name": name, "version": version})
        if before and after and before.keys() != after.keys():
            versions.append({"name": name, "before": sorted(before), "after": sorted(after)})
        for version in sorted(before.keys() & after.keys()):
            a, b = before[version], after[version]
            identity = {"name": name, "version": version}
            if a.keys() != b.keys():
                sources.append({**identity, "before": sorted(a), "after": sorted(b)})
            for source in sorted(a.keys() & b.keys()):
                for field, changes in (("checksum", checksums), ("features", features)):
                    previous, updated = a[source][field], b[source][field]
                    if field == "features":
                        previous, updated = sorted(previous), sorted(updated)
                    if previous != updated:
                        changes.append({**identity, "source": source, "before": previous, "after": updated})
    changes = {"added": added, "removed": removed, "version": versions, "source": sources,
               "checksum": checksums, "features": features}
    return {"counts": {key: len(items) for key, items in changes.items()}, "changes": changes}


def validate_outputs(outputs, baseline=None):
    """Reject aliases and input clobbering before invoking Cargo or writing."""
    paths = [p for p in outputs if p is not None]
    resolved = [p.resolve() for p in paths]
    for i, path in enumerate(paths):
        if resolved[i] == ROOT or ROOT in resolved[i].parents:
            if resolved[i].exists():
                raise ValueError("output must not overwrite an existing repository file")
        for other in paths[:i]:
            if path.resolve() == other.resolve() or (
                    path.exists() and other.exists() and path.samefile(other)):
                raise ValueError("output paths collide")
        for input_path in (ROOT / "Cargo.lock", ROOT / "Cargo.toml", matrix.MANIFEST,
                           matrix.DEFINITION, Path(__file__), *((baseline,) if baseline else ())):
            if resolved[i] == input_path.resolve() or (
                    path.exists() and input_path.exists() and path.samefile(input_path)):
                raise ValueError("output must not overwrite an input file")


def markdown(result):
    def cell(value):
        return str(value).replace("|", "\\|").replace("\n", " ")
    lines = [f"# SDK dependency inventory: {cell(result['case']['id'])}", "",
             f"Lockfile SHA-256: `{result['cargo_lock_sha256']}`",
             f"Dependency kinds: {', '.join(result['selection']['kinds'])}. Targets: {result['selection']['targets']}.",
             "", result["resolution_note"], "",
             "License expressions are package metadata, not licensing conclusions. Missing metadata is shown as —.", "",
             "| Package | Relationship | Source | Resolved features | License expression | Lockfile checksum |",
             "| --- | --- | --- | --- | --- | --- |"]
    for p in result["packages"]:
        lines.append("| " + " | ".join(cell(v) for v in (p["id"], p["relationship"], p["source"], ", ".join(p["features"]) or "—", p["license_expression"] or "—", p["checksum"] or "—")) + " |")
    lines += ["", "## Resolved edges", "", "| From | To | Dependency name | Kind and target condition |", "| --- | --- | --- | --- |"]
    for edge in result["edges"]:
        kinds = ", ".join(k["kind"] + (f" ({k['target']})" if k["target"] else " (all targets)") for k in edge["kinds"])
        lines.append("| " + " | ".join(cell(v) for v in (edge["from"], edge["to"], edge["name"], kinds)) + " |")
    if "comparison" in result:
        comparison = result["comparison"]
        lines += ["", "## Baseline comparison", "",
                  "Counts overlap: version changes also produce added and removed versions. "
                  "Checksum and feature changes are compared only for matching name, version and source.",
                  "", "| Change | Count | Details |", "| --- | ---: | --- |"]
        for kind, items in comparison["changes"].items():
            details = "; ".join(json.dumps(item, ensure_ascii=False, sort_keys=True) for item in items) or "—"
            lines.append(f"| {kind} | {len(items)} | {cell(details)} |")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", default="default", help="case ID from tools/sdk-matrix.json")
    parser.add_argument("--kinds", default="normal,build", help="comma-separated normal,build,dev (dev applies only to SDK root)")
    parser.add_argument("--json", type=Path, help="write machine-readable inventory to this path")
    parser.add_argument("--cyclonedx", type=Path, help="write a CycloneDX 1.6 JSON BOM to this path")
    parser.add_argument("--baseline", type=Path, help="compare with a previous SDK inventory JSON; exit 1 on changes")
    args = parser.parse_args()
    try:
        validate_outputs((args.json, args.cyclonedx), args.baseline)
        kinds = args.kinds.split(",")
        if not kinds or len(kinds) != len(set(kinds)) or not set(kinds) <= KINDS:
            raise ValueError("--kinds must contain unique normal, build, or dev values")
        definition = json.loads(matrix.DEFINITION.read_text(), object_pairs_hook=matrix.unique_object)
        with matrix.MANIFEST.open("rb") as f:
            manifest = tomllib.load(f)
        errors = matrix.drift(definition, manifest)
        if errors:
            raise ValueError("; ".join(errors))
        cases = [c for c in definition["cases"] if c["id"] == args.case]
        if len(cases) != 1:
            raise ValueError("unknown or ambiguous matrix case")
        case = cases[0]
        # Unlike `tree -p`, metadata selects the workspace. Do not enable a
        # same-named feature (or hidden optional dependency) in a sibling.
        metadata_args = list(matrix.case_key(case["args"]))
        if "--features" in metadata_args:
            sdk = manifest["package"]["name"]
            metadata_args[-1] = ",".join(f"{sdk}/{name}" for name in metadata_args[-1].split(","))
        lock_bytes = (ROOT / "Cargo.lock").read_bytes()
        lock = tomllib.loads(lock_bytes.decode("utf-8"))
        command = ["cargo", "metadata", "--offline", "--locked", "--format-version", "1",
                   "--manifest-path", str(matrix.MANIFEST), *metadata_args]
        process = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False)
        if process.returncode:
            # Cargo errors can contain local paths or source URLs; don't publish them as inventory data.
            raise ValueError("offline locked cargo metadata failed; check the selected features and Cargo cache")
        metadata = json.loads(process.stdout, object_pairs_hook=matrix.unique_object)
        tree_command = ["cargo", "tree", "--offline", "--locked", "-p", "quantum-agent-sdk",
                        "--target", "all", "--edges", ",".join(kinds), "--prefix", "depth",
                        "--format", "{p} |{f}|", "--no-dedupe", *case["args"]]
        tree_process = subprocess.run(tree_command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False)
        if tree_process.returncode:
            raise ValueError("offline locked cargo tree failed")
        tree = parse_tree(tree_process.stdout, metadata)
        result = inventory(metadata, lock, case, kinds, hashlib.sha256(lock_bytes).hexdigest(), tree)
        if args.baseline:
            baseline = json.loads(args.baseline.read_text(), object_pairs_hook=matrix.unique_object)
            result["comparison"] = compare(baseline, result)
        bom = cyclonedx(result, metadata) if args.cyclonedx else None
        if args.json:
            args.json.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n")
        if args.cyclonedx:
            args.cyclonedx.write_text(json.dumps(bom, indent=2, ensure_ascii=False) + "\n")
        print(markdown(result), end="")
    except (OSError, ValueError, KeyError, TypeError, UnicodeError, tomllib.TOMLDecodeError) as exc:
        parser.exit(2, f"sdk-inventory: {exc}\n")
    return 1 if args.baseline and any(result["comparison"]["counts"].values()) else 0


if __name__ == "__main__":
    sys.exit(main())
