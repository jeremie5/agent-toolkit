#!/usr/bin/env python3
"""Share the existing MCP adapter over authenticated loopback Streamable HTTP."""

import argparse
import hmac
import os
from pathlib import Path
import stat

import uvicorn
from starlette.responses import PlainTextResponse

import server


class BearerAuth:
    """Authenticate every HTTP request before the SDK processes its body."""

    def __init__(self, app, token: str):
        self.app = app
        self.expected = ("Bearer " + token).encode("ascii")

    async def __call__(self, scope, receive, send):
        if scope["type"] == "http":
            values = [value for name, value in scope["headers"]
                      if name.lower() == b"authorization"]
            if len(values) != 1 or not hmac.compare_digest(values[0], self.expected):
                response = PlainTextResponse("Unauthorized", status_code=401,
                                             headers={"WWW-Authenticate": "Bearer"})
                await response(scope, receive, send)
                return
        await self.app(scope, receive, send)


def read_token(path: Path) -> str:
    """Only accept a private, owner-controlled regular file; never log its value."""
    fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "r", encoding="ascii") as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                or stat.S_IMODE(info.st_mode) & 0o077):
            raise ValueError("token file must be a private regular file owned by this user")
        raw = stream.read(258)
        token = raw.removesuffix("\n")
    if not 32 <= len(token) <= 256 or not all(
            char.isascii() and (char.isalnum() or char in "-_") for char in token):
        raise ValueError("token must contain 32–256 URL-safe ASCII characters")
    return token


def create_app(token: str):
    # The tools are stateless CLI calls with explicit queue paths. SDK stateless
    # mode avoids retaining a transport session for every connected chat.
    server.mcp.settings.stateless_http = True
    server.mcp.settings.json_response = True
    return BearerAuth(server.mcp.streamable_http_app(), token)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dispatcher", required=True, type=Path)
    parser.add_argument("--token-file", required=True, type=Path)
    parser.add_argument("--port", type=int, default=18764)
    options = parser.parse_args()
    if not 1 <= options.port <= 65535:
        parser.error("--port must be between 1 and 65535")
    binary = options.dispatcher
    if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("--dispatcher must be an existing absolute executable path")
    try:
        token = read_token(options.token_file)
    except (OSError, ValueError, UnicodeError):
        parser.error("--token-file must contain a valid private bearer token")
    server.DISPATCHER = str(binary)
    # Bound simultaneous HTTP tasks, including long polling. Saturation returns
    # 503 before admission; a client must still treat lost mutation replies as
    # uncertain, just as with the stdio adapter. No automatic retry is added.
    uvicorn.run(create_app(token), host="127.0.0.1", port=options.port,
                access_log=False, log_level="warning", limit_concurrency=16,
                timeout_keep_alive=5, timeout_graceful_shutdown=45)


if __name__ == "__main__":
    main()
