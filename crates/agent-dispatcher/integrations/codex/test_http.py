"""SDK-level tests for the authenticated Streamable HTTP adapter."""

import asyncio
from contextlib import asynccontextmanager
import importlib
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import httpx
from mcp import ClientSession
from mcp.client.stdio import StdioServerParameters, stdio_client
from mcp.client.streamable_http import streamable_http_client

import serve_http
from test_support import default_dispatcher_binary


DEFAULT_BINARY = default_dispatcher_binary()
DEFAULT_SERVER = Path(__file__).with_name("server.py")
TOKEN = "unit-test-token-" + "a" * 48
BASE_URL = "http://127.0.0.1:8000"


def configured_path(variable: str, default: Path) -> Path:
    value = os.environ.get(variable)
    return Path(value).expanduser().resolve() if value else default.resolve()


def stdio_parameters(binary: Path) -> StdioServerParameters:
    child_env = os.environ.copy()
    child_env["PYTHONDONTWRITEBYTECODE"] = "1"
    return StdioServerParameters(
        command=sys.executable,
        args=[str(DEFAULT_SERVER), "--dispatcher", str(binary)],
        env=child_env,
    )


class CodexServerHTTPTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        # Each FastMCP session manager is single-use; refresh the module singleton
        # so every test gets an independent manager and lifespan.
        importlib.reload(serve_http.server)
        self.server = serve_http.server

        binary = configured_path("AGENT_DISPATCHER_TEST_BINARY", DEFAULT_BINARY)
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise RuntimeError(f"dispatcher binary is missing or not executable: {binary}")
        self.binary = binary
        old_dispatcher = self.server.DISPATCHER
        self.addCleanup(setattr, self.server, "DISPATCHER", old_dispatcher)
        self.server.DISPATCHER = str(binary)

        scratch = Path(os.environ.get("TMPDIR", tempfile.gettempdir())).resolve()
        if not scratch.is_dir():
            self.fail(f"TMPDIR must be an existing directory: {scratch}")
        self.temp = tempfile.TemporaryDirectory(
            prefix="agent-dispatcher-codex-http-test-", dir=scratch
        )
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

        self.app = serve_http.create_app(TOKEN)
        self.starlette_app = self.app.app

    async def asyncTearDown(self) -> None:
        self.assertFalse(self.marker_path.exists(), "marker executable unexpectedly ran")

    @asynccontextmanager
    async def client_session(self):
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=self.app),
            base_url=BASE_URL,
            headers={"Authorization": f"Bearer {TOKEN}"},
        ) as http_client:
            async with streamable_http_client(
                f"{BASE_URL}/mcp",
                http_client=http_client,
                terminate_on_close=False,
            ) as (read_stream, write_stream, get_session_id):
                async with ClientSession(read_stream, write_stream) as session:
                    await session.initialize()
                    yield session, get_session_id

    @staticmethod
    def structured(result):
        text = "\n".join(getattr(block, "text", "") for block in result.content)
        if result.isError:
            raise AssertionError(text)
        value = getattr(result, "structuredContent", None)
        if value is None:
            raise AssertionError("tool result must expose structuredContent")
        return value

    async def test_rejects_missing_wrong_and_duplicate_bearer_before_cli(self) -> None:
        cases = (
            ("missing", None),
            ("wrong", [("Authorization", "Bearer wrong-token")]),
            (
                "duplicate",
                [
                    ("Authorization", f"Bearer {TOKEN}"),
                    ("authorization", f"Bearer {TOKEN}"),
                ],
            ),
        )
        request = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "dispatcher_doctor", "arguments": {}},
        }
        with patch.object(self.server.subprocess, "run") as cli_call:
            async with httpx.AsyncClient(
                transport=httpx.ASGITransport(app=self.app), base_url=BASE_URL
            ) as client:
                for case, headers in cases:
                    with self.subTest(case=case):
                        response = await client.post("/mcp", json=request, headers=headers)
                        self.assertEqual(response.status_code, 401)
                        self.assertEqual(response.headers.get("www-authenticate"), "Bearer")
            cli_call.assert_not_called()

    async def test_sdk_schema_matches_stdio_and_stateless_clients_share_disabled_queue(self) -> None:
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
        estimate = {
            "cpu_millis": 10,
            "memory_bytes": 1_048_576,
            "tasks": 2,
            "disk_bytes": 1,
        }
        spec = {
            "label": "HTTP concurrent status check",
            "authorization_ref": "test-task-authorization",
            "argv": [str(self.marker_program)],
            "cwd": str(self.root),
            "env": {},
            "estimate": estimate,
            "limits": estimate,
            "timeout_seconds": 60,
            "exclusive_keys": [],
        }

        async with self.starlette_app.router.lifespan_context(self.starlette_app):
            manager = self.server.mcp.session_manager
            self.assertTrue(manager.stateless)

            async with self.client_session() as (first, first_session_id):
                async with self.client_session() as (second, second_session_id):
                    self.assertIsNone(first_session_id())
                    self.assertIsNone(second_session_id())

                    http_tools = (await first.list_tools()).tools
                    self.assertEqual((await second.list_tools()).tools, http_tools)
                    async with stdio_client(stdio_parameters(self.binary)) as (
                        read_stream,
                        write_stream,
                    ):
                        async with ClientSession(read_stream, write_stream) as stdio_session:
                            await stdio_session.initialize()
                            self.assertEqual((await stdio_session.list_tools()).tools, http_tools)

                    initialized = self.structured(
                        await first.call_tool(
                            "dispatcher_init",
                            {"state_dir": str(self.state_dir), "config": config},
                        )
                    )
                    self.assertEqual(initialized["exit_code"], 0)
                    self.assertFalse(initialized["result"]["config"]["execution_enabled"])

                    submitted = self.structured(
                        await first.call_tool(
                            "dispatcher_submit",
                            {
                                "state_dir": str(self.state_dir),
                                "spec": spec,
                                "request_id": "http-stable-request-1",
                            },
                        )
                    )
                    self.assertEqual(submitted["exit_code"], 0)
                    job_id = int(submitted["result"])

                    first_status, second_status = await asyncio.gather(
                        first.call_tool(
                            "dispatcher_status",
                            {"state_dir": str(self.state_dir), "job_id": job_id},
                        ),
                        second.call_tool(
                            "dispatcher_status",
                            {"state_dir": str(self.state_dir), "job_id": job_id},
                        ),
                    )
                    first_data = self.structured(first_status)
                    second_data = self.structured(second_status)
                    self.assertEqual(first_data, second_data)
                    self.assertEqual(first_data["result"]["phase"], "queued")
                    self.assertEqual(first_data["result"]["request_id"], "http-stable-request-1")

                    disabled_run = await first.call_tool(
                        "dispatcher_run_once", {"state_dir": str(self.state_dir)}
                    )
                    self.assertTrue(disabled_run.isError)
                    error_text = "\n".join(
                        getattr(block, "text", "") for block in disabled_run.content
                    )
                    self.assertIn("execution disabled", error_text)

                    self.assertIsNone(first_session_id())
                    self.assertIsNone(second_session_id())
                    self.assertEqual(manager._server_instances, {})


class CodexServerHTTPTokenFileTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="agent-dispatcher-token-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def token_file(self, name: str, value: str = TOKEN, mode: int = 0o600) -> Path:
        path = self.root / name
        path.write_text(value, encoding="ascii")
        path.chmod(mode)
        return path

    def test_rejects_group_or_world_readable_token_file(self) -> None:
        path = self.token_file("token", mode=0o640)
        with self.assertRaisesRegex(ValueError, "private regular file"):
            serve_http.read_token(path)

    def test_rejects_symlink_token_file(self) -> None:
        target = self.token_file("target")
        link = self.root / "token-link"
        link.symlink_to(target)
        with self.assertRaises(OSError):
            serve_http.read_token(link)

    def test_rejects_nonregular_token_file(self) -> None:
        directory = self.root / "token-directory"
        directory.mkdir(mode=0o700)
        with self.assertRaises((OSError, ValueError)):
            serve_http.read_token(directory)

    def test_accepts_private_token_with_one_trailing_newline(self) -> None:
        self.assertEqual(serve_http.read_token(self.token_file("token", value=TOKEN + "\n")), TOKEN)

    def test_rejects_oversized_token(self) -> None:
        path = self.token_file("token", value="a" * 257)
        with self.assertRaisesRegex(ValueError, "32–256"):
            serve_http.read_token(path)


if __name__ == "__main__":
    unittest.main()
