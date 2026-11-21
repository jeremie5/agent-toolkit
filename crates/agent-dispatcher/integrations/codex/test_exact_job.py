"""Source-level unit tests for the exact-target Codex connector tool."""

import subprocess
import unittest
from unittest.mock import patch

from integrations.codex import server


class ExactJobToolTests(unittest.TestCase):
    def setUp(self) -> None:
        self.arguments = {
            "state_dir": "/tmp/dispatcher-state",
            "job_id": 17,
            "expected_namespace": "0123456789abcdef0123456789abcdef",
            "expected_request_id": "request-a/1",
            "expected_spec": {"argv": ["/usr/bin/true"]},
            "expected_config": {"execution_enabled": True},
            "admission_until_unix": 2_000_000_000,
        }

    def call_exact(self, **changes):
        arguments = dict(self.arguments)
        arguments.update(changes)
        return server.dispatcher_run_exact_once(**arguments)

    def release_request(self):
        namespace = "0123456789abcdef0123456789abcdef"
        job_id = 17
        limits = {
            "cpu_millis": 10,
            "memory_bytes": 1_048_576,
            "tasks": 2,
            "disk_bytes": 1,
        }
        return {
            "job_id": job_id,
            "expected_namespace": namespace,
            "expected_request_id": "request-a/1",
            "expected_spec": {
                "label": "retained job",
                "authorization_ref": "test-authorization",
                "argv": ["/usr/bin/true"],
                "cwd": "/tmp",
                "env": {},
                "estimate": dict(limits),
                "limits": dict(limits),
                "timeout_seconds": 60,
                "exclusive_keys": [],
                "retention": {"acceptor": "consumer-a"},
            },
            "expected_config": {
                "budget": {
                    "cpu_millis": 100,
                    "memory_bytes": 4_194_304,
                    "tasks": 4,
                    "disk_bytes": 1024,
                },
                "interactive_memory_reserve_bytes": 1_048_576,
                "disk_free_floor_bytes": 1,
                "disk_path": "/tmp",
                "max_parallel": 1,
                "bypass_limit": 1,
                "poll_seconds": 1,
                "stop_grace_seconds": 1,
                "execution_enabled": False,
            },
            "expected_hold_id": f"{namespace}:{job_id}:reservation:1",
            "expected_completion": {
                "id": f"{namespace}:{job_id}:completion:1",
                "outcome": "cancelled",
                "finished_at": 100,
                "exit": None,
                "log_ref": "job-17",
                "acknowledged_by": [],
            },
            "expected_boot_id": "boot-id-a",
            "expected_unit": f"ad{namespace}j{job_id}.service",
            "expected_cgroup": f"/sys/fs/cgroup/agent-dispatcher/ad{namespace}j{job_id}.service",
            "evidence_id": "evidence-a/1",
            "evidence_sha256": "a" * 64,
            "accepted_by": "consumer-a",
        }

    def test_payload_and_exact_cli_route(self) -> None:
        with patch.object(server, "invoke", return_value={"exit_code": 0}) as invoke:
            response = self.call_exact()

        self.assertEqual(response, {"exit_code": 0})
        invoke.assert_called_once_with(
            "/tmp/dispatcher-state",
            "run-job",
            "--once",
            "--request",
            payload={
                "job_id": 17,
                "expected_namespace": "0123456789abcdef0123456789abcdef",
                "expected_request_id": "request-a/1",
                "expected_spec": {"argv": ["/usr/bin/true"]},
                "expected_config": {"execution_enabled": True},
                "admission_until_unix": 2_000_000_000,
            },
            timeout=45,
        )

    def test_rejects_non_u64_ids_and_nonfinite_or_zero_boundaries(self) -> None:
        invalid = (
            {"job_id": True},
            {"job_id": 0},
            {"job_id": 1.0},
            {"job_id": 1 << 64},
            {"admission_until_unix": False},
            {"admission_until_unix": 0},
            {"admission_until_unix": 1.0},
            {"admission_until_unix": 1 << 64},
        )
        with patch.object(server, "invoke") as invoke:
            for changes in invalid:
                with self.subTest(changes=changes):
                    with self.assertRaises(ValueError):
                        self.call_exact(**changes)
        invoke.assert_not_called()

    def test_rejects_invalid_namespace_and_request_bindings(self) -> None:
        invalid = (
            {"expected_namespace": "0123456789abcdef0123456789abcde"},
            {"expected_namespace": "g123456789abcdef0123456789abcdef"},
            {"expected_namespace": "０123456789abcdef0123456789abcdef"},
            {"expected_request_id": ""},
            {"expected_request_id": "x" * 129},
            {"expected_request_id": "request id"},
            {"expected_request_id": "requëst"},
        )
        with patch.object(server, "invoke") as invoke:
            for changes in invalid:
                with self.subTest(changes=changes):
                    with self.assertRaises(ValueError):
                        self.call_exact(**changes)
        invoke.assert_not_called()

    def test_spec_and_config_must_remain_json_objects(self) -> None:
        invalid = (
            {"expected_spec": []},
            {"expected_spec": None},
            {"expected_config": []},
            {"expected_config": None},
        )
        with patch.object(server, "invoke") as invoke:
            for changes in invalid:
                with self.subTest(changes=changes):
                    with self.assertRaises(ValueError):
                        self.call_exact(**changes)
        invoke.assert_not_called()

    def test_release_request_payload_and_exact_cli_route(self) -> None:
        request = self.release_request()
        release_receipt = {"request": request, "released_at": 101}
        with patch.object(
            server,
            "invoke",
            return_value={"exit_code": 0, "result": release_receipt},
        ) as invoke:
            response = server.dispatcher_release_reservation_exact(
                "/tmp/dispatcher-state", request
            )

        self.assertEqual(response, {"exit_code": 0, "result": release_receipt})
        invoke.assert_called_once_with(
            "/tmp/dispatcher-state",
            "release-reservation",
            "--request",
            payload=request,
            timeout=45,
        )

    def test_release_rejects_malformed_or_mismatched_bindings_before_cli(self) -> None:
        invalid = []

        request = self.release_request()
        del request["expected_config"]
        invalid.append(request)

        request = self.release_request()
        request["approve_release"] = True
        invalid.append(request)

        for field, value in (
            ("job_id", True),
            ("job_id", 1 << 64),
            ("expected_namespace", "０123456789abcdef0123456789abcdef"),
            ("expected_request_id", "request id"),
            ("expected_request_id", 17),
            ("evidence_id", ""),
            ("evidence_sha256", "a" * 63),
            ("accepted_by", 17),
            ("expected_spec", []),
            ("expected_config", None),
            ("expected_completion", []),
            ("expected_hold_id", "other-hold"),
            ("expected_unit", "other.service"),
            ("expected_boot_id", "boot\x00id"),
            ("expected_boot_id", 17),
            ("expected_cgroup", "/"),
            ("expected_cgroup", None),
        ):
            request = self.release_request()
            request[field] = value
            invalid.append(request)

        request = self.release_request()
        request["expected_spec"]["retention"] = {"acceptor": "other-consumer"}
        invalid.append(request)

        request = self.release_request()
        request["expected_spec"]["retention"] = None
        invalid.append(request)

        request = self.release_request()
        request["expected_completion"]["acknowledged_by"] = ["consumer-a"]
        invalid.append(request)

        request = self.release_request()
        request["expected_completion"]["outcome"] = 17
        invalid.append(request)

        request = self.release_request()
        request["expected_completion"]["outcome"] = "queued"
        invalid.append(request)

        request = self.release_request()
        request["expected_completion"]["finished_at"] = True
        invalid.append(request)

        request = self.release_request()
        request["expected_spec"]["not_json"] = object()
        invalid.append(request)

        with patch.object(server, "invoke") as invoke:
            for request in invalid:
                with self.subTest(request=request):
                    with self.assertRaises(ValueError):
                        server.dispatcher_release_reservation_exact(
                            "/tmp/dispatcher-state", request
                        )
        invoke.assert_not_called()

    def test_release_timeout_is_unknown_and_is_not_retried(self) -> None:
        with patch.object(
            server.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired("agent-dispatcher", 45),
        ) as run:
            with self.assertRaisesRegex(RuntimeError, "outcome may be unknown") as raised:
                server.dispatcher_release_reservation_exact(
                    "/tmp/dispatcher-state", self.release_request()
                )

        run.assert_called_once()
        self.assertEqual(run.call_args.kwargs["timeout"], 45)
        self.assertIn("same release request", str(raised.exception))
        self.assertNotIn("recover submit", str(raised.exception))

    def test_timed_out_cli_call_reports_unknown_outcome(self) -> None:
        timeout = 3.5
        with patch.object(
            server.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired("agent-dispatcher", timeout),
        ) as run:
            with self.assertRaisesRegex(RuntimeError, "outcome may be unknown"):
                server.invoke(
                    "/tmp/dispatcher-state",
                    "run-job",
                    "--once",
                    "--request",
                    timeout=timeout,
                )

        self.assertEqual(run.call_args.kwargs["timeout"], timeout)

    def test_existing_execution_and_submit_routes_keep_their_arguments(self) -> None:
        spec = {"argv": ["/usr/bin/true"]}
        with patch.object(server, "invoke", return_value={"exit_code": 0}) as invoke:
            server.dispatcher_run_once("/tmp/dispatcher-state")
            invoke.assert_called_once_with(
                "/tmp/dispatcher-state", "run", "--once"
            )

            invoke.reset_mock()
            server.dispatcher_submit(
                "/tmp/dispatcher-state", spec, "stable-request-1"
            )
            invoke.assert_called_once_with(
                "/tmp/dispatcher-state",
                "submit",
                "--request-id=stable-request-1",
                "--spec",
                payload=spec,
            )


if __name__ == "__main__":
    unittest.main()
