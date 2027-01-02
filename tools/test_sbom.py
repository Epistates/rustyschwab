"""The release SBOM lists what the shipped package links, and nothing else."""
import json
import pathlib
import tempfile
import unittest
from unittest.mock import patch
from sbom import main, normalize_license, parse_cargo_tree, shipped


def package(name, version="1.0.0"):
    return {"id": f"{name} {version}", "name": name, "version": version}


def dep(name, *kinds, version="1.0.0"):
    return {"pkg": f"{name} {version}", "dep_kinds": [{"kind": kind} for kind in kinds]}


def metadata():
    names = ["app", "sdk", "serde", "cc", "proptest", "bench", "anyhow"]
    return {
        "packages": [package(name) for name in names],
        "workspace_members": ["app 1.0.0", "sdk 1.0.0", "bench 1.0.0"],
        "resolve": {"nodes": [
            {"id": "app 1.0.0", "deps": [dep("sdk", None), dep("proptest", "dev")]},
            {"id": "sdk 1.0.0", "deps": [dep("serde", None), dep("cc", "build"),
                                         dep("anyhow", "dev")]},
            {"id": "serde 1.0.0", "deps": []},
            {"id": "cc 1.0.0", "deps": []},
            {"id": "proptest 1.0.0", "deps": []},
            {"id": "bench 1.0.0", "deps": [dep("app", None)]},
            {"id": "anyhow 1.0.0", "deps": []},
        ]},
    }


class ShippedTests(unittest.TestCase):
    def test_normal_and_build_edges_only(self):
        root, _, ids, edges = shipped(metadata(), "app")
        self.assertEqual(root, "app 1.0.0")
        # Dev-dependencies (at any depth) and other workspace members are out.
        self.assertEqual(ids, {"app 1.0.0", "sdk 1.0.0", "serde 1.0.0", "cc 1.0.0"})
        self.assertEqual(edges["sdk 1.0.0"], ["cc 1.0.0", "serde 1.0.0"])

    def test_an_edge_that_is_also_dev_still_ships(self):
        data = metadata()
        data["resolve"]["nodes"][0]["deps"][1] = dep("proptest", "dev", None)
        _, _, ids, _ = shipped(data, "app")
        self.assertIn("proptest 1.0.0", ids)

    def test_the_root_must_be_a_workspace_member(self):
        with self.assertRaises(SystemExit):
            shipped(metadata(), "serde")
        with self.assertRaises(SystemExit):
            shipped(metadata(), "missing")

    def test_multiple_roots_collect_distinct_graphs(self):
        app_root, _, app_ids, _ = shipped(metadata(), "app")
        bench_root, _, bench_ids, bench_edges = shipped(metadata(), "bench")
        self.assertEqual(app_root, "app 1.0.0")
        self.assertEqual(bench_root, "bench 1.0.0")
        self.assertEqual(
            app_ids | bench_ids,
            {"app 1.0.0", "bench 1.0.0", "sdk 1.0.0", "serde 1.0.0", "cc 1.0.0"},
        )
        self.assertEqual(bench_edges["bench 1.0.0"], ["app 1.0.0"])

    def test_normalize_license_converts_legacy_slashes(self):
        self.assertEqual(normalize_license("MIT/Apache-2.0"), "MIT OR Apache-2.0")
        self.assertEqual(normalize_license("Apache-2.0 / MIT"), "Apache-2.0 OR MIT")
        self.assertEqual(normalize_license("Apache-2.0/MIT"), "Apache-2.0 OR MIT")
        self.assertEqual(normalize_license("MIT OR Apache-2.0"), "MIT OR Apache-2.0")
        self.assertEqual(normalize_license("BSD-3-Clause AND MIT"), "BSD-3-Clause AND MIT")

    def test_parse_cargo_tree_avoids_unrequested_deps_and_handles_dedupe(self):
        tree = "\n".join([
            "0app v1.0.0 (/repo/crates/app)",
            "1sdk v1.0.0 (/repo/crates/sdk)",
            "2serde v1.0.0",
            "2cc v1.0.0 (proc-macro)",
            "1serde v1.0.0 (*)",
        ])
        roots, ids, edges = parse_cargo_tree(tree, metadata(), ["app"])
        self.assertEqual(roots, ["app 1.0.0"])
        self.assertEqual(ids, {"app 1.0.0", "sdk 1.0.0", "serde 1.0.0", "cc 1.0.0"})
        self.assertEqual(edges["app 1.0.0"], ["sdk 1.0.0", "serde 1.0.0"])
        self.assertEqual(edges["sdk 1.0.0"], ["cc 1.0.0", "serde 1.0.0"])

    def test_main_forwards_target_and_normalizes_license(self):
        data = metadata()
        data["packages"][0]["license"] = "MIT/Apache-2.0"
        data["packages"][2]["license"] = "Apache-2.0 / MIT"
        tree = "\n".join([
            "0app v1.0.0 (/repo/crates/app)",
            "1sdk v1.0.0 (/repo/crates/sdk)",
            "2serde v1.0.0",
        ])
        calls = []

        def fake_check_output(cmd, text=True):
            calls.append(cmd)
            if cmd[1] == "metadata":
                return json.dumps(data)
            return tree

        with tempfile.TemporaryDirectory() as directory:
            out = pathlib.Path(directory) / "sbom.cdx.json"
            lock = pathlib.Path(directory) / "Cargo.lock"
            lock.write_text('[[package]]\nname = "serde"\nversion = "1.0.0"\nchecksum = "deadbeef"\n')
            with patch(
                "sys.argv",
                ["sbom.py", str(out), "--lockfile", str(lock), "--package", "app", "--target", "x86_64-unknown-linux-gnu"],
            ), patch("sbom.subprocess.check_output", side_effect=fake_check_output):
                main()
            bom = json.loads(out.read_text())
        self.assertIn("--filter-platform", calls[0])
        self.assertIn("x86_64-unknown-linux-gnu", calls[0])
        self.assertIn("--target", calls[1])
        self.assertIn("x86_64-unknown-linux-gnu", calls[1])
        self.assertEqual(
            bom["metadata"]["component"]["licenses"],
            [{"expression": "MIT OR Apache-2.0"}],
        )
        serde = next(c for c in bom["components"] if c["name"] == "serde")
        self.assertEqual(serde["licenses"], [{"expression": "Apache-2.0 OR MIT"}])


if __name__ == "__main__":
    unittest.main()
