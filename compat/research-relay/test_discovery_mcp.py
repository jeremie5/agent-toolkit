import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


HERE = Path(__file__).resolve().parent


class EvidenceMCP(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="relay-discovery-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.db = self.root / "findings.sqlite"
        self.report = self.root / "report.txt"
        self.report.write_text("archived setup\nexact result 104.28737117193276\n", encoding="utf-8")
        relay, recover = (self.root / name for name in ("research-relay", "research-relay-recover"))
        for path in (relay, recover):
            path.symlink_to(HERE / "relay.py")
        subprocess.run([sys.executable, "-B", relay, "--db", self.db, "--root", self.root,
                        "publish", "archived", "--family", "example", "--topic", "low-line",
                        "--result", "Retained modeled result", "--ref", "report.txt#L2"],
                       capture_output=True, text=True, check=True, timeout=30)
        self.profile = self.root / "reader.json"
        decision = {"ref": "report.txt#L1", "role": "decision", "focus": "archived",
                    "sha256": hashlib.sha256(b"archived setup\n").hexdigest()}
        self.profile.write_text(json.dumps({"db": self.db.name, "root": ".",
                                            "references": {"archived": [decision]}}), encoding="utf-8")
        self.argv = [sys.executable, "-B", HERE / "discovery_mcp.py", "--profile", self.profile,
                     "--relay", relay, "--recover", recover]
        self.env = {**os.environ, "XDG_RUNTIME_DIR": str(self.root), "CODEX_THREAD_ID": "discovery-test"}

    def run_requests(self, requests):
        data = "".join(json.dumps({"jsonrpc": "2.0", **request}) + "\n" for request in requests)
        process = subprocess.run(self.argv, input=data, env=self.env, text=True,
                                 capture_output=True, check=True, timeout=30)
        self.assertEqual(process.stderr, "")
        return {row["id"]: row for row in map(json.loads, process.stdout.splitlines())}

    def call(self, number, **arguments):
        return {"id": number, "method": "tools/call", "params": {"name": "relay_evidence",
                "arguments": {"topic": "low-line", **arguments}}}

    def test_one_shot_bridge_preserves_mcp_contract(self):
        request = self.call(2, mode="verify")
        replies = self.run_requests([{"id": 1, "method": "tools/list"}, request])
        description = subprocess.check_output([sys.executable, "-B", HERE / "discovery_mcp.py",
                                               "--describe"], text=True, timeout=30)
        self.assertEqual(json.loads(description), replies[1]["result"]["tools"][0])
        output = subprocess.check_output([*self.argv, "--mcp-result"], env=self.env, text=True,
                                         input=json.dumps(request["params"]["arguments"]), timeout=30)
        self.assertEqual(json.loads(output), replies[2]["result"])

    def pin_map(self):
        result = self.run_requests([self.call(1, mode="evidence")])[1]["result"]
        self.assertFalse(result["isError"])
        return result["content"][0]["text"].split("\nPin map ")[-1].strip()

    def test_same_endpoint_serves_originals_and_controls_read_only(self):
        before = hashlib.sha256(self.db.read_bytes()).digest()
        rows = self.run_requests([
            {"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
            {"method": "notifications/initialized"}, {"id": 2, "method": "tools/list"},
            self.call(3, mode="legacy"), self.call(4, mode="evidence"),
            self.call(5, mode="verify", pins=[1]), self.call(6, mode="source", pins=[1]),
            self.call(7, mode="source", pins=[0]), self.call(8, mode="source", pins=[2]),
        ])
        self.assertEqual(len(rows), 8)
        self.assertEqual([d["name"] for d in rows[2]["result"]["tools"]], ["relay_evidence"])
        for number, expected in ((3, "Retained modeled result"), (4, "L2  exact result 104.28737117193276"),
                                 (5, "1 original source pin verified"), (6, "2\texact result"),
                                 (8, "1\tarchived setup")):
            result = rows[number]["result"]
            self.assertFalse(result["isError"])
            self.assertNotIn("structuredContent", result)
            self.assertIn(expected, result["content"][0]["text"])
        self.assertTrue(rows[7]["result"]["isError"])
        compact = rows[4]["result"]["content"][0]["text"]
        self.assertIn('mode="verify"', compact)
        self.assertIn('mode="source", pins=[N]', compact)
        self.assertEqual(hashlib.sha256(self.db.read_bytes()).digest(), before)
        self.assertFalse((self.root / "research-relay").is_dir())

        self.report.write_text("archived setup\nchanged result\n", encoding="utf-8")
        drift = self.run_requests([self.call(1, mode="verify")])[1]["result"]
        self.assertTrue(drift["isError"])
        self.assertIn("evidence changed", drift["content"][0]["text"])

    def test_sections_group_immutable_evidence_without_changing_pin_addresses(self):
        grouped = {"Result and its source": {"report.txt#L2": "Modeled valley"}}
        sections = self.profile.with_suffix(".sections.json")
        sections.write_text(json.dumps({"archived": grouped}))
        rows = self.run_requests([
            self.call(1, mode="evidence"), self.call(2, mode="evidence", pins=[2]),
            self.call(3, mode="source", pins=[2]), self.call(4, mode="legacy"),
        ])
        for row in rows.values():
            self.assertFalse(row["result"]["isError"])
        compact, selected, original, legacy = (
            rows[number]["result"]["content"][0]["text"] for number in range(1, 5)
        )
        self.assertIn("S1 report.txt", compact)
        self.assertIn("Modeled valley [1; S1 L2]: exact result 104.28737117193276", compact)
        self.assertIn("Other pinned evidence\nL1 [2; S1 L1]: archived", compact)
        self.assertNotIn("Modeled valley", selected)
        self.assertIn("1\tarchived setup", original)
        self.assertIn("Retained modeled result", legacy)

        grouped["Misconfigured"] = {"report.txt#L3": "Unknown"}
        sections.write_text(json.dumps({"archived": grouped}))
        failed = self.run_requests([self.call(1, mode="evidence")])[1]["result"]
        self.assertTrue(failed["isError"])
        self.assertIn("unknown pin: report.txt#L3", failed["content"][0]["text"])

    def test_context_rechecks_received_full_lines_and_expands_focused_pins(self):
        pin_map = self.pin_map()
        rows = self.run_requests([
            self.call(1, mode="context", pins=[1, 2, 1], seen_pins=[1, 2], seen_map=pin_map, context_lines=2),
            self.call(2, mode="context", pins=[1], context_lines=0),
            self.call(3, mode="context", pins=[1], context_lines=True),
            self.call(4, mode="context", pins=[1], seen_pins=[3], seen_map=pin_map),
            self.call(5, mode="context", context_lines=0),
            self.call(6, mode="context", pins=[1], seen_pins=[1]),
            self.call(7, mode="context", pins=[1], seen_pins=[1], seen_map="0" * 64),
        ])
        combined = rows[1]["result"]["content"][0]["text"]
        self.assertFalse(rows[1]["result"]["isError"])
        self.assertEqual(combined.count("1\tarchived setup"), 1)
        self.assertIn("2\t[already shown in verified pin 1]", combined)
        self.assertNotIn("104.28737117193276", combined)
        self.assertIn("2\texact result 104.28737117193276", rows[2]["result"]["content"][0]["text"])
        for number in (3, 4, 6, 7):
            self.assertTrue(rows[number]["result"]["isError"])
        self.assertFalse(rows[5]["result"]["isError"])
        self.assertIn("1\tarchived setup", rows[5]["result"]["content"][0]["text"])
        self.assertIn("pin map changed", rows[7]["result"]["content"][0]["text"])

        self.report.write_text("archived setup\nchanged original\n", encoding="utf-8")
        drift = self.run_requests([
            self.call(1, mode="context", pins=[2], seen_pins=[1], seen_map=pin_map),
        ])[1]["result"]
        self.assertTrue(drift["isError"])
        self.assertIn("evidence changed: report.txt#L2", drift["content"][0]["text"])
        self.assertNotIn("Original source context", drift["content"][0]["text"])

    def test_context_preserves_an_unseen_value_on_the_same_json_line(self):
        report = self.root / "results.json"
        report.write_text('{\n  "first": 12.3, "second": 45.6\n}\n', encoding="utf-8")
        profile = json.loads(self.profile.read_text())
        profile["references"]["archived"].append({"ref": "results.json#/first", "role": "control",
                                                      "sha256": hashlib.sha256(b"12.3").hexdigest()})
        self.profile.write_text(json.dumps(profile), encoding="utf-8")
        result = self.run_requests([
            self.call(1, mode="context", pins=[3], seen_pins=[3], seen_map=self.pin_map(), context_lines=0),
        ])[1]["result"]
        self.assertFalse(result["isError"])
        self.assertIn('2\t  "first": 12.3, "second": 45.6', result["content"][0]["text"])

    def test_comparison_rechecks_source_identity_controls_and_thresholds(self):
        original = self.root / "original report's data.json"
        original.write_text('{\n"control": 10, "valley": 9.00000000000000001, "pass": false\n}\n')
        followup = self.root / "followup.json"
        candidate = {"valley": 11, "bracket": [1, 2], "endpoints": [10, 9]}
        recorded = {"control": 10, "floor": 10, "candidate": candidate}
        followup.write_text(json.dumps(recorded, indent=2) + "\n")
        spec = {
            "sources": {
                code: {"path": path.name, "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
                for code, path in (("A", original), ("B", followup))
            },
            "floor": "B#/floor",
            "matched_controls": {"Control": ["A#/control", "B#/control"]},
            "cases": {
                "Original": {"response": "A#/valley", "recorded_pass": "A#/pass"},
                "Follow-up": {"response": "B#/candidate/valley", "bracket": {
                    "parameters": "B#/candidate/bracket", "responses": "B#/candidate/endpoints", "label": "Boundary",
                }},
            },
        }
        comparison = self.profile.with_suffix(".comparisons.json")
        comparison.write_text(json.dumps({"archived": spec}))
        result = self.run_requests([self.call(1, mode="comparison", source_command=True)])[1]["result"]
        self.assertFalse(result["isError"])
        body = result["content"][0]["text"]
        self.assertIn("Original: 9.00000000000000001, fails the screen [A L2; A L2]", body)
        self.assertIn("Boundary: 1 pass, 2 fail", body)
        replay = body.split("Direct original-source replay of controls, outcomes and citations:\n", 1)[1]
        read = subprocess.run(["bash", "-c", replay], text=True, capture_output=True, check=True, timeout=30)
        self.assertIn('"valley": 9.00000000000000001', read.stdout)
        self.assertIn('"bracket": [', read.stdout)
        self.assertEqual(read.stderr, "")
        witness = self.run_requests([self.call(1, mode="comparison", source_witnesses=True)])[1]["result"]
        self.assertFalse(witness["isError"])
        raw_lines = witness["content"][0]["text"].split("Original source lines read during verification\n", 1)[1]
        self.assertIn('A\n2\t"control": 10, "valley": 9.00000000000000001', raw_lines)
        self.assertEqual(raw_lines.count("9.00000000000000001"), 1)
        projected = self.run_requests([self.call(1, mode="comparison", case_rows=True)])[1]["result"]
        self.assertFalse(projected["isError"])
        case_text = projected["content"][0]["text"].split("Case results (JSON lines, decimal strings)\n", 1)[1]
        cases = list(map(json.loads, case_text.split("\n\n", 1)[0].splitlines()))
        self.assertEqual([case["case"] for case in cases], ["Original", "Follow-up"])
        self.assertEqual(cases[0]["control_response"], "9.00000000000000001")
        self.assertEqual([cases[1][key] for key in ("control_response", "last_pass", "first_fail")], ["11", "1", "2"])
        self.assertIn("B L", cases[1]["control_source"])
        self.assertIn("B L", cases[1]["bracket_source"])
        claims = {"Original": {"control_response": "9.00000000000000001"},
                  "Follow-up": {"last_pass": "1", "first_fail": "3"}}
        checked = self.run_requests([self.call(1, mode="comparison", case_claims=claims)])[1]["result"]
        self.assertFalse(checked["isError"])
        validation = json.loads(checked["content"][0]["text"])
        self.assertFalse(validation["numeric_fields_complete"])
        self.assertEqual([(issue["field"], issue["status"], issue["value"]) for issue in validation["issues"]],
                         [("control_response", "missing", "11"), ("first_fail", "wrong", "2")])
        claims["Follow-up"].update(control_response="11", first_fail="2")
        checked = self.run_requests([self.call(1, mode="comparison", case_claims=claims)])[1]["result"]
        self.assertEqual(json.loads(checked["content"][0]["text"]), {"numeric_fields_complete": True, "issues": []})
        bound = self.run_requests([self.call(1, mode="comparison", structured=True)])[1]["result"]
        self.assertFalse(bound["isError"])
        payload = bound["structuredContent"]
        self.assertEqual(payload["files"], {"A": original.name, "B": followup.name, "S3": self.report.name})
        self.assertEqual(payload["controls"]["Control"], ["10", ["A:2", "B:2"]])
        self.assertEqual(payload["cases"][0]["control_response"], "9.00000000000000001")
        self.assertEqual(payload["cases"][0]["control_source"], "A:2")
        self.assertEqual(payload["cases"][1]["last_pass"], "1")
        self.assertEqual(payload["cases"][1]["first_fail"], "2")
        self.assertEqual(payload["cases"][1]["last_pass_source"], "B:7")
        self.assertEqual(payload["cases"][1]["first_fail_source"], "B:8")
        self.assertNotIn("9.00000000000000001", bound["content"][0]["text"])

        candidate["endpoints"] = [9, 10]
        followup.write_text(json.dumps(recorded, indent=2) + "\n")
        drift = self.run_requests([self.call(1, mode="comparison")])[1]["result"]
        self.assertTrue(drift["isError"])
        self.assertIn("comparison source changed: followup.json", drift["content"][0]["text"])

        spec["sources"]["B"]["sha256"] = hashlib.sha256(followup.read_bytes()).hexdigest()
        comparison.write_text(json.dumps({"archived": spec}))
        false_claim = self.run_requests([self.call(1, mode="comparison")])[1]["result"]
        self.assertTrue(false_claim["isError"])
        self.assertIn("comparison bracket does not straddle", false_claim["content"][0]["text"])
        self.assertNotIn("Controls checked", false_claim["content"][0]["text"])


if __name__ == "__main__":
    unittest.main()
