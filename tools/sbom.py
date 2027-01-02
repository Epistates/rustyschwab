#!/usr/bin/env python3
"""CycloneDX 1.5 JSON for what a package ships.

Walks the locked dependency graph from one package (default `rustyschwab-mcp`,
whose binaries the release publishes) through normal and build
dependencies only: dev-dependencies and unrelated workspace members are not
part of the shipped artifact, so they are not in its bill of materials.
"""
import argparse
import datetime
import json
import pathlib
import re
import subprocess
import tomllib
import uuid


def purl(pkg):
    return f"pkg:cargo/{pkg['name']}@{pkg['version']}"


def normalize_license(expr):
    """Convert legacy Cargo slash-separated licenses to SPDX `OR` syntax."""
    return re.sub(r"\s*/\s*", " OR ", expr.strip())


def parse_cargo_tree(text, metadata, target_names):
    """Parse `cargo tree --prefix depth -f "{p}"` into root IDs, package IDs, and edges.

    Using `cargo tree` scoped to the requested `-p` packages avoids workspace
    feature unification from unrelated members (such as `examples/*`).
    """
    by_name_version = {
        (p["name"], p["version"]): p["id"] for p in metadata["packages"]
    }
    workspace_ids = set(metadata["workspace_members"])
    edges = {}
    ids = set()
    roots = []
    stack = []  # list of (depth, pkg_id)

    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        digits = 0
        while digits < len(line) and line[digits].isdigit():
            digits += 1
        if digits == 0:
            continue
        depth = int(line[:digits])
        rest = line[digits:].strip()
        parts = rest.split()
        if len(parts) < 2:
            continue
        name, version = parts[0], parts[1].removeprefix("v")
        pkg_id = by_name_version.get((name, version))
        if pkg_id is None:
            raise SystemExit(f"cargo tree reported unknown package {name} {version}")

        while stack and stack[-1][0] >= depth:
            stack.pop()
        if stack:
            parent_id = stack[-1][1]
            edges.setdefault(parent_id, set()).add(pkg_id)
        elif name in target_names and pkg_id in workspace_ids and pkg_id not in roots:
            roots.append(pkg_id)
        ids.add(pkg_id)
        edges.setdefault(pkg_id, set())
        stack.append((depth, pkg_id))

    missing = [name for name in target_names if not any(
        metadata_pkg["id"] in roots and metadata_pkg["name"] == name
        for metadata_pkg in metadata["packages"]
    )]
    if missing:
        raise SystemExit(f"workspace package(s) not found in cargo tree: {missing}")

    ordered_roots = [
        pkg_id
        for name in target_names
        for pkg_id in roots
        if any(p["id"] == pkg_id and p["name"] == name for p in metadata["packages"])
    ]
    return ordered_roots, ids, {src: sorted(dsts) for src, dsts in edges.items()}


def shipped(metadata, root_name):
    """Package ids reachable from `root_name` over normal/build edges."""
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    roots = [p["id"] for p in metadata["packages"]
             if p["name"] == root_name and p["id"] in metadata["workspace_members"]]
    if len(roots) != 1:
        raise SystemExit(f"workspace package {root_name!r} not found")
    seen, stack, edges = set(), list(roots), {}
    while stack:
        current = stack.pop()
        if current in seen:
            continue
        seen.add(current)
        deps = []
        for dep in nodes[current]["deps"]:
            kinds = {k["kind"] for k in dep["dep_kinds"]}
            if kinds & {None, "build"}:
                deps.append(dep["pkg"])
                stack.append(dep["pkg"])
        edges[current] = sorted(set(deps))
    return roots[0], packages, seen, edges


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=pathlib.Path)
    parser.add_argument(
        "--lockfile",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parents[1] / "Cargo.lock",
        help="Path to Cargo.lock (defaults to the repository root Cargo.lock).",
    )
    parser.add_argument(
        "--package",
        action="append",
        dest="packages",
        help="Workspace package whose shipped dependencies belong in the SBOM (repeatable; default rustyschwab-mcp).",
    )
    parser.add_argument(
        "--target",
        help="Target triple to filter dependencies for (forwarded to cargo metadata and cargo tree).",
    )
    args = parser.parse_args()
    targets = args.packages or ["rustyschwab-mcp"]

    meta_cmd = ["cargo", "metadata", "--format-version", "1", "--locked"]
    if args.target:
        meta_cmd.extend(["--filter-platform", args.target])
    metadata = json.loads(subprocess.check_output(meta_cmd, text=True))
    lock = tomllib.loads(args.lockfile.read_text())
    checksums = {(p["name"], p["version"]): p["checksum"]
                 for p in lock["package"] if "checksum" in p}

    tree_cmd = [
        "cargo", "tree", "--edges", "normal,build", "--locked",
        "--prefix", "depth", "-f", "{p}",
    ]
    for target in targets:
        tree_cmd.extend(["-p", target])
    if args.target:
        tree_cmd.extend(["--target", args.target])
    tree_output = subprocess.check_output(tree_cmd, text=True)

    packages = {p["id"]: p for p in metadata["packages"]}
    roots, ids, edges = parse_cargo_tree(tree_output, metadata, targets)
    primary_root = roots[0]

    def component(pkg, kind):
        entry = {"type": kind, "bom-ref": purl(pkg), "name": pkg["name"],
                 "version": pkg["version"], "purl": purl(pkg)}
        checksum = checksums.get((pkg["name"], pkg["version"]))
        if checksum:
            entry["hashes"] = [{"alg": "SHA-256", "content": checksum}]
        if pkg.get("license"):
            entry["licenses"] = [{"expression": normalize_license(pkg["license"])}]
        if pkg.get("repository"):
            entry["externalReferences"] = [{"type": "vcs", "url": pkg["repository"]}]
        return entry

    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{uuid.uuid4()}",
        "version": 1,
        "metadata": {
            "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            "tools": {"components": [{"type": "application", "name": "tools/sbom.py"}]},
            "component": component(packages[primary_root], "application"),
        },
        "components": [
            component(
                packages[i],
                "application" if i in roots else "library",
            )
            for i in sorted(ids - {primary_root}, key=lambda i: purl(packages[i]))
        ],
        "dependencies": [{"ref": purl(packages[i]),
                          "dependsOn": [purl(packages[d]) for d in edges[i]]}
                         for i in sorted(ids, key=lambda i: purl(packages[i]))],
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(bom, indent=2) + "\n")


if __name__ == "__main__":
    main()
