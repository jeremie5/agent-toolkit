"""Forward one tool request to the existing stateless Dispatcher MCP over loopback."""

import http.client
import ipaddress
import json
import os
import sys
from urllib.parse import urlsplit

# Exact-job admission and reservation release require separate opt-in.
TOOLS = frozenset({
    "dispatcher_doctor", "dispatcher_init", "dispatcher_status", "dispatcher_submit",
    "dispatcher_wait", "dispatcher_ack", "dispatcher_cancel", "dispatcher_run_once",
    "dispatcher_reconcile", "dispatcher_logs", "dispatcher_usage",
})
PROTOCOL = "2025-06-18"
MAX_INPUT = 2 * 1024 * 1024
MAX_RESULT = 16 * 1024 * 1024


class BridgeError(Exception):
    pass


def forward(request, endpoint, authorization):
    if not isinstance(request, dict):
        raise BridgeError("Expected an MCP request")
    method = request.get("method")
    params = request.get("params", {})
    if method not in ("tools/list", "tools/call") or not isinstance(params, dict):
        raise BridgeError("Unsupported Dispatcher request")
    if method == "tools/call" and params.get("name") not in TOOLS:
        raise BridgeError("Unknown Dispatcher tool")
    url = urlsplit(endpoint)
    if (url.scheme not in ("http", "https") or not url.hostname or url.username is not None
            or url.password is not None or url.query or url.fragment):
        raise BridgeError("Expected a loopback Dispatcher endpoint")
    if url.hostname != "localhost" and not ipaddress.ip_address(url.hostname).is_loopback:
        raise BridgeError("Expected a loopback Dispatcher endpoint")
    if not authorization:
        raise BridgeError("Missing Dispatcher authorization")

    transport = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
    connection = transport(url.hostname, url.port, timeout=60)
    headers = {"Accept": "application/json, text/event-stream", "Content-Type": "application/json",
               "Authorization": authorization}

    def send(message):
        connection.request("POST", url.path or "/", json.dumps(dict(message, jsonrpc="2.0")), headers)
        response = connection.getresponse()
        if not 200 <= response.status < 300:
            raise BridgeError(f"Dispatcher HTTP status {response.status}")
        body = response.read(MAX_RESULT + 1)
        if len(body) > MAX_RESULT:
            raise BridgeError("Dispatcher response exceeded the size limit")
        if "id" not in message:
            return None
        payload = json.loads(body)
        if (not isinstance(payload, dict) or payload.get("id") != message["id"]
                or not isinstance(payload.get("result"), dict)):
            raise BridgeError("Dispatcher returned an invalid response or RPC error")
        return payload["result"]

    try:
        init = send({"id": 1, "method": "initialize", "params": {
            "protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "agent-toolkit", "version": "0.1.0"}}})
        if init.get("protocolVersion") != PROTOCOL:
            raise BridgeError("Dispatcher protocol version mismatch")
        headers["MCP-Protocol-Version"] = PROTOCOL
        send({"method": "notifications/initialized"})
        result = send({"id": 2, "method": method, "params": params})
        if method == "tools/list":
            if not isinstance(result.get("tools"), list):
                raise BridgeError("Dispatcher returned an invalid tool list")
            result["tools"] = [t for t in result["tools"] if t.get("name") in TOOLS]
        return result
    finally:
        connection.close()


def main():
    try:
        raw = sys.stdin.buffer.read(MAX_INPUT + 1)
        if len(raw) > MAX_INPUT:
            raise BridgeError("Dispatcher input exceeded the size limit")
        request = json.loads(raw)
        reply = forward(request, os.environ["AGENT_DISPATCHER_URL"],
                        os.environ["AGENT_DISPATCHER_AUTHORIZATION"])
    except (OSError, ValueError, KeyError, TypeError, http.client.HTTPException, BridgeError) as error:
        # A transport failure may follow execution. Never replay the operation.
        detail = str(error) if isinstance(error, BridgeError) else "Dispatcher connection or input error"
        print(json.dumps({"isError": True, "content": [{"type": "text", "text": detail}]}))
        return 1
    print(json.dumps(reply, separators=(",", ":"), ensure_ascii=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
