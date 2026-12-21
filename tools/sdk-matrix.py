#!/usr/bin/env python3
"""Compile the versioned SDK feature matrix without network access."""
import argparse
import hashlib
import itertools
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parent.parent
DEFINITION = ROOT / "tools/sdk-matrix.json"
MANIFEST = ROOT / "crates/quantum-agent-sdk/Cargo.toml"
CONTRACT = Path("crates/quantum-agent-sdk/tests/sdk_contract.rs")


def stable_version(value):
    if not isinstance(value, str) or not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", value):
        raise ValueError("SDK policy requires a stable MAJOR.MINOR.PATCH version")
    return tuple(map(int, value.split(".")))


def shared_version(manifest, workspace):
    if manifest["package"]["version"] != {"workspace": True}:
        raise ValueError("SDK package version must inherit the workspace version")
    version = workspace["workspace"]["package"]["version"]
    stable_version(version)
    dependency = workspace["workspace"]["dependencies"]["quantum-agent-sdk"]
    if not isinstance(dependency, dict) or dependency.get("version") != f"={version}":
        raise ValueError("workspace SDK dependency must pin the shared version exactly")
    return version


def compatible(old, new):
    if old[0]:
        return old[0] == new[0]
    if old[1]:
        return new[:2] == old[:2]
    return new == old


def policy(base_manifest, base_workspace, base_contract, manifest, workspace, contract):
    old = stable_version(shared_version(base_manifest, base_workspace))
    new = stable_version(shared_version(manifest, workspace))
    if new < old:
        raise ValueError("SDK version must not decrease")
    old_features, new_features = base_manifest["features"], manifest["features"]
    breaking = (any(name not in new_features or new_features[name] != value
                    for name, value in old_features.items()) or base_contract != contract)
    added = any(name not in old_features for name in new_features)
    if breaking and compatible(old, new):
        raise ValueError("changed SDK feature/default or historical consumer contract requires an incompatible version")
    if added and not breaking and compatible(old, new):
        if (old[0] and new[:2] <= old[:2]) or (not old[0] and new <= old):
            raise ValueError("new SDK features require a compatible feature version increase")
    return compatible(old, new)


def historical_check(base_definition, base_manifest, base):
    errors = drift(base_definition, base_manifest)
    if errors:
        raise ValueError("baseline matrix drift: " + "; ".join(errors))
    # Cargo auto-discovers integration tests in this directory. Use an exclusive
    # temporary file and remove it even if a compiler invocation fails.
    directory = ROOT / CONTRACT.parent
    with tempfile.NamedTemporaryFile(mode="wb", prefix="sdk_historical_", suffix=".rs",
                                     dir=directory) as fixture:
        fixture.write((base / CONTRACT).read_bytes())
        fixture.flush()
        for case in base_definition["cases"]:
            command = ["cargo", "check", "--offline", "--locked", "-p", "quantum-agent-sdk",
                       "--test", Path(fixture.name).stem, *case["args"]]
            print(f"== historical {case['id']}: {' '.join(command)}", file=sys.stderr, flush=True)
            if subprocess.run(command, cwd=ROOT, check=False).returncode:
                raise ValueError(f"historical consumer failed: {case['id']}")


def drift(definition, manifest):
    errors = []
    if definition.get("schema_version") != 1:
        errors.append("unsupported matrix schema version")
    features = manifest["features"]
    if definition["features"] != features:
        errors.append("SDK feature definitions changed; review and update tools/sdk-matrix.json")
    cases = definition["cases"]
    ids = [case["id"] for case in cases]
    if len(ids) != len(set(ids)):
        errors.append("duplicate case IDs")
    # Require the actual default build and every explicit subset of public features.
    names = sorted(name for name in features if name != "default")
    expected = {(): True}
    for count in range(len(names) + 1):
        for subset in itertools.combinations(names, count):
            expected[("--no-default-features",) + (("--features", ",".join(subset)) if subset else ())] = True
    actual = []
    for case in cases:
        args = case["args"]
        if len(args) == 3 and args[:2] == ["--no-default-features", "--features"]:
            args = args[:2] + [",".join(sorted(args[2].split(",")))]
        actual.append(tuple(args))
    if len(actual) != len(set(actual)) or set(actual) != set(expected):
        errors.append("matrix must contain default and every explicit feature subset exactly once")
    return errors


def run(definition, manifest, selected=None, execute=True):
    errors = drift(definition, manifest)
    cases = definition["cases"]
    if selected is not None and selected not in {c["id"] for c in cases}:
        raise ValueError(f"unknown case: {selected}")
    results = []
    for case in cases:
        command = ["cargo", "check", "--offline", "--locked", "-p", "quantum-agent-sdk", "--lib", "--test", "sdk_contract", *case["args"]]
        status = "untested"
        if execute and not errors and (selected is None or selected == case["id"]):
            print(f"== {case['id']}: {' '.join(command)}", file=sys.stderr, flush=True)
            try:
                result = subprocess.run(command, cwd=ROOT, check=False)
                status = "pass" if result.returncode == 0 else "fail"
            except OSError as exc:
                print(f"could not execute cargo: {exc}", file=sys.stderr)
                status = "fail"
        results.append({"id": case["id"], "args": case["args"], "command": command, "status": status})
    return {"schema_version": 1, "drift": errors, "cases": results}


