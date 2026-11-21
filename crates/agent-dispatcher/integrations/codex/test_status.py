"""Status MCP helpers forward filtering to the dispatcher CLI unchanged."""

from copy import deepcopy
import inspect
import unittest
from unittest.mock import patch

import server


class DispatcherStatusTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state_dir = "/tmp/agent-dispatcher-status-test"

    @staticmethod
    def job(job_id: int, phase: str, **fields):
        return {"id": job_id, "phase": phase, **fields}

    def test_default_queue_status_forwards_unfinished_filter_without_mutation(self) -> None:
        response = {
            "exit_code": 0,
            "result": {
                "jobs": [
                    self.job(1, "queued", spec={"argv": ["queued"]}),
                    self.job(2, "running", blocked_reason="capacity reservation retained"),
                ],
                "queue_generation": 17,
            },
        }
        expected = deepcopy(response)

        self.assertFalse(inspect.iscoroutinefunction(server.dispatcher_status))
        with patch.object(server, "invoke", return_value=response) as invoke:
            result = server.dispatcher_status(self.state_dir)

        invoke.assert_called_once_with(self.state_dir, "status", "--unfinished")
        self.assertIs(result, response)
        self.assertEqual(result, expected)

    def test_include_completed_forwards_full_queue_response_unchanged(self) -> None:
        response = {
            "exit_code": 0,
            "result": {
                "jobs": [
                    self.job(1, "queued"),
                    self.job(2, "succeeded", completion={"outcome": "success", "id": "done-2"}),
                ],
                "queue_generation": 4,
            },
        }
        expected = deepcopy(response)

        with patch.object(server, "invoke", return_value=response) as invoke:
            result = server.dispatcher_status(self.state_dir, include_completed=True)

        invoke.assert_called_once_with(self.state_dir, "status")
        self.assertIs(result, response)
        self.assertEqual(result, expected)

    def test_exact_job_status_forwards_full_completion_record_unchanged(self) -> None:
        job_id = 42
        response = {
            "exit_code": 0,
            "result": self.job(
                job_id,
                "succeeded",
                completion={"outcome": "success", "id": "done-42"},
                blocked_reason=None,
                spec={"argv": ["/opt/job"]},
            ),
        }
        expected = deepcopy(response)

        with patch.object(server, "invoke", return_value=response) as invoke:
            result = server.dispatcher_status(self.state_dir, job_id=job_id)

        invoke.assert_called_once_with(self.state_dir, "status", str(job_id))
        self.assertIs(result, response)
        self.assertEqual(result, expected)
        self.assertEqual(result["result"]["completion"], {"outcome": "success", "id": "done-42"})
        self.assertIsNone(result["result"]["blocked_reason"])


if __name__ == "__main__":
    unittest.main()
