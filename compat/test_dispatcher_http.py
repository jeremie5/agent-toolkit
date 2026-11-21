import json
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
import unittest

from dispatcher_http import BridgeError, PROTOCOL, forward


class BridgeTests(unittest.TestCase):
    def test_forward_does_not_replay_failed_submission(self):
        calls = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append((message["method"], self.headers["Authorization"], message.get("params")))
                if message["method"] == "initialize":
                    data = json.dumps({"id": 1, "result": {"protocolVersion": PROTOCOL}}).encode()
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(data)
                elif message["method"] == "notifications/initialized":
                    self.send_response(202)
                    self.end_headers()
                else:
                    self.send_response(503)
                    self.end_headers()

        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            worker = Thread(target=server.serve_forever, daemon=True)
            worker.start()
            params = {"name": "dispatcher_submit", "arguments": {"request_id": "test"}}
            try:
                with self.assertRaisesRegex(BridgeError, "503"):
                    forward({"method": "tools/call", "params": params},
                            f"http://127.0.0.1:{server.server_port}/mcp", "Bearer fixture")
            finally:
                server.shutdown()
                worker.join()
        self.assertEqual([method for method, _, _ in calls],
                         ["initialize", "notifications/initialized", "tools/call"])
        self.assertTrue(all(auth == "Bearer fixture" for _, auth, _ in calls))
        self.assertEqual(calls[-1][2], params)

    def test_rejects_remote_destination_and_unlisted_tool_before_connecting(self):
        with self.assertRaises(BridgeError):
            forward({"method": "tools/list"}, "http://192.0.2.1/mcp", "Bearer fixture")
        with self.assertRaises(BridgeError):
            forward({"method": "tools/call", "params": {"name": "dispatcher_run_exact_once"}},
                    "http://127.0.0.1:1/mcp", "Bearer fixture")


if __name__ == "__main__":
    unittest.main()