def case_key(args):
    if args == []:
        return ()
    if args == ["--no-default-features"]:
        return ("--no-default-features",)
    if (isinstance(args, list) and len(args) == 3
            and args[:2] == ["--no-default-features", "--features"]
            and isinstance(args[2], str)):
        names = args[2].split(",")
        if all(names) and len(names) == len(set(names)) and all(
                name.strip() == name and name != "default" for name in names):
            return ("--no-default-features", "--features", ",".join(sorted(names)))
    raise ValueError("invalid case arguments")


def validate_baseline(baseline):
    """Reject incomplete or ambiguous records rather than inventing coverage."""
    if not isinstance(baseline, dict) or type(baseline.get("schema_version")) is not int or baseline["schema_version"] != 1:
        raise ValueError("unsupported or missing baseline schema version")
    digest = baseline.get("cargo_lock_sha256")
    if (not isinstance(baseline.get("sdk_version"), str) or not baseline["sdk_version"]
            or not isinstance(digest, str) or len(digest) != 64
            or any(c not in "0123456789abcdef" for c in digest)
            or not isinstance(baseline.get("toolchain"), dict) or not baseline["toolchain"]):
        raise ValueError("baseline is missing SDK version, lockfile digest, or toolchain")
    if baseline.get("drift") != []:
        raise ValueError("baseline must have no feature drift")
    cases = baseline.get("cases")
    if not isinstance(cases, list) or not cases:
        raise ValueError("baseline has no cases")
    ids, keys, names = set(), set(), set()
    for case in cases:
        if not isinstance(case, dict) or not isinstance(case.get("id"), str) or not case["id"]:
            raise ValueError("invalid baseline case ID")
        if case["id"] in ids:
            raise ValueError("duplicate baseline case ID")
        ids.add(case["id"])
        key = case_key(case.get("args"))
        if key in keys:
            raise ValueError("duplicate baseline case arguments")
        keys.add(key)
        if len(key) == 3:
            names.update(key[2].split(","))
        if case.get("status") not in ("pass", "fail", "untested"):
            raise ValueError("invalid baseline case status")
        command = ["cargo", "check", "--offline", "--locked", "-p", "quantum-agent-sdk", "--lib", "--test", "sdk_contract", *case["args"]]
        if case.get("command") != command:
            raise ValueError("baseline case command does not match its arguments")
    if len(cases) != (1 << len(names)) + 1:
        raise ValueError("baseline does not contain every feature subset")
    expected = {(), ("--no-default-features",)}
    for count in range(1, len(names) + 1):
        for subset in itertools.combinations(sorted(names), count):
            expected.add(("--no-default-features", "--features", ",".join(subset)))
    if keys != expected:
        raise ValueError("baseline does not contain every feature subset")
    features = baseline.get("features")
    if "features" in baseline:
        if (not isinstance(features, dict) or set(features) != names | {"default"}
                or any(not isinstance(v, list) or any(not isinstance(x, str) for x in v)
                       for v in features.values())):
            raise ValueError("invalid baseline feature definitions")
    return names


