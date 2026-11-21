"""Update one MCP entry while preserving TOML comments and unknown settings."""

import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile

import tomlkit


_HTTP_URL = re.compile(r"http://127\.0\.0\.1:([0-9]{1,5})/mcp\Z")
_BEARER_AUTHORIZATION = re.compile(
    r"(?i:Bearer)[ \t]+[A-Za-z0-9\-._~+/]+=*\Z"
)
_STDIO_KEYS = ("command", "args", "env")
_HTTP_KEYS = ("url", "http_headers")
_LEGACY_HTTP_KEYS = (
    "url", "http_headers", "env_http_headers", "http_headers_helper",
    "bearer_token_env_var", "oauth", "auth",
)


def _validate_settings(settings):
    """Validate the selected transport before touching the Codex config."""
    if not isinstance(settings, dict):
        raise ValueError("registration settings must be an object")

    has_http = any(key in settings for key in _HTTP_KEYS)
    has_stdio = any(key in settings for key in _STDIO_KEYS)
    if has_http and has_stdio:
        raise ValueError("registration settings must select only one transport")

    if has_http:
        if not all(key in settings for key in _HTTP_KEYS):
            raise ValueError("HTTP registration requires url and http_headers")
        url = settings["url"]
        if not isinstance(url, str):
            raise ValueError("HTTP url must be a string")
        match = _HTTP_URL.fullmatch(url)
        if match is None or not 1 <= int(match.group(1)) <= 65535:
            raise ValueError("HTTP url must be http://127.0.0.1:<port>/mcp")

        headers = settings["http_headers"]
        if not isinstance(headers, dict):
            raise ValueError("HTTP headers must be an object of string values")
        authorization = None
        names = set()
        for key, value in headers.items():
            if not isinstance(key, str) or not key or "\r" in key or "\n" in key:
                raise ValueError("HTTP header names must be nonempty strings")
            if not isinstance(value, str) or "\r" in value or "\n" in value:
                raise ValueError("HTTP header values must be strings without line breaks")
            normalized = key.casefold()
            if normalized in names:
                raise ValueError("HTTP header names must be unique")
            names.add(normalized)
            if normalized == "authorization":
                authorization = value
        if authorization is None or not _BEARER_AUTHORIZATION.fullmatch(authorization):
            raise ValueError("HTTP headers require a nonempty Authorization Bearer value")
        return "http"

    if not all(key in settings for key in _STDIO_KEYS):
        raise ValueError("stdio registration requires command, args, and env")
    command = settings["command"]
    args = settings["args"]
    env = settings["env"]
    if not isinstance(command, str) or not command:
        raise ValueError("stdio command must be a nonempty string")
    if not isinstance(args, list) or any(not isinstance(arg, str) for arg in args):
        raise ValueError("stdio args must be a list of strings")
    if not isinstance(env, dict) or any(
        not isinstance(key, str) or not key or not isinstance(value, str)
        for key, value in env.items()
    ):
        raise ValueError("stdio env must be an object of string values")
    return "stdio"


def register(path: Path, settings: dict, *, update=False, check=False):
    transport = _validate_settings(settings)
    # Follow managed dotfile links rather than replacing the symlink itself.
    path = path.resolve()
    if check:
        return _register(path, settings, transport=transport, update=update, check=True)
    path.parent.mkdir(parents=True, exist_ok=True)
    # Serialize this installer's writers. External editors do not share this lock;
    # the content comparison below detects edits observed before replacement.
    lock = path.with_name(f".{path.name}.agent-dispatcher-install.lock")
    with os.fdopen(os.open(lock, os.O_CREAT | os.O_RDWR | os.O_CLOEXEC, 0o600), "a") as stream:
        fcntl.flock(stream, fcntl.LOCK_EX)
        return _register(path, settings, transport=transport, update=update)


def _register(path: Path, settings: dict, *, transport, update=False, check=False):
    previous = path.read_text() if path.exists() else ""
    document = tomlkit.parse(previous)
    servers = document.get("mcp_servers")
    if servers is None:
        servers = tomlkit.table()
        document["mcp_servers"] = servers
    entry = servers.get("agent-dispatcher")
    if entry is not None and not update:
        raise ValueError("agent-dispatcher MCP already registered; inspect it before --update")
    if check:
        return
    if entry is None:
        entry = tomlkit.table()
        servers["agent-dispatcher"] = entry
    # A transport replacement must not retain incompatible HTTP wiring.
    for key in _LEGACY_HTTP_KEYS:
        if key in entry:
            del entry[key]
    # Preserve existing approval, enabled-tools, timeouts, and other user policy.
    if transport == "stdio":
        entry["command"] = settings["command"]
        entry["args"] = settings["args"]
        if "env" not in entry:
            entry["env"] = tomlkit.table()
        for key, value in settings["env"].items():
            entry["env"][key] = value
    else:
        for key in _STDIO_KEYS:
            if key in entry:
                del entry[key]
        entry["url"] = settings["url"]
        headers = tomlkit.inline_table()
        for key, value in settings["http_headers"].items():
            headers[key] = value
        entry["http_headers"] = headers
    rendered = tomlkit.dumps(document)
    path.parent.mkdir(parents=True, exist_ok=True)
    mode = (
        0o600 if transport == "http"
        else stat.S_IMODE(path.stat().st_mode) if path.exists()
        else 0o600
    )
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent,
                                         prefix="agent-dispatcher-install-", delete=False) as stream:
            temporary = Path(stream.name)
            os.fchmod(stream.fileno(), mode)
            stream.write(rendered)
            stream.flush()
            os.fsync(stream.fileno())
        # Detect an external edit observed before replacing the file.
        current = path.read_text() if path.exists() else ""
        if current != previous:
            raise RuntimeError("Codex config changed during installation; retry")
        temporary.replace(path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=Path)
    parser.add_argument("--update", action="store_true")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    register(args.config, json.load(sys.stdin), update=args.update, check=args.check)
