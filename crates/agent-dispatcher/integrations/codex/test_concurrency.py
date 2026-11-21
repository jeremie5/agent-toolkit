"""MCP tool dispatch stays responsive and bounds CLI work globally."""

import asyncio
import inspect
import threading
import unittest
from unittest.mock import call, patch

from mcp.server.fastmcp.exceptions import ToolError

import server


class DispatcherConcurrencyTests(unittest.IsolatedAsyncioTestCase):
    async def test_pending_wait_yields_so_status_completes_before_wait(self) -> None:
        first_wait_poll = threading.Event()
        pending = {
            "exit_code": 124,
            "result": {"event": "wait_timed_out", "job_id": 1},
        }

        def fake_invoke(state_dir, *args, **kwargs):
            command = args[0]
            if command == "wait":
                self.assertEqual(args[-2:], ("--timeout-seconds", "0"))
                first_wait_poll.set()
                return pending
            return {"exit_code": 0, "result": {"command": command}}

        wait_tool = server.mcp._tool_manager.get_tool("dispatcher_wait")
        self.assertIsNotNone(wait_tool)
        self.assertTrue(wait_tool.is_async)
        self.assertEqual(wait_tool.annotations, server.READ)
        properties = wait_tool.parameters["properties"]
        self.assertEqual(properties["job_id"]["minimum"], 1)
        self.assertEqual(properties["timeout_seconds"]["minimum"], 0)
        self.assertEqual(properties["timeout_seconds"]["maximum"], 30)

        with patch.object(server, "invoke", side_effect=fake_invoke) as invoke:
            wait_task = asyncio.create_task(
                server.mcp._tool_manager.call_tool(
                    "dispatcher_wait",
                    {"state_dir": "/tmp/dispatcher-test", "job_id": 1, "timeout_seconds": 1},
                )
            )
            try:
                self.assertTrue(
                    await asyncio.to_thread(first_wait_poll.wait, timeout=2),
                    "dispatcher_wait did not make its first poll",
                )
                status_result = await asyncio.wait_for(
                    server.mcp._tool_manager.call_tool(
                        "dispatcher_status", {"state_dir": "/tmp/dispatcher-test"}
                    ),
                    timeout=0.75,
                )
                self.assertEqual(status_result["result"]["command"], "status")
                self.assertFalse(wait_task.done(), "the wait completed before its requested deadline")
            except BaseException:
                if not wait_task.done():
                    wait_task.cancel()
                    try:
                        await wait_task
                    except asyncio.CancelledError:
                        pass
                raise

            wait_result = await asyncio.wait_for(wait_task, timeout=2)
            self.assertEqual(wait_result, pending)
            self.assertGreaterEqual(invoke.call_count, 1)
            self.assertTrue(first_wait_poll.is_set())

    async def test_simultaneous_status_calls_share_one_sync_body_slot(self) -> None:
        entered = threading.Event()
        release = threading.Event()
        lock = threading.Lock()
        active = 0
        max_active = 0

        def fake_invoke(state_dir, *args, **kwargs):
            nonlocal active, max_active
            self.assertEqual(args, ("status", "--unfinished"))
            with lock:
                active += 1
                max_active = max(max_active, active)
                entered.set()
            try:
                if not release.wait(timeout=2):
                    raise TimeoutError("test status gate was not released")
                return {"exit_code": 0, "result": {"command": "status"}}
            finally:
                with lock:
                    active -= 1

        loop = asyncio.get_running_loop()
        deadline = loop.time() + 0.3
        ticks = 0

        async def pulse_loop_until_deadline() -> int:
            nonlocal ticks
            while loop.time() < deadline:
                ticks += 1
                await asyncio.sleep(0.01)
            return ticks

        with patch.object(server, "invoke", side_effect=fake_invoke):
            tasks = [
                asyncio.create_task(
                    server.mcp._tool_manager.call_tool(
                        "dispatcher_status", {"state_dir": "/tmp/dispatcher-test"}
                    )
                )
                for _ in range(3)
            ]
            pulse_task = asyncio.create_task(pulse_loop_until_deadline())
            try:
                self.assertTrue(
                    await asyncio.wait_for(asyncio.to_thread(entered.wait, timeout=1), timeout=1.5),
                    "no status sync body entered",
                )
                completed_ticks = await asyncio.wait_for(pulse_task, timeout=1)
                self.assertGreaterEqual(
                    completed_ticks,
                    5,
                    "the event loop stopped while a status sync body was gated",
                )
                with lock:
                    self.assertEqual(active, 1)
                    self.assertEqual(max_active, 1)
            finally:
                release.set()
                if not pulse_task.done():
                    pulse_task.cancel()
                results = await asyncio.wait_for(
                    asyncio.gather(*tasks, return_exceptions=True), timeout=5
                )
                await asyncio.gather(pulse_task, return_exceptions=True)

        self.assertTrue(all(not isinstance(result, BaseException) for result in results), results)

    async def test_wait_busy_slot_returns_native_pending_without_late_cli_call(self) -> None:
        for timeout_seconds, wait_timeout in ((0, 0.5), (1, 1.5)):
            with self.subTest(timeout_seconds=timeout_seconds):
                entered_status = threading.Event()
                release_status = threading.Event()
                wait_calls = []

                def fake_invoke(state_dir, *args, **kwargs):
                    if args[0] == "status":
                        entered_status.set()
                        if not release_status.wait(timeout=3):
                            raise TimeoutError("test status gate was not released")
                        return {"exit_code": 0, "result": {"command": "status"}}
                    if args[0] == "wait":
                        wait_calls.append(args)
                        return {"exit_code": 0, "result": {"outcome": "unexpected"}}
                    raise AssertionError(f"unexpected dispatcher command: {args[0]}")

                with patch.object(server, "invoke", side_effect=fake_invoke):
                    status_task = asyncio.create_task(
                        server.mcp._tool_manager.call_tool(
                            "dispatcher_status", {"state_dir": "/tmp/dispatcher-test"}
                        )
                    )
                    wait_task = None
                    try:
                        self.assertTrue(
                            await asyncio.to_thread(entered_status.wait, timeout=1),
                            "status did not occupy the shared sync body slot",
                        )
                        wait_task = asyncio.create_task(
                            server.mcp._tool_manager.call_tool(
                                "dispatcher_wait",
                                {
                                    "state_dir": "/tmp/dispatcher-test",
                                    "job_id": 12,
                                    "timeout_seconds": timeout_seconds,
                                },
                            )
                        )
                        result = await asyncio.wait_for(wait_task, timeout=wait_timeout)
                        self.assertEqual(
                            result,
                            {
                                "exit_code": 124,
                                "result": {
                                    "event": "wait_timed_out",
                                    "job_id": 12,
                                    "job": None,
                                },
                            },
                        )
                        self.assertEqual(wait_calls, [])
                        self.assertFalse(status_task.done())
                    finally:
                        release_status.set()
                        tasks = [status_task]
                        if wait_task is not None:
                            tasks.append(wait_task)
                        results = await asyncio.wait_for(
                            asyncio.gather(*tasks, return_exceptions=True), timeout=5
                        )

                self.assertEqual(wait_calls, [], "a timed-out wait made a late CLI call")
                self.assertTrue(all(not isinstance(result, BaseException) for result in results), results)

    async def test_nonpending_wait_results_return_unchanged(self) -> None:
        responses = (
            {"exit_code": 0, "result": {"outcome": "succeeded", "job_id": 7}},
            {"exit_code": 130, "result": {"event": "interrupted", "job_id": 7}},
        )

        for response in responses:
            with self.subTest(exit_code=response["exit_code"]):
                with patch.object(server, "invoke", return_value=response) as invoke:
                    result = await server.mcp._tool_manager.call_tool(
                        "dispatcher_wait",
                        {
                            "state_dir": "/tmp/dispatcher-test",
                            "job_id": 7,
                            "timeout_seconds": 30,
                        },
                    )

                invoke.assert_called_once_with(
                    "/tmp/dispatcher-test",
                    "wait",
                    "7",
                    "--timeout-seconds",
                    "0",
                    timeout=10,
                )
                self.assertIs(result, response)

    async def test_wait_retains_last_observed_job_when_final_pending_poll_is_null(self) -> None:
        observed_job = {"id": 11, "phase": "running"}
        first_pending = {
            "exit_code": 124,
            "result": {"event": "wait_timed_out", "job": observed_job},
        }
        final_pending = {
            "exit_code": 124,
            "result": {"event": "wait_timed_out", "job": None},
        }
        clock = [0.0]

        def fake_monotonic() -> float:
            return clock[0]

        async def fake_sleep(seconds: float) -> None:
            clock[0] += seconds

        with (
            patch.object(server, "monotonic", side_effect=fake_monotonic),
            patch.object(server.anyio, "sleep", new=fake_sleep),
            patch.object(server, "invoke", side_effect=[first_pending, final_pending]) as invoke,
        ):
            result = await server.mcp._tool_manager.call_tool(
                "dispatcher_wait",
                {
                    "state_dir": "/tmp/dispatcher-test",
                    "job_id": 11,
                    "timeout_seconds": 2,
                },
            )

        self.assertEqual(
            invoke.call_args_list,
            [
                call(
                    "/tmp/dispatcher-test",
                    "wait",
                    "11",
                    "--timeout-seconds",
                    "0",
                    timeout=10,
                ),
                call(
                    "/tmp/dispatcher-test",
                    "wait",
                    "11",
                    "--timeout-seconds",
                    "0",
                    timeout=10,
                ),
            ],
        )
        self.assertEqual(result["result"]["job"], observed_job)
        self.assertIsNone(final_pending["result"]["job"])

    async def test_zero_timeout_pending_wait_makes_one_poll(self) -> None:
        pending = {"exit_code": 124, "result": {"event": "wait_timed_out", "job_id": 9}}

        with patch.object(server, "invoke", return_value=pending) as invoke:
            result = await server.mcp._tool_manager.call_tool(
                "dispatcher_wait",
                {
                    "state_dir": "/tmp/dispatcher-test",
                    "job_id": 9,
                    "timeout_seconds": 0,
                },
            )

        invoke.assert_called_once_with(
            "/tmp/dispatcher-test",
            "wait",
            "9",
            "--timeout-seconds",
            "0",
            timeout=10,
        )
        self.assertIs(result, pending)

    async def test_sync_and_mcp_calls_preserve_invoke_exceptions(self) -> None:
        self.assertFalse(inspect.iscoroutinefunction(server.dispatcher_status))
        self.assertFalse(inspect.iscoroutinefunction(server.dispatcher_wait))

        def failed_invoke(*args, **kwargs):
            raise RuntimeError("dispatcher failure")

        with patch.object(server, "invoke", side_effect=failed_invoke):
            with self.assertRaisesRegex(RuntimeError, "dispatcher failure"):
                server.dispatcher_status("/tmp/dispatcher-test")

            with self.assertRaisesRegex(ToolError, "dispatcher failure"):
                await server.mcp._tool_manager.call_tool(
                    "dispatcher_status", {"state_dir": "/tmp/dispatcher-test"}
                )

            with self.assertRaisesRegex(ToolError, "dispatcher failure"):
                await server.mcp._tool_manager.call_tool(
                    "dispatcher_wait",
                    {
                        "state_dir": "/tmp/dispatcher-test",
                        "job_id": 1,
                        "timeout_seconds": 30,
                    },
                )


if __name__ == "__main__":
    unittest.main()
