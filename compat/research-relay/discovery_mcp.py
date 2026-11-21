#!/usr/bin/env python3
"""Read-only MCP adapter for Research Relay topic evidence."""

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

from experiment_mcp import MAX_INPUT_BYTES, ToolInputError, parse_json, serve_toolset
from relay import MAX_CONTEXT_LINES, valid_case_claims


TOOL_NAME = "relay_evidence"
MODES = ("legacy", "evidence", "verify", "source", "context", "comparison")
MAX_STRING_LENGTH = 4096
MAX_PINS = 256
MAX_RECOVERY_BYTES = 8192
TIMEOUT_SECONDS = 30

TOOLS = [
    {
        "name": TOOL_NAME,
        "description": "Read a topic finding and its pinned evidence.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "topic": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_STRING_LENGTH,
                },
                "mode": {"type": "string", "enum": list(MODES)},
                "pins": {
                    "type": "array",
                    "maxItems": MAX_PINS,
                    "items": {"type": "integer", "minimum": 1},
                },
                "context_lines": {
                    "type": "integer", "minimum": 0, "maximum": MAX_CONTEXT_LINES, "default": 4,
                    "description": "Context mode only. Original lines on either side of the selected pins.",
                },
                "seen_pins": {
                    "type": "array", "maxItems": MAX_PINS,
                    "items": {"type": "integer", "minimum": 1},
                    "description": "Context mode only. Recheck and omit whole line pins already received.",
                },
                "seen_map": {
                    "type": "string", "pattern": "^[0-9a-f]{64}$",
                    "description": "Pin map printed by the prior lookup. Required with seen_pins.",
                },
                "source_command": {
                    "type": "boolean", "description": "Comparison mode only. Include a direct original-line replay command.",
                },
                "source_witnesses": {
                    "type": "boolean", "description": "Comparison mode only. Include the original lines read during verification.",
                },
                "case_rows": {
                    "type": "boolean", "description": "Comparison mode only. Return each case's exact values and citations together as JSON.",
                },
                "structured": {
                    "type": "boolean", "description": "Comparison mode only. Return structured values and original file-line citations.",
                },
                "case_claims": {
                    "type": "object", "description": "Comparison mode only. Check numeric draft values by case and return discrepancies.",
                    "additionalProperties": {
                        "type": "object", "additionalProperties": False,
                        "properties": {key: {"type": "string"} for key in ("control_response", "last_pass", "first_fail")},
                    },
                },
            },
            "required": ["topic", "mode"],
            "additionalProperties": False,
        },
        "annotations": {
            "readOnlyHint": True,
            "destructiveHint": False,
            "idempotentHint": True,
            "openWorldHint": False,
        },
    }
]


def _pin_list(arguments, key):
    if key not in arguments:
        return None
    numbers = arguments[key]
    if not isinstance(numbers, list):
        raise ToolInputError(f"{key} must be an array of positive integers")
    if len(numbers) > MAX_PINS:
        raise ToolInputError(f"{key} has more than {MAX_PINS} items")
    for index, number in enumerate(numbers):
        if type(number) is not int or number < 1:
            raise ToolInputError(f"{key}[{index}] must be a positive integer")
    return numbers


