#!/usr/bin/env python3
"""Switch future Codex connections to one bounded, authenticated local MCP service.

Requires an existing validated stdio installation. Does not start queue runners.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import time
import urllib.request

import tomlkit

from register import register


def unit_quote(value: str) -> str:
    if "\n" in value or "\r" in value or "\0" in value:
        raise ValueError("systemd value contains a control character")
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%") + '"'


def service_text(python: Path, adapter: Path, binary: Path, token: Path,
                 port: int, environment: dict) -> str:
    command = " ".join(unit_quote(str(value).replace("$", "$$")) for value in
                       [python, adapter, "--dispatcher", binary, "--token-file", token,
                        "--port", port])
    env = "\n".join("Environment=" + unit_quote(f"{key}={value}")
                    for key, value in environment.items())
    return ("[Unit]\nDescription=Shared local agent-dispatcher MCP adapter\n\n"
            "[Service]\nType=simple\n" + env + "\nExecStart=" + command + "\n"
            "Restart=on-failure\nRestartSec=5\nTimeoutStopSec=50\n"
            "MemoryMax=256M\nMemorySwapMax=0\nCPUQuota=50%\nTasksMax=96\n"
            "UMask=0077\nNoNewPrivileges=yes\n\n[Install]\nWantedBy=default.target\n")


def probe(url: str, token: str):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                       "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                  "clientInfo": {"name": "dispatcher-install", "version": "1"}}}).encode()
    request = urllib.request.Request(url, data=body, headers={
        "Authorization": "Bearer " + token, "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream"})
    with urllib.request.urlopen(request, timeout=2) as response:
        result = json.load(response)
    if result.get("id") != 1 or result.get("result", {}).get("serverInfo", {}).get("name") != "agent-dispatcher":
        raise RuntimeError("shared MCP initialization did not identify the dispatcher adapter")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path,
                        default=Path.home() / ".local/share/agent-dispatcher")
    parser.add_argument("--codex-home", type=Path,
                        default=Path(os.environ.get("CODEX_HOME", Path.home() / ".codex")))
    parser.add_argument("--dispatcher", type=Path, required=True)
    parser.add_argument("--port", type=int, default=18764)
    parser.add_argument("--enable", action="store_true", help="Also start the adapter at user login")
    options = parser.parse_args()
    if not 1 <= options.port <= 65535:
        parser.error("invalid port")
    binary = options.dispatcher.resolve(strict=True)
    runtime = options.runtime.resolve(strict=True)
    python = runtime / "integration-venv/bin/python"
    if not os.access(binary, os.X_OK) or not python.is_file():
        parser.error("existing executable dispatcher and integration venv required")
    config = options.codex_home / "config.toml"
    original = config.read_bytes()
    document = tomlkit.parse(original.decode())
    old_entry = document.get("mcp_servers", {}).get("agent-dispatcher")
    if old_entry is None:
        parser.error("install and validate the stdio integration first")
    unit = Path.home() / ".config/systemd/user/agent-dispatcher-mcp.service"
    if unit.exists():
        parser.error("shared MCP service already installed; inspect it before changing it")
    source = Path(__file__).resolve().parent
    payloads = {name: (source / name).read_bytes() for name in ("server.py", "serve_http.py")}
    digest = hashlib.sha256(b"".join(payloads.values())).hexdigest()
    release = runtime / "http" / digest
    release.mkdir(parents=True, exist_ok=True)
    for name, content in payloads.items():
        destination = release / name
        if destination.exists() and destination.read_bytes() != content:
            raise RuntimeError("content-addressed adapter differs")
        if not destination.exists():
            destination.write_bytes(content)
    token_path = runtime / "http-token"
    # Do not silently replace an existing credential or change another service.
    fd = os.open(token_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC, 0o600)
    token = secrets.token_urlsafe(32)
    with os.fdopen(fd, "w") as stream:
        stream.write(token + "\n")
    environment = dict(old_entry.get("env", {}))
    runtime_dir = os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
    environment.update(XDG_RUNTIME_DIR=runtime_dir,
                       DBUS_SESSION_BUS_ADDRESS=os.environ.get("DBUS_SESSION_BUS_ADDRESS",
                                                               f"unix:path={runtime_dir}/bus"),
                       PYTHONDONTWRITEBYTECODE="1")
    unit.parent.mkdir(parents=True, exist_ok=True)
    backup = runtime / "stdio-config-before-http.toml"
    fd = os.open(backup, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write(original)
    fd = os.open(unit, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC, 0o600)
    with os.fdopen(fd, "w") as stream:
        stream.write(service_text(python, release / "serve_http.py", binary,
                                  token_path, options.port, environment))
    url = f"http://127.0.0.1:{options.port}/mcp"
    try:
        subprocess.run(["systemctl", "--user", "daemon-reload"], check=True)
        subprocess.run(["systemctl", "--user", "start", unit.name], check=True)
        deadline = time.monotonic() + 20
        while True:
            try:
                probe(url, token)
                break
            except Exception:
                if time.monotonic() >= deadline:
                    raise RuntimeError("shared adapter did not pass initialization within 20 seconds") from None
                time.sleep(0.25)
        # Never overwrite an unrelated config edit made while the service starts.
        if config.read_bytes() != original:
            raise RuntimeError("Codex config changed; shared adapter not registered")
        if options.enable:
            subprocess.run(["systemctl", "--user", "enable", unit.name], check=True)
        register(config, {"url": url, "http_headers": {"Authorization": "Bearer " + token}},
                 update=True)
    except Exception:
        subprocess.run(["systemctl", "--user", "stop", unit.name], check=False)
        # Leave the source release, private backup and credential for inspection.
        raise
    print("Shared adapter initialized and registered for future connections.")
    print(f"Service: {unit.name}; endpoint: {url}")
    print(f"Previous configuration retained privately at {backup}")


if __name__ == "__main__":
    main()
