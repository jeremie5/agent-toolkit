"""Usage MCP forwarding preserves native response values without mutation."""

from copy import deepcopy
import inspect
import unittest
from unittest.mock import patch

import server


class DispatcherUsageTests(unittest.TestCase):
    def test_exact_job_usage_forwards_response_unchanged_without_payload(self) -> None:
        state_dir = "/tmp/agent-dispatcher-usage-test"
        job_id = 42
        response = {
            "exit_code": 0,
            "result": {
                "format": "agent-dispatcher.usage.v1",
                "status": "available",
                "memory_peak_bytes": 0,
                "memory_swap_peak_bytes": None,
                "cpu_usage_ns": 0,
                "optional_metric": None,
            },
        }
        expected = deepcopy(response)

        self.assertFalse(inspect.iscoroutinefunction(server.dispatcher_usage))
        with patch.object(server, "invoke", return_value=response) as invoke:
            result = server.dispatcher_usage(state_dir, job_id)

        invoke.assert_called_once_with(state_dir, "usage", str(job_id))
        self.assertIs(result, response)
        self.assertEqual(result, expected)
        self.assertEqual(result["result"]["memory_peak_bytes"], 0)
        self.assertEqual(result["result"]["cpu_usage_ns"], 0)
        self.assertIsNone(result["result"]["memory_swap_peak_bytes"])
        self.assertIsNone(result["result"]["optional_metric"])


if __name__ == "__main__":
    unittest.main()