def _validate_arguments(name, arguments):
    if name != TOOL_NAME:
        raise ToolInputError(f"unknown tool: {name}")
    if not isinstance(arguments, dict):
        raise ToolInputError("tool arguments must be a JSON object")
    context_arguments = {"context_lines", "seen_pins", "seen_map"}
    source_options = {"source_command", "source_witnesses", "case_rows", "structured"}
    extra = set(arguments) - {"topic", "mode", "pins", "case_claims"} - context_arguments - source_options
    if extra:
        raise ToolInputError(f"unexpected argument: {sorted(extra)[0]}")
    missing = {"topic", "mode"} - set(arguments)
    if missing:
        raise ToolInputError(f"missing required argument: {sorted(missing)[0]}")

    topic = arguments["topic"]
    if not isinstance(topic, str):
        raise ToolInputError("topic must be a string")
    if not topic.strip():
        raise ToolInputError("topic must not be empty")
    if len(topic) > MAX_STRING_LENGTH:
        raise ToolInputError(f"topic exceeds {MAX_STRING_LENGTH} characters")
    try:
        topic.encode("utf-8")
    except UnicodeEncodeError:
        raise ToolInputError("topic contains invalid Unicode") from None

    mode = arguments["mode"]
    if not isinstance(mode, str) or mode not in MODES:
        raise ToolInputError("mode must be one of: " + ", ".join(MODES))

    pins = _pin_list(arguments, "pins")
    if pins is not None and mode in ("legacy", "comparison"):
        raise ToolInputError(f"pins are not supported in {mode} mode")
    if mode != "context" and context_arguments.intersection(arguments):
        raise ToolInputError("context_lines, seen_pins and seen_map require context mode")
    radius = arguments.get("context_lines", 4)
    if type(radius) is not int or not 0 <= radius <= MAX_CONTEXT_LINES:
        raise ToolInputError(f"context_lines must be an integer from 0 to {MAX_CONTEXT_LINES}")
    seen = _pin_list(arguments, "seen_pins")
    seen_map = arguments.get("seen_map")
    if seen or "seen_map" in arguments:
        if not isinstance(seen_map, str) or not re.fullmatch("[0-9a-f]{64}", seen_map):
            raise ToolInputError("seen_map must be the pin map from the previous lookup")
    for option in source_options.intersection(arguments):
        if mode != "comparison" or type(arguments[option]) is not bool:
            raise ToolInputError(f"{option} must be a boolean in comparison mode")
    source_flags = ["--" + option.replace("_", "-") for option in sorted(source_options) if arguments.get(option)]
    if "case_claims" in arguments:
        claims = arguments["case_claims"]
        if mode != "comparison" or source_flags or not valid_case_claims(claims):
            raise ToolInputError("case_claims requires comparison mode, no other output options, and decimal strings")
        payload = json.dumps(claims, ensure_ascii=True, separators=(",", ":"))
        if len(payload) > MAX_RECOVERY_BYTES:
            raise ToolInputError(f"case_claims exceeds {MAX_RECOVERY_BYTES} bytes")
        source_flags.append(f"--case-claims={payload}")
    return topic, mode, pins, radius, seen, seen_map, source_flags


def _absolute_alias(value, name):
    # Keep the final symlink name: relay.py uses argv[0]'s basename to select
    # the read-only recovery entry point.
    path = Path(value).expanduser()
    if not path.is_absolute():
        path = Path.cwd() / path
    path = Path(os.path.abspath(path))
    if not path.is_file():
        raise ToolInputError(f"{name} must name an existing CLI file")
    return str(path)


def _profile_path(value):
    path = Path(value).expanduser()
    try:
        return path.resolve(strict=True)
    except OSError as exc:
        raise ToolInputError(f"profile is unavailable: {exc}") from None


def _profile_db_root(profile_path):
    try:
        profile = parse_json(profile_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, ValueError) as exc:
        raise ToolInputError(f"cannot read recovery profile: {exc}") from None
    if not isinstance(profile, dict) or not {"db", "root"} <= set(profile) <= {
        "db", "root", "references"
    }:
        raise ToolInputError("recovery profile requires db and root paths")
    for key in ("db", "root"):
        if not isinstance(profile[key], str) or not profile[key].strip():
            raise ToolInputError(f"recovery profile {key} must be a nonempty path")
    if "references" in profile and not isinstance(profile["references"], dict):
        raise ToolInputError("profile references must map finding IDs to pinned excerpts")
    return profile_path.parent / profile["db"], profile_path.parent / profile["root"]


def _run(argv, *, label, env=None):
    try:
        completed = subprocess.run(
            argv,
            capture_output=True,
            timeout=TIMEOUT_SECONDS,
            check=False,
            env=env,
        )
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"{label} timed out after {TIMEOUT_SECONDS} seconds") from None
    except (OSError, UnicodeError) as exc:
        raise RuntimeError(f"{label} could not run: {exc}") from None
    if completed.returncode != 0:
        detail = completed.stderr.decode("utf-8", errors="replace").strip()
        detail = detail.replace("\r", " ").replace("\n", " ")
        message = f"{label} exited with status {completed.returncode}"
        if detail:
            message += f": {detail[:500]}"
        raise RuntimeError(message)
    try:
        return completed.stdout.decode("utf-8")
    except UnicodeDecodeError:
        raise RuntimeError(f"{label} returned non-UTF-8 output") from None