def compare(baseline, current):
    old_names = validate_baseline(baseline)
    new_names = set(current["features"]) - {"default"}
    old_cases = {case_key(c["args"]): c for c in baseline["cases"]}
    new_cases = {case_key(c["args"]): c for c in current["cases"]}
    lost = []
    for key, old in old_cases.items():
        if old["status"] != "pass":
            continue
        new = new_cases.get(key)
        if new is None or new["status"] != "pass":
            lost.append({"id": old["id"], "args": old["args"],
                         "status": new["status"] if new else "removed"})
    changes = []
    for name in sorted(old_names | new_names | {"default"}):
        if name not in old_names | {"default"}:
            changes.append({"feature": name, "change": "added"})
        elif name not in new_names | {"default"}:
            changes.append({"feature": name, "change": "removed"})
        elif "features" in baseline and baseline["features"][name] != current["features"][name]:
            changes.append({"feature": name, "change": "definition changed",
                            "before": baseline["features"][name], "after": current["features"][name]})
    provenance = {key: {"baseline": baseline[key], "current": current[key]}
                  for key in ("sdk_version", "cargo_lock_sha256", "toolchain")
                  if baseline[key] != current[key]}
    return {"lost_passing_coverage": lost, "feature_changes": changes,
            "feature_definitions_compared": "features" in baseline,
            "baseline_status_counts": {status: sum(c["status"] == status for c in baseline["cases"])
                                       for status in ("pass", "fail", "untested")},
            "provenance_changes": provenance}


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def markdown(result):
    lines = ["| SDK feature build | Status |", "| --- | --- |"]
    lines += [f"| {case['id']} | {case['status']} |" for case in result["cases"]]
    if result["drift"]:
        lines += ["", "Drift: " + "; ".join(result["drift"])]
    if "comparison" in result:
        comparison = result["comparison"]
        counts = comparison["baseline_status_counts"]
        lines += ["", f"Baseline: {counts['pass']} pass, {counts['fail']} fail, {counts['untested']} untested.",
                  "", "| Previously passing build | Current status |", "| --- | --- |"]
        lines += [f"| {case['id']} | {case['status']} |"
                  for case in comparison["lost_passing_coverage"]]
        if not comparison["lost_passing_coverage"]:
            lines.append("| None | — |")
        lines += ["", "Feature changes:"]
        for change in comparison["feature_changes"]:
            text = f"- {change['feature']}: {change['change']}"
            if "before" in change:
                text += f" ({change['before']} → {change['after']})"
            lines.append(text)
        if not comparison["feature_changes"]:
            lines.append("- None detected")
        if not comparison["feature_definitions_compared"]:
            lines.append("- Baseline lacks feature definitions; changes to existing definitions cannot be assessed.")
        if comparison["provenance_changes"]:
            lines += ["", "Changed build provenance:"]
            lines += [f"- {key}: {values['baseline']} → {values['current']}"
                      for key, values in comparison["provenance_changes"].items()]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--only", help="run a single case; other cases remain untested")
    parser.add_argument("--list", action="store_true", help="report cases without executing them")
    parser.add_argument("--json", type=Path, help="write machine-readable results to this path")
    parser.add_argument("--baseline", type=Path, help="compare with a previous matrix JSON")
    parser.add_argument("--policy-base", type=Path, help="compare SDK policy with a baseline checkout")
    parser.add_argument("--historical-check", action="store_true", help="compile baseline consumer for compatible versions (requires --policy-base)")
    args = parser.parse_args()
    try:
        baseline = None
        if args.baseline:
            if args.json and args.baseline.resolve() == args.json.resolve():
                raise ValueError("baseline and output JSON must be different files")
            baseline = json.loads(args.baseline.read_text(), object_pairs_hook=unique_object)
            validate_baseline(baseline)
        definition = json.loads(DEFINITION.read_text())
        with MANIFEST.open("rb") as source:
            manifest = tomllib.load(source)
        with (ROOT / "Cargo.toml").open("rb") as source:
            workspace = tomllib.load(source)
        version = shared_version(manifest, workspace)
        if args.historical_check and not args.policy_base:
            raise ValueError("--historical-check requires --policy-base")
        if args.policy_base:
            base = args.policy_base.resolve()
            with (base / MANIFEST.relative_to(ROOT)).open("rb") as source:
                old_manifest = tomllib.load(source)
            with (base / "Cargo.toml").open("rb") as source:
                old_workspace = tomllib.load(source)
            previous = base / CONTRACT
            # A repository predating both files has no historical fixture to compare.
            current = (ROOT / CONTRACT).read_bytes()
            bootstrap = not (base / DEFINITION.relative_to(ROOT)).exists() and not previous.exists()
            if bootstrap and args.historical_check:
                raise ValueError("baseline has no historical consumer")
            is_compatible = policy(old_manifest, old_workspace, current if bootstrap else previous.read_bytes(),
                                   manifest, workspace, current)
            if args.historical_check and is_compatible:
                old_definition = json.loads((base / DEFINITION.relative_to(ROOT)).read_text(),
                                            object_pairs_hook=unique_object)
                historical_check(old_definition, old_manifest, base)
        result = run(definition, manifest, args.only, not args.list)
        result["features"] = manifest["features"]
        result["sdk_version"] = version
        result["cargo_lock_sha256"] = hashlib.sha256((ROOT / "Cargo.lock").read_bytes()).hexdigest()
        with (ROOT / "rust-toolchain.toml").open("rb") as source:
            result["toolchain"] = tomllib.load(source)["toolchain"]
        if baseline is not None:
            result["comparison"] = compare(baseline, result)
    except (OSError, ValueError, KeyError, tomllib.TOMLDecodeError) as exc:
        parser.exit(2, f"sdk-matrix: {exc}\n")
    print(markdown(result), end="")
    if args.json:
        args.json.write_text(json.dumps(result, indent=2) + "\n")
    return int(bool(result["drift"]) or any(c["status"] == "fail" for c in result["cases"])
               or bool(result.get("comparison", {}).get("lost_passing_coverage")))


if __name__ == "__main__":
    sys.exit(main())
