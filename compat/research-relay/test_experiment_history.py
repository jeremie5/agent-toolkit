import io
import json
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from experiment_history import diff, history, rebase
from experiment_store import Store


class ExperimentLineage(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="relay-lineage-test-")
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.db = self.root / "lineage.sqlite"
        self.source = self.root / "force.csv"
        self.source.write_text("threshold,force\n54.43,52.57\n", encoding="utf-8")

    def seed(self, store):
        root = store.derive(None, {"geometry.od_mm": 27, "material.br_factor": 1.0,
                                   "material.grade": "reference", "solver.steps": 4096})["id"]
        trial = store.derive(root, {"material.br_factor": 0.97}, requires=["material.grade"])["id"]
        return root, trial

    def record(self, store, trial):
        return store.record_result(trial, "fails modeled threshold", {"margin_N": -1.86},
                                   ["force.csv#L2"])

    def counts(self):
        with sqlite3.connect(self.db) as db:
            return tuple(db.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
                         for table in ("experiment_revision", "experiment_delta"))

    def test_branch_and_rebase_keep_original_and_share_identical_patch(self):
        with Store(self.db, self.root) as store:
            base, trial = self.seed(store)
            result = self.record(store, trial)
            self.assertEqual(self.record(store, trial)["id"], result["id"])
            self.assertEqual(diff(store, trial)["set"], {"material.br_factor": 0.97})
            self.assertEqual(history(store, trial, limit=1)["next_head"], base)
            onto = store.derive(base, {"geometry.od_mm": 30})["id"]
            before = self.counts()
            plan = rebase(store, base, trial, onto)
            self.assertFalse(plan["applied"])
            self.assertEqual(plan["steps"][0]["status"], "rerun")
            self.assertEqual(self.counts(), before)
            applied = rebase(store, base, trial, onto, apply=True)
            self.assertTrue(applied["applied"])
            self.assertEqual(applied["tip"], plan["tip"])
            self.assertEqual(self.counts(), (before[0] + 1, before[1]))
            self.assertEqual(store.resolve(applied["tip"])["geometry.od_mm"], 30)
            self.assertEqual(store.resolve(applied["tip"])["material.br_factor"], 0.97)
            self.assertEqual(store.resolve(trial)["geometry.od_mm"], 27)
            same_geometry = store.derive(onto, {"geometry.od_mm": 27})["id"]
            exact = rebase(store, base, trial, same_geometry)
            self.assertEqual(exact["steps"][0]["evidence"], [result["id"]])
            self.assertEqual(exact["steps"][0]["status"], "evidence_available")
            self.source.write_text("threshold,force\n54.43,52.90\n", encoding="utf-8")
            drift = rebase(store, base, trial, same_geometry)
            self.assertEqual(drift["steps"][0]["status"], "rerun")
            self.assertEqual(drift["steps"][0]["stale_evidence"], [result["id"]])
            self.source.unlink()
            missing = store.results_for_setup(store.get(trial)["setup_sha256"])[0]
            self.assertEqual(missing["evidence_failures"], [{"ref": "force.csv#L2", "state": "missing"}])

    def test_concurrent_branch_retries_share_the_revision(self):
        with Store(self.db, self.root) as store:
            base = store.derive(None, {"setting": 1})["id"]

        def commit(value):
            with Store(self.db, self.root) as store:
                return store.derive(base, {"setting": value})["id"]

        with ThreadPoolExecutor(max_workers=3) as workers:
            first, retry, sibling = workers.map(commit, (2, 2, 3))
        self.assertEqual(first, retry)
        self.assertNotEqual(first, sibling)
        self.assertEqual(self.counts(), (3, 3))
        with Store(self.db, self.root) as store:
            self.assertEqual({item["id"] for item in store.heads()}, {first, sibling})

    def test_archive_pointer_drift_is_distinct_from_missing_member(self):
        def write_member(name, data):
            item = tarfile.TarInfo(name)
            item.size = len(data)
            with tarfile.open(self.root / "result.tar", "w") as archive:
                archive.addfile(item, io.BytesIO(data))

        ref = "result.tar!force.json#/margin"
        write_member("force.json", b'{"margin": 1}')
        with Store(self.db, self.root) as store:
            revision = store.derive(None, {"setting": 1})
            store.record_result(revision["id"], "pass", {"margin": 1}, [ref])
            for name, expected in (("force.json", "stale"), ("another.json", "missing")):
                write_member(name, b'{"other": 1}')
                found = store.results_for_setup(revision["setup_sha256"])[0]
                self.assertEqual(found["evidence_failures"], [{"ref": ref, "state": expected}])

    def test_rebase_guard_conflict_prevents_partial_application(self):
        with Store(self.db, self.root) as store:
            base, _ = self.seed(store)
            prefix = store.derive(base, {"solver.steps": 8192})["id"]
            trial = store.derive(prefix, {"material.br_factor": 0.97}, requires=["material.grade"])["id"]
            tip = store.derive(trial, {"solver.steps": 16384})["id"]
            onto = store.derive(base, {"material.grade": "different grade"})["id"]
            before = self.counts()
            plan = rebase(store, base, tip, onto, apply=True)
            self.assertIsNone(plan["tip"])
            self.assertFalse(plan["applied"])
            self.assertEqual([step["status"] for step in plan["steps"]], ["rerun", "conflict", "blocked"])
            self.assertEqual(plan["steps"][1]["conflicts"][0]["reason"], "dependency_changed")
            self.assertEqual(self.counts(), before)

    def test_typed_edits_and_unsets_are_conservative(self):
        with Store(self.db, self.root) as store:
            base = store.derive(None, {"setting": 1, "nullable": None})["id"]
            tip = store.derive(base, {"setting": 2}, ["nullable"])["id"]
            self.assertEqual(diff(store, tip)["unset"], ["nullable"])
            onto = store.derive(base, {"setting": True})["id"]
            conflict = rebase(store, base, tip, onto)
            self.assertEqual(conflict["steps"][0]["conflicts"][0]["key"], "setting")
            already = store.derive(base, {"setting": 2}, ["nullable"])["id"]
            before = self.counts()
            self.assertEqual(rebase(store, base, tip, already, apply=True)["tip"], already)
            self.assertEqual(self.counts(), before)

    def test_stdio_mcp_serves_current_lineage_and_errors(self):
        with Store(self.db, self.root) as store:
            base, tip = self.seed(store)
        requests = [
            {"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
              "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}},
            {"method": "notifications/initialized"},
            {"id": 2, "method": "tools/list"},
            {"id": 3, "method": "tools/call", "params": {"name": "experiment_diff", "arguments": {"revision": tip}}},
            {"id": 4, "method": "tools/call", "params": {"name": "experiment_checkout", "arguments": {"revision": "missing"}}},
        ]
        process = subprocess.run([sys.executable, "-B", Path(__file__).with_name("experiment_mcp.py"),
                                  "--db", self.db, "--root", self.root],
                                 input="".join(json.dumps({"jsonrpc": "2.0", **item}) + "\n" for item in requests),
                                 text=True, capture_output=True, timeout=30, check=True)
        results = {row["id"]: row for row in map(json.loads, process.stdout.splitlines())}
        self.assertEqual(len(results), 4)
        self.assertEqual(len(results[2]["result"]["tools"]), 8)
        change = results[3]["result"]["structuredContent"]
        self.assertEqual(change["from"], base)
        self.assertEqual(change["set"], {"material.br_factor": 0.97})
        self.assertTrue(results[4]["result"]["isError"])


if __name__ == "__main__":
    unittest.main()