def _invoke_factory(profile_path, relay_path, recover_path):
    def invoke(name, arguments):
        topic, mode, pins, radius, seen, seen_map, source_flags = _validate_arguments(name, arguments)
        if mode == "legacy":
            db_path, root_path = _profile_db_root(profile_path)
            command = [
                relay_path,
                f"--db={db_path}",
                f"--root={root_path}",
                "find",
                f"--topic={topic}",
            ]
            return _run(command, label="Research Relay find")

        view_flag = {
            "evidence": "--evidence",
            "verify": "--verify",
            "source": "--source-lines",
            "context": f"--context={radius}",
            "comparison": "--comparison",
        }[mode]
        command = [
            recover_path,
            str(profile_path),
            f"--topic={topic}",
            view_flag,
            f"--max-bytes={MAX_RECOVERY_BYTES}",
        ]
        if mode == "source":
            command.append("--full")
        for pin in pins or ():
            command.append(f"--pin={pin}")
        for pin in seen or ():
            command.append(f"--seen-pin={pin}")
        if seen_map:
            command.append(f"--seen-map={seen_map}")
        command.extend(source_flags)

        env = os.environ.copy()
        env.pop("CODEX_THREAD_ID", None)
        env.pop("XDG_RUNTIME_DIR", None)
        result = _run(command, label="Research Relay recovery", env=env)
        if "--structured" in source_flags:
            result = parse_json(result)
            if not isinstance(result, dict):
                raise RuntimeError("structured comparison did not return an object")
        return result

    return invoke


def _compact_json(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def _encode(payload, is_error=False):
    if isinstance(payload, dict) and not is_error:
        return {"content": [{"type": "text", "text": "Verified comparison in structuredContent."}],
                "structuredContent": payload, "isError": False}
    text = payload if isinstance(payload, str) else _compact_json(payload)
    return {"content": [{"type": "text", "text": text}], "isError": bool(is_error)}


def _read_direct_arguments():
    text = sys.stdin.read(MAX_INPUT_BYTES + 1)
    if len(text.encode("utf-8")) > MAX_INPUT_BYTES:
        raise ToolInputError("input exceeds 4 MiB")
    try:
        value = parse_json(text)
    except (json.JSONDecodeError, ValueError) as exc:
        raise ToolInputError(f"invalid JSON input: {exc}") from None
    if not isinstance(value, dict):
        raise ToolInputError("input must be one JSON object")
    return value


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", help="reader profile JSON")
    parser.add_argument("--relay", help="installed research-relay CLI alias")
    parser.add_argument("--recover", help="installed research-relay-recover CLI alias")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--call", action="store_true", help="read tool arguments as JSON from stdin")
    mode.add_argument("--mcp-result", action="store_true", help="return the MCP tool result for one JSON argument object")
    mode.add_argument("--describe", action="store_true", help="print the tool definition as JSON")
    args = parser.parse_args(argv)
    if args.describe:
        print(_compact_json(TOOLS[0]))
        return 0
    if not (args.profile and args.relay and args.recover):
        parser.error("--profile, --relay and --recover are required")

    try:
        profile_path = _profile_path(args.profile)
        relay_path = _absolute_alias(args.relay, "--relay")
        recover_path = _absolute_alias(args.recover, "--recover")
        invoke = _invoke_factory(profile_path, relay_path, recover_path)
        if args.mcp_result:
            print(_compact_json(_encode(invoke(TOOL_NAME, _read_direct_arguments()))))
            return 0
        if args.call:
            payload = invoke(TOOL_NAME, _read_direct_arguments())
            sys.stdout.write(payload if isinstance(payload, str) else _compact_json(payload) + "\n")
            sys.stdout.flush()
            return 0
        return serve_toolset(TOOLS, invoke, encode=_encode, server_name="research-relay-discovery")
    except Exception as exc:
        message = str(exc).strip().replace("\r", " ").replace("\n", " ") or type(exc).__name__
        if args.mcp_result:
            print(_compact_json(_encode(message[:500], is_error=True)))
        elif args.call:
            sys.stdout.write(_compact_json({"error": message[:500]}) + "\n")
            sys.stdout.flush()
        else:
            sys.stderr.write(f"research-relay discovery MCP: {message[:500]}\n")
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
