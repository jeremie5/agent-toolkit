import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


SCRIPT = Path(__file__).with_name("relay.py").resolve()


class RelayCLI(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="research-relay-test-")
        self.addCleanup(scratch.cleanup)
        self.workspace = Path(scratch.name)
        self.root = self.workspace / "project with spaces"
        self.root.mkdir()
        self.db = self.workspace / "findings.sqlite"
        self.env = {**os.environ, "XDG_RUNTIME_DIR": str(self.workspace), "CODEX_THREAD_ID": "relay-test-thread"}
        (self.root / "observations.txt").write_text("setup\nobserved 31\ncontrol 8\n")

    def invoke(self, *args):
        return subprocess.run(
            [sys.executable, "-B", SCRIPT, "--db", self.db, "--root", self.root, *args],
            capture_output=True, text=True, timeout=25, env=self.env,
        )

    def ok(self, *args):
        response = self.invoke(*args)
        self.assertEqual(response.returncode, 0, response.stderr)
        return response.stdout

    def error(self, *args):
        response = self.invoke(*args)
        self.assertNotEqual(response.returncode, 0, response.stdout)
        self.assertNotIn("Traceback", response.stderr)
        return response.stderr

    def publication(self, key, result="Load crossed threshold", *extra):
        return ("publish", key, "--result", result, "--family", "load-test", "--topic", "rails",
                "--ref", "observations.txt#L2", *extra)

    def concurrent(self, commands):
        gate = threading.Barrier(len(commands))

        def launch(command):
            gate.wait(timeout=10)
            return self.invoke(*command)

        with ThreadPoolExecutor(max_workers=len(commands)) as pool:
            return list(pool.map(launch, commands))

    def test_concurrent_publish_retry_and_conflict(self):
        same = self.publication("run-a")
        replies = self.concurrent([same] * 4)
        for reply in replies:
            self.assertEqual(reply.returncode, 0, reply.stderr)
        self.assertEqual(len(self.ok("find", "--history").splitlines()), 1)
        self.assertIn("different", self.error(*self.publication("run-a", "Different result")))
        choices = ["Boundary 21", "Boundary 32"]
        replies = self.concurrent([self.publication("run-b", choice) for choice in choices])
        winners = [choice for choice, reply in zip(choices, replies) if reply.returncode == 0]
        self.assertEqual(len(winners), 1)
        self.assertEqual(json.loads(self.ok("show", "run-b"))["result"], winners[0])
        self.assertEqual(len(self.ok("find", "--history").splitlines()), 2)

    def test_cold_reader_starts_with_latest_window_and_can_page_both_ways(self):
        for name in ("first", "middle", "latest"):
            self.ok(*self.publication(name))
        recent = self.invoke("find", "--count", "2")
        self.assertEqual([r.split("\t")[0] for r in recent.stdout.splitlines()], ["middle", "latest"])
        self.assertIn("--before 2", recent.stderr)
        self.assertTrue(self.ok("find", "--before", "2").startswith("first\t"))
        forward = self.invoke("find", "--after", "0", "--count", "1")
        self.assertTrue(forward.stdout.startswith("first\t"))
        self.assertIn("--after 1", forward.stderr)

    def test_concurrent_receipts_preserve_exact_decision(self):
        self.ok(*self.publication("run-a"))
        self.ok("watch", "analyst", "rails")
        decisions = ["Run the hot corner", "Review the original capture"]
        replies = self.concurrent([("ack", "analyst", "run-a", d) for d in decisions])
        winners = [d for d, reply in zip(decisions, replies) if reply.returncode == 0]
        self.assertEqual(len(winners), 1)
        same = ("ack", "analyst", "run-a", winners[0])
        for retry in self.concurrent([same, same]):
            self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assertEqual(len(self.ok("receipts", "run-a").splitlines()), 1)
        self.assertIn(winners[0], self.ok("receipts", "run-a"))
        self.assertEqual(self.ok("inbox", "analyst"), "")
        self.ok("watch", "independent", "rails")
        self.assertIn("run-a", self.ok("inbox", "independent"))

    def test_partial_correction_reaches_previous_and_new_topics(self):
        self.ok("watch", "designer", "rails")
        self.ok("watch", "bench", "instrumentation")
        self.ok("watch", "other", "unrelated")
        self.ok(*self.publication("prior", "Limit was 31", "--set", "load=high", "--set", "probe=one"))
        self.ok("ack", "designer", "prior", "Plan around 31")
        self.ok("publish", "revised", "--kind", "correction", "--supersedes", "prior",
                "--topic", "instrumentation", "--set", "probe=two", "--result", "Limit was 28",
                "--ref", "observations.txt#L2", "--limit", "Fixture measurements only")
        for name in ("designer", "bench"):
            inbox = self.ok("inbox", name)
            self.assertIn("revised", inbox)
            self.assertNotIn("prior", inbox)
        self.assertEqual(self.ok("inbox", "other"), "")
        revised = json.loads(self.ok("show", "revised"))
        self.assertEqual(revised["settings"], {"load": "high", "probe": "two"})
        self.assertEqual(revised["supersedes"], "prior")
        self.assertEqual(json.loads(self.ok("show", "prior"))["superseded_by"], ["revised"])
        self.assertIn("prior", self.ok("find", "--topic", "rails", "--history"))
        self.assertIn("Plan around 31", self.ok("receipts", "prior"))
        self.error("publish", "hidden-revision", "--kind", "routine", "--supersedes", "revised",
                   "--result", "Unchanged", "--ref", "observations.txt#L2")
        self.assertIn("revised", self.ok("inbox", "designer"))

    def test_discover_scoped_changes_with_routines_and_independent_replication(self):
        self.ok(*self.publication("original", "Limit at 31", "--set", "duration=0.4 s",
                                  "--set", "fixture=A", "--limit", "Simulation only",
                                  "--reopen", "Repeat when load changes"))
        self.ok("publish", "repeat", "--base", "original", "--kind", "routine",
                "--result", "Same limit", "--ref", "observations.txt#L2")
        self.ok("publish", "independent-check", "--kind", "replication", "--base", "original",
                "--set", "fixture=B", "--result", "Independent capture agrees",
                "--ref", "observations.txt#L3")
        self.ok("publish", "unrelated", "--family", "thermal", "--topic", "cabinet",
                "--result", "Other work", "--ref", "observations.txt#L1")
        cold = self.ok("find", "--query", "load-test", "--topic", "rails")
        self.assertEqual(len(cold.splitlines()), 2)
        for expected in ("original", "independent-check"):
            self.assertIn(expected, cold)
        for hidden in ("repeat", "unrelated"):
            self.assertNotIn(hidden, cold)
        self.assertIn("repeat", self.ok("find", "--family", "load-test", "--history"))
        self.ok("watch", "joining", "rails")
        self.assertNotIn("repeat", self.ok("inbox", "joining"))
        self.assertIn("repeat", self.ok("inbox", "joining", "--history"))
        scope = json.loads(self.ok("show", "original"))
        self.assertEqual(scope["limit"], "Simulation only")
        self.assertEqual(scope["reopen"], "Repeat when load changes")
        replica = json.loads(self.ok("show", "independent-check"))
        self.assertEqual(replica["settings"], {"fixture": "B", "duration": "0.4 s"})
        self.assertIn("control 8", self.ok("read", "independent-check", "1"))
        by_topic = self.ok("find", "--query", "RAILS")
        self.assertIn("independent-check", by_topic)
        self.assertNotIn("unrelated", by_topic)
        compared = self.ok("compare", "load-test", "--read", "1")
        self.assertIn("observed 31", compared)
        self.assertIn("control 8", compared)
        self.assertEqual(compared.count("0.4 s"), 1)
        cold_comparison = self.ok("compare", "load-test", "--query", "Independent capture")
        self.assertIn("0.4 s", cold_comparison)
        self.assertIn('"fixture":"B"', cold_comparison)

    def test_relative_refs_survive_relocation_and_detect_evidence_drift(self):
        self.ok(*self.publication("original"))
        new_root = self.workspace / "moved"
        shutil.move(self.root, new_root)
        self.root = new_root
        self.assertIn("observed 31", self.ok("read", "original", "1"))
        (self.root / "observations.txt").write_text("setup changed\nobserved 31\ncontrol 7\n")
        self.assertIn("observed 31", self.ok("read", "original"))
        (self.root / "observations.txt").write_text("setup changed\nobserved 99\ncontrol 7\n")
        self.assertIn("changed", self.error("read", "original"))
        self.error(*self.publication("original"))
        outside = self.workspace / "outside.txt"
        outside.write_text("outside\n")
        (self.root / "linked.txt").symlink_to(outside)
        for ref in (str(outside) + "#L1", "../outside.txt#L1", "linked.txt#L1"):
            self.error(*self.publication("bad"), "--ref", ref)
        self.assertNotIn("bad", self.ok("find", "--history"))

    def test_archive_member_and_escaped_json_pointer(self):
        data = b'''{
  "data/rows": [
    [
      {"~sample": 0},
      {"~sample": 41}
    ],
    [
      {"~sample": 5},
      {"~sample": 42}
    ]
  ],
  "duplicate": {
    "pointer/key": [
      [0, {"~leaf": 10}]
    ]
  },
  "duplicate": {
    "pointer/key": [
      [0, {"~leaf": 99}]
    ]
  }
}
'''
        with tarfile.open(self.root / "runs.tar.gz", "w:gz") as archive:
            member = tarfile.TarInfo("capture/summary.json")
            member.size = len(data)
            archive.addfile(member, io.BytesIO(data))
        locator = "runs.tar.gz!capture/summary.json"
        self.ok(*self.publication("archived"),
                "--ref", locator + "#/data~1rows/1/1/~0sample",
                "--ref", locator + "#/duplicate/pointer~1key/0/1/~0leaf")
        selected = self.ok("read", "archived", "2")
        self.assertEqual(selected.splitlines()[-1], "42")
        self.assertEqual(self.ok("read", "archived", "3").splitlines()[-1], "99")
        self.assertNotIn("observed 31", selected)
        brief = json.loads(self.ok("brief", "archived"))
        self.assertEqual(
            [(item["excerpt"], item["source_line"]) for item in brief["evidence"][1:]],
            [("42", 9), ("99", 19)],
        )
        self.error("read", "archived", "4")
        self.error("read", "archived", "2", "--max-bytes", "1")
        for selector in ("/data~1rows/01", "/data~1rows/2", "/bad~2escape"):
            self.error(*self.publication("bad-pointer"), "--ref", locator + "#" + selector)
        self.error(*self.publication("missing"), "--ref", "runs.tar.gz!missing.json#L1")
        self.assertEqual(len(self.ok("find", "--history").splitlines()), 1)

    def test_brief_supports_id_and_unique_topic_for_legacy_evidence(self):
        command = self.publication("legacy")
        self.assertEqual(self.ok(*command), "legacy\n")
        self.assertEqual(self.ok(*command), "legacy\n")
        self.assertEqual(len(self.ok("find", "--history").splitlines()), 1)

        by_id = json.loads(self.ok("brief", "legacy"))
        by_topic = json.loads(self.ok("brief", "--topic", "rails"))
        common = {
            "id": "legacy",
            "family": "load-test",
            "kind": "finding",
            "result": "Load crossed threshold",
            "topics": ["rails"],
            "settings": {},
            "source_root": str(self.root.resolve()),
            "source_verification": (
                "Each excerpt was read from the original and verified against its SHA-256 pin."
            ),
            "evidence": [{
                "ref": "observations.txt#L2",
                "role": "evidence",
                "excerpt": "observed 31",
                "source_line": 2,
            }],
        }
        self.assertEqual(by_id, common)
        self.assertNotIn("topic_match", by_id)
        self.assertEqual(by_topic, {**common, "topic_match": "Only current finding"})

        self.ok(*self.publication("another-legacy"))
        response = self.invoke("brief", "--topic", "rails")
        self.assertNotEqual(response.returncode, 0)
        self.assertEqual(response.stdout, "")
        self.assertIn("several current findings", response.stderr)

    def test_publish_control_and_scope_refs_keep_roles_and_detect_drift(self):
        control = self.root / "control.txt"
        scope = self.root / "scope.txt"
        control.write_text("control baseline\ncontrol follow-up\n")
        scope.write_text("scope: bench only\nscope: second bench\n")
        command = self.publication("scoped") + (
            "--control", "control.txt#L1",
            "--scope-ref", "scope.txt#L1",
        )
        self.assertEqual(self.ok(*command), "scoped\n")
        self.assertEqual(self.ok(*command), "scoped\n")
        self.assertIn("already exists with different content or evidence", self.error(
            *(self.publication("scoped") + (
                "--control", "control.txt#L2",
                "--scope-ref", "scope.txt#L1",
            ))
        ))

        brief = json.loads(self.ok("brief", "scoped"))
        self.assertEqual(brief["source_root"], str(self.root.resolve()))
        self.assertEqual(
            brief["source_verification"],
            "Each excerpt was read from the original and verified against its SHA-256 pin.",
        )
        self.assertEqual(brief["evidence"], [
            {"ref": "observations.txt#L2", "role": "evidence", "excerpt": "observed 31", "source_line": 2},
            {"ref": "control.txt#L1", "role": "control", "excerpt": "control baseline", "source_line": 1},
            {"ref": "scope.txt#L1", "role": "scope", "excerpt": "scope: bench only", "source_line": 1},
        ])

        drift_cases = (
            (self.root / "observations.txt", "setup\nobserved 99\ncontrol 8\n"),
            (control, "changed control\ncontrol follow-up\n"),
            (scope, "changed scope\nscope: second bench\n"),
        )
        for path, changed in drift_cases:
            original = path.read_text()
            path.write_text(changed)
            response = self.invoke("brief", "scoped")
            self.assertNotEqual(response.returncode, 0)
            self.assertEqual(response.stdout, "")
            self.assertIn("evidence changed", response.stderr)
            path.write_text(original)

    def test_brief_source_line_tracks_reformatted_json_with_same_selection(self):
        source_path = self.root / "formatted.json"
        source_path.write_bytes(b'{\n  "outer": {\n    "value": 31\n  }\n}\n')
        ref = "formatted.json#/outer/value"
        self.ok("publish", "reformatted", "--family", "load-test", "--topic", "rails",
                "--result", "Selected value stayed the same", "--ref", ref)

        before = json.loads(self.ok("brief", "reformatted"))["evidence"][0]
        self.assertEqual(before["excerpt"], "31")
        self.assertEqual(before["source_line"], 3)

        source_path.write_bytes(b'{\n\n  "outer": {\n\n\n        "value": 31\n  }\n}\n')
        after = json.loads(self.ok("brief", "reformatted"))["evidence"][0]
        self.assertEqual(after["excerpt"], before["excerpt"])
        self.assertEqual(after["source_line"], 6)

    def test_multiline_json_brief_cites_the_original_value_span(self):
        source_path = self.root / "values.json"
        source_path.write_text('{\n  "values": [\n    10,\n    20\n  ]\n}\n')
        self.ok("publish", "span", "--family", "load-test", "--topic", "rails",
                "--result", "Use the bracket", "--ref", "values.json#/values")
        excerpt = json.loads(self.ok("brief", "span"))["evidence"][0]
        self.assertEqual((excerpt["source_line"], excerpt["source_end_line"]), (2, 5))
        self.assertEqual(excerpt["excerpt"], "[10,20]")

    def test_brief_late_digest_drift_emits_no_partial_json(self):
        (self.root / "first.json").write_text('{"sample": 41}\n')
        second = self.root / "second.json"
        second.write_text('{"sample": 99}\n')
        self.ok("publish", "late-drift", "--family", "load-test", "--topic", "rails",
                "--result", "Two JSON excerpts", "--ref", "first.json#/sample",
                "--ref", "second.json#/sample")

        second.write_text('{"sample": 100}\n')
        response = self.invoke("brief", "late-drift")
        self.assertNotEqual(response.returncode, 0)
        self.assertEqual(response.stdout, "")
        self.assertIn("evidence changed: second.json#/sample", response.stderr)

    def test_brief_aggregate_limit_fails_without_partial_json(self):
        long_excerpt = "x" * 160
        (self.root / "long.txt").write_text(long_excerpt + "\n" + long_excerpt + "\n")
        self.ok("publish", "aggregate", "--family", "load-test", "--topic", "rails",
                "--result", "Two excerpts exceed the brief budget",
                "--ref", "long.txt#L1", "--ref", "long.txt#L2")

        complete = self.ok("brief", "aggregate")
        evidence = json.loads(complete)["evidence"]
        self.assertEqual(len(evidence), 2)
        self.assertTrue(all(len(item["excerpt"].encode()) <= 500 for item in evidence))
        self.assertGreater(len(complete.encode()), 500)

        response = self.invoke("brief", "aggregate", "--max-bytes", "500")
        self.assertNotEqual(response.returncode, 0)
        self.assertEqual(response.stdout, "")
        self.assertIn("brief exceeds --max-bytes", response.stderr)

    def test_text_brief_groups_verified_citations_without_dropping_scope(self):
        self.ok(*self.publication("grouped"), "--control", "observations.txt#L3",
                "--limit", "Bench only", "--reopen", "Check at temperature")
        output = self.ok("brief", "--topic", "rails", "--text")
        self.assertEqual(output.count(str(self.root / "observations.txt")), 1)
        self.assertIn("Only current finding", output)
        self.assertIn("Scope: Bench only", output)
        self.assertIn("Next check: Check at temperature", output)
        self.assertIn("L2 evidence #L2\nobserved 31", output)
        self.assertIn("L3 control #L3\ncontrol 8", output)
        over_budget = self.invoke("brief", "grouped", "--text", "--max-bytes", "100")
        self.assertNotEqual(over_budget.returncode, 0)
        self.assertEqual(over_budget.stdout, "")
        (self.root / "observations.txt").write_text("setup\nobserved 31\nchanged control\n")
        drift = self.invoke("brief", "grouped", "--text")
        self.assertIn("evidence changed", drift.stderr)
        self.assertEqual(drift.stdout, "")

    def test_recovery_entry_point_binds_profile_paths_and_preserves_the_index(self):
        self.ok(*self.publication("grouped"))
        profile = self.workspace / "reader.json"
        profile.write_text(json.dumps({"db": self.db.name, "root": self.root.name}), encoding="utf-8")
        entry = self.workspace / "research-relay-recover"
        entry.symlink_to(SCRIPT)
        argv = [sys.executable, "-B", str(entry), str(profile)]
        before = self.db.read_bytes()
        result = subprocess.run(argv + ["--topic", "rails"], cwd=self.root,
                                capture_output=True, text=True, timeout=25, env=self.env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{self.root / 'observations.txt'}\nL2 evidence #L2", result.stdout)
        self.assertIn("observed 31", result.stdout)
        self.assertEqual(self.db.read_bytes(), before)
        self.assertIn("Verified grouped again", self.ok("brief", "--topic", "rails", "--text"))
        self.assertIn("Verified grouped again", self.ok("brief", "grouped", "--text"))
        self.assertIn("Verified 1 excerpts again", self.ok("read", "grouped"))
        self.assertIn("observed 31", self.ok("read", "grouped", "--full"))
        self.assertIn("observed 31", json.loads(self.ok("brief", "grouped"))["evidence"][0]["excerpt"])
        (self.root / "observations.txt").write_text("setup\nchanged observation\ncontrol 8\n")
        self.assertIn("evidence changed", self.error("read", "grouped"))
        (self.root / "observations.txt").write_text("setup\nobserved 31\ncontrol 8\n")
        receipt, = (self.workspace / "research-relay").glob("*.json")
        os.utime(receipt, (1, 1))
        self.assertIn("observed 31", self.ok("read", "grouped"))
        profile.write_text(json.dumps({"db": "missing.sqlite", "root": self.root.name}), encoding="utf-8")
        missing = subprocess.run(argv + ["--id", "grouped"], cwd=self.root,
                                 capture_output=True, text=True, timeout=25, env=self.env)
        self.assertNotEqual(missing.returncode, 0)
        self.assertEqual(missing.stdout, "")
        self.assertFalse((self.workspace / "missing.sqlite").exists())

    def test_recovery_profile_adds_pinned_context_to_a_legacy_finding(self):
        report = self.root / "result.json"
        report.write_text('{\n  "control": [\n    1.00,\n    2.00\n  ]\n}\n')
        self.ok(*self.publication("legacy"), "--control", "result.json#/control")
        context = self.root / "scope.txt"
        context.write_text("Additional source scope\n")
        profile = self.workspace / "reader.json"
        pins = [{"ref": "scope.txt#L1", "role": "decision", "focus": "source scope",
                 "sha256": hashlib.sha256(context.read_bytes()).hexdigest()}]
        config = {"db": self.db.name, "root": self.root.name, "references": {"legacy": pins}}
        profile.write_text(json.dumps(config))
        entry = self.workspace / "research-relay-recover"
        entry.symlink_to(SCRIPT)
        argv = [sys.executable, "-B", str(entry), str(profile), "--topic", "rails"]
        before = self.db.read_bytes()
        result = subprocess.run(argv, capture_output=True, text=True, timeout=25, env=self.env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Additional source scope", result.stdout)
        self.assertIn(f"{context}\nL1 decision #L1", result.stdout)
        self.assertIn(f"{report}\nL2–5 control #/control\n[\n    1.00,\n    2.00\n  ]", result.stdout)
        self.assertEqual(result.stdout.count(str(report)), 1)
        self.assertEqual(json.loads(self.ok("brief", "legacy"))["evidence"][-1]["excerpt"], "[1.0,2.0]")
        numbered = subprocess.check_output(argv + ["--source-lines", "--full"], text=True, env=self.env)
        self.assertIn(f"==> {context} <==\n1\t[excerpt] source scope", numbered)
        compact = subprocess.check_output(argv + ["--evidence"], text=True, env=self.env)
        self.assertIn("[2] L2–5 /control  [1.0,2.0]", compact)
        self.assertIn("[3] L1  source scope", compact)
        self.assertNotIn("Additional source scope", compact)
        exact = subprocess.check_output(argv + ["--source-lines", "--full", "--pin", "3"],
                                        text=True, env=self.env)
        self.assertIn("1\tAdditional source scope", exact)
        self.assertNotIn(str(report), exact)
        receipt = subprocess.check_output(argv + ["--verify", "--pin", "2"], text=True, env=self.env)
        self.assertEqual(receipt, "legacy: 1 original source pin verified against SHA-256.\n")
        subprocess.check_output(argv + ["--evidence"], text=True, env=self.env)
        report.write_text('{"control": [1.00, 2.00]}\n')
        moved = subprocess.check_output(argv + ["--verify", "--pin", "2"], text=True, env=self.env)
        self.assertIn(f"Updated citation: {report}#/control L1", moved)
        pins[0]["focus"] = "missing phrase"
        profile.write_text(json.dumps(config))
        wrong_focus = subprocess.run(argv, capture_output=True, text=True, timeout=25, env=self.env)
        self.assertIn("focused excerpt does not match original", wrong_focus.stderr)
        self.assertEqual(wrong_focus.stdout, "")
        self.assertEqual(self.db.read_bytes(), before)
        context.write_text("Changed scope\n")
        drift = subprocess.run(argv, capture_output=True, text=True, timeout=25, env=self.env)
        self.assertIn("evidence changed: scope.txt#L1", drift.stderr)
        self.assertEqual(drift.stdout, "")
        proof = subprocess.run(argv + ["--verify"], capture_output=True, text=True, timeout=25, env=self.env)
        self.assertEqual(proof.stdout, "")
        self.assertIn("evidence changed: scope.txt#L1", proof.stderr)

    def test_source_view_preserves_pinned_lines_and_handles_unavailable_spans(self):
        report = self.root / "measure.txt"
        report.write_bytes(b"ignore\nselected  \n\nignore again\n")
        self.ok(*self.publication("view"), "--decision-ref", f"{report.name}#L2-L3")
        profile = self.workspace / "reader.json"
        profile.write_text(json.dumps({"db": self.db.name, "root": self.root.name}))
        entry = self.workspace / "research-relay-recover"
        entry.symlink_to(SCRIPT)
        argv = [sys.executable, "-B", str(entry), str(profile), "--id", "view"]
        source = subprocess.check_output(argv + ["--source-lines"], text=True, env=self.env)
        expected = f"==> {report} <==\n2\tselected  \n3\t\n"
        self.assertIn("Decision and measurement evidence\n" + expected, source)
        self.assertLess(source.index(str(report)), source.index(str(self.root / "observations.txt")))
        self.assertNotIn("ignore", source)

        legacy = self.root / "cr.json"
        legacy.write_bytes(b'{\r"item": [1,2]\r}')
        self.ok(*self.publication("cr"), "--control", "cr.json#/item")
        evidence = json.loads(self.ok("brief", "cr"))["evidence"][-1]
        self.assertEqual(evidence["excerpt"], "[1,2]")
        self.assertNotIn("source_line", evidence)


if __name__ == "__main__":
    unittest.main()
