"""SDK-level stdio integration tests for the local Codex MCP adapter."""

import os
from pathlib import Path
import sys
import tempfile
import unittest

from mcp import ClientSession
from mcp.client.stdio import StdioServerParameters, stdio_client

from test_support import default_dispatcher_binary

DEFAULT_BINARY = default_dispatcher_binary()
DEFAULT_SERVER = Path(__file__).with_name("server.py")


def configured_path(variable: str, default: Path) -> Path:
    value = os.environ.get(variable)
    return Path(value).expanduser().resolve() if value else default.resolve()


def server_parameters() -> StdioServerParameters:
    binary = configured_path("AGENT_DISPATCHER_TEST_BINARY", DEFAULT_BINARY)
    server = configured_path("AGENT_DISPATCHER_TEST_SERVER", DEFAULT_SERVER)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise RuntimeError(f"dispatcher binary is missing or not executable: {binary}")
    if not server.is_file():
        raise RuntimeError(f"MCP server file is missing: {server}")

    if server.suffix == ".py":
        command = sys.executable
        args = [str(server)]
    else:
        if not os.access(server, os.X_OK):
            raise RuntimeError(f"MCP server is not executable: {server}")
        command = str(server)
        args = []
    args.extend(["--dispatcher", str(binary)])

    child_env = os.environ.copy()
    child_env["PYTHONDONTWRITEBYTECODE"] = "1"
    return StdioServerParameters(command=command, args=args, env=child_env)


class CodexServerStdioTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        scratch = Path(os.environ.get("TMPDIR", tempfile.gettempdir())).resolve()
        if not scratch.is_dir():
            self.fail(f"TMPDIR must be an existing directory: {scratch}")
        self.temp = tempfile.TemporaryDirectory(prefix="agent-dispatcher-codex-test-", dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.state_dir = self.root / "state"
        self.marker_path = self.root / "marker-ran"
        self.marker_program = self.root / "marker-program"
        self.marker_program.write_text(
            "#!/usr/bin/env python3\n"
            "from pathlib import Path\n"
            f"Path({str(self.marker_path)!r}).write_text('ran')\n",
            encoding="utf-8",
        )
        self.marker_program.chmod(0o700)

    async def asyncTearDown(self) -> None:
        self.assertFalse(self.marker_path.exists(), "marker executable unexpectedly ran")

    async def call(self, name: str, **arguments):
        return await self.session.call_tool(name, arguments)

    def data(self, result):
        self.assertFalse(result.isError, self.result_text(result))
        structured = getattr(result, "structuredContent", None)
        self.assertIsNotNone(structured, "tool result must expose structuredContent")
        return structured

    @staticmethod
    def result_text(result) -> str:
        return "\n".join(getattr(block, "text", "") for block in result.content)

    def assert_tool_error(self, result, message: str | None = None) -> str:
        self.assertTrue(result.isError, self.result_text(result))
        text = self.result_text(result)
        if message is not None:
            self.assertIn(message, text)
        return text

    async def assert_tool_schemas(self) -> None:
        listed = await self.session.list_tools()
        tools = {tool.name: tool for tool in listed.tools}
        self.assertEqual(
            set(tools),
            {
                "dispatcher_doctor",
                "dispatcher_init",
                "dispatcher_status",
                "dispatcher_submit",
                "dispatcher_wait",
                "dispatcher_ack",
                "dispatcher_cancel",
                "dispatcher_run_once",
                "dispatcher_run_exact_once",
                "dispatcher_release_reservation_exact",
                "dispatcher_reconcile",
                "dispatcher_logs",
                "dispatcher_usage",
            },
        )

        wait_properties = tools["dispatcher_wait"].inputSchema["properties"]
        self.assertEqual(wait_properties["job_id"].get("minimum"), 1)
        self.assertEqual(wait_properties["timeout_seconds"].get("minimum"), 0)
        self.assertEqual(wait_properties["timeout_seconds"].get("maximum"), 30)

        usage_tool = tools["dispatcher_usage"]
        usage_properties = usage_tool.inputSchema["properties"]
        self.assertEqual(usage_properties["job_id"].get("minimum"), 1)
        self.assertTrue(usage_tool.annotations.readOnlyHint)
        self.assertFalse(usage_tool.annotations.destructiveHint)
        self.assertFalse(usage_tool.annotations.openWorldHint)

        exact_tool = tools["dispatcher_run_exact_once"]
        exact_properties = exact_tool.inputSchema["properties"]
        self.assertEqual(exact_properties["job_id"].get("minimum"), 1)
        self.assertEqual(exact_properties["job_id"].get("maximum"), (1 << 64) - 1)
        self.assertEqual(exact_properties["admission_until_unix"].get("exclusiveMinimum"), 0)
        self.assertEqual(exact_properties["admission_until_unix"].get("maximum"), (1 << 64) - 1)
        self.assertEqual(exact_properties["expected_request_id"].get("minLength"), 1)
        self.assertEqual(exact_properties["expected_request_id"].get("maxLength"), 128)
        self.assertEqual(exact_properties["expected_spec"].get("type"), "object")
        self.assertEqual(exact_properties["expected_config"].get("type"), "object")
        self.assertFalse(exact_tool.annotations.readOnlyHint)
        self.assertTrue(exact_tool.annotations.destructiveHint)
        self.assertTrue(exact_tool.annotations.openWorldHint)

        release_tool = tools["dispatcher_release_reservation_exact"]
        release_properties = release_tool.inputSchema["properties"]
        self.assertEqual(release_properties["request"].get("type"), "object")
        self.assertIn("request", release_tool.inputSchema.get("required", []))
        self.assertFalse(release_tool.annotations.readOnlyHint)
        self.assertTrue(release_tool.annotations.destructiveHint)
        self.assertTrue(release_tool.annotations.openWorldHint)

    async def test_sdk_stdio_lifecycle(self) -> None:
        async with stdio_client(server_parameters()) as (read_stream, write_stream):
            async with ClientSession(read_stream, write_stream) as session:
                self.session = session
                await self.session.initialize()
                await self.assert_tool_schemas()
                await self.exercise_queue_lifecycle()

    async def exercise_queue_lifecycle(self) -> None:
        config = {
            "budget": {
                "cpu_millis": 10,
                "memory_bytes": 1_048_576,
                "tasks": 2,
                "disk_bytes": 1,
            },
            "interactive_memory_reserve_bytes": 1_048_576,
            "disk_free_floor_bytes": 1,
            "disk_path": str(self.root),
            "max_parallel": 1,
            "bypass_limit": 1,
            "poll_seconds": 1,
            "stop_grace_seconds": 1,
            "execution_enabled": False,
        }
        initialized = self.data(
            await self.call("dispatcher_init", state_dir=str(self.state_dir), config=config)
        )
        self.assertEqual(initialized["exit_code"], 0)
        self.assertFalse(initialized["result"]["config"]["execution_enabled"])

        self.assert_tool_error(
            await self.call(
                "dispatcher_release_reservation_exact",
                state_dir=str(self.state_dir),
                request={},
            ),
            "release request is missing required fields",
        )

        argv = [
            str(self.marker_program),
            "argument with spaces",
            "quote'\" and backslash \\",
            "$HOME; echo should-not-run",
            "line one\nline two",
            "snowman ☃",
        ]
        spec = {
            "label": "stdio literal argv check",
            "authorization_ref": "test-task-authorization",
            "argv": argv,
            "cwd": str(self.root),
            "env": {"TEST_VALUE": "also literal: $HOME"},
            "estimate": {"cpu_millis": 10, "memory_bytes": 1_048_576, "tasks": 2, "disk_bytes": 1},
            "limits": {"cpu_millis": 10, "memory_bytes": 1_048_576, "tasks": 2, "disk_bytes": 1},
            "timeout_seconds": 60,
            "exclusive_keys": [],
        }
        request_id = "stable-request-stdio-1"
        submitted = self.data(
            await self.call(
                "dispatcher_submit",
                state_dir=str(self.state_dir),
                spec=spec,
                request_id=request_id,
            )
        )
        self.assertEqual(submitted["exit_code"], 0)
        job_id = int(submitted["result"])

        duplicate = self.data(
            await self.call(
                "dispatcher_submit",
                state_dir=str(self.state_dir),
                spec=spec,
                request_id=request_id,
            )
        )
        self.assertEqual(int(duplicate["result"]), job_id)

        different_spec = {**spec, "label": "different request payload"}
        duplicate_conflict = await self.call(
            "dispatcher_submit",
            state_dir=str(self.state_dir),
            spec=different_spec,
            request_id=request_id,
        )
        self.assert_tool_error(duplicate_conflict, "request ID already belongs to a different spec")

        status_result = self.data(
            await self.call("dispatcher_status", state_dir=str(self.state_dir), job_id=job_id)
        )
        job = status_result["result"]
        self.assertEqual(job["phase"], "queued")
        self.assertEqual(job["request_id"], request_id)
        self.assertEqual(job["spec"]["argv"], argv)
        self.assertEqual(job["spec"]["env"], spec["env"])

        usage = self.data(
            await self.call("dispatcher_usage", state_dir=str(self.state_dir), job_id=job_id)
        )["result"]
        self.assertEqual(usage["format"], "agent-dispatcher.usage.v1")
        self.assertEqual(usage["status"], "unavailable")
        self.assertEqual(usage["reason"], "job_not_started")

        pending = self.data(
            await self.call(
                "dispatcher_wait",
                state_dir=str(self.state_dir),
                job_id=job_id,
                timeout_seconds=0,
            )
        )
        self.assertEqual(pending["exit_code"], 124)
        self.assertEqual(pending["result"]["event"], "wait_timed_out")
        self.assertEqual(pending["result"]["job"]["phase"], "queued")

        run_error = await self.call("dispatcher_run_once", state_dir=str(self.state_dir))
        self.assert_tool_error(run_error, "execution disabled")

        self.assert_tool_error(
            await self.call("dispatcher_status", state_dir="relative/state", job_id=job_id),
            "state_dir must be absolute",
        )
        self.assert_tool_error(
            await self.call("dispatcher_status", state_dir=str(self.state_dir), job_id=0)
        )
        self.assert_tool_error(
            await self.call("dispatcher_usage", state_dir=str(self.state_dir), job_id=0)
        )
        self.assert_tool_error(
            await self.call(
                "dispatcher_wait",
                state_dir=str(self.state_dir),
                job_id=0,
                timeout_seconds=0,
            )
        )
        self.assert_tool_error(
            await self.call(
                "dispatcher_wait",
                state_dir=str(self.state_dir),
                job_id=job_id,
                timeout_seconds=31,
            )
        )

        cancelled = self.data(
            await self.call("dispatcher_cancel", state_dir=str(self.state_dir), job_id=job_id)
        )
        self.assertEqual(cancelled["exit_code"], 0)
        completed = self.data(
            await self.call(
                "dispatcher_wait",
                state_dir=str(self.state_dir),
                job_id=job_id,
                timeout_seconds=0,
            )
        )
        self.assertEqual(completed["exit_code"], 0)
        self.assertEqual(completed["result"]["event"], "completed")
        completion = completed["result"]["completion"]
        self.assertEqual(completion["outcome"], "cancelled")

        invalid_ack = await self.call(
            "dispatcher_ack",
            state_dir=str(self.state_dir),
            job_id=job_id,
            completion_id="wrong-completion-id",
            consumer="consumer-a",
        )
        self.assert_tool_error(invalid_ack, "completion ID mismatch")

        ack_args = {
            "state_dir": str(self.state_dir),
            "job_id": job_id,
            "completion_id": completion["id"],
            "consumer": "consumer-a",
        }
        acked = self.data(await self.call("dispatcher_ack", **ack_args))
        self.assertIn("consumer-a", acked["result"]["acknowledged_by"])
        repeated_ack = self.data(await self.call("dispatcher_ack", **ack_args))
        self.assertEqual(repeated_ack["result"]["acknowledged_by"].count("consumer-a"), 1)


if __name__ == "__main__":
    unittest.main()
