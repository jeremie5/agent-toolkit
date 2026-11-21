#!/usr/bin/env python3
"""Stdio MCP and direct-call interface for Research Relay experiment lineage."""

import argparse
import json
import math
import sys
from pathlib import Path

from experiment_history import diff, history, rebase
from experiment_store import Store


PROTOCOL_VERSION = "2024-11-05"
SUPPORTED_PROTOCOL_VERSIONS = {PROTOCOL_VERSION, "2025-03-26", "2025-06-18"}
SERVER_VERSION = "1.0.0"
MAX_INPUT_BYTES = 4 * 1024 * 1024
MAX_STRING_LENGTH = 4096
MAX_ARRAY_ITEMS = 256
MAX_OBJECT_ITEMS = 256
DEFAULT_LIMIT = 20
MAX_LIMIT = 100


def _string_schema():
    return {"type": "string", "minLength": 1, "maxLength": MAX_STRING_LENGTH}


def _strings_schema():
    return {
        "type": "array",
        "maxItems": MAX_ARRAY_ITEMS,
        "items": _string_schema(),
    }


def _tool(name, description, properties, required, read_only):
    return {
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": False,
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": False,
            "idempotentHint": read_only,
            "openWorldHint": False,
        },
    }


_JSON_OBJECT = {"type": "object", "maxProperties": MAX_OBJECT_ITEMS}
_LIMIT_SCHEMA = {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT}
TOOLS = [
    _tool(
        "experiment_commit",
        "Create a setup revision from a parent and a settings delta.",
        {
            "parent": {"type": ["string", "null"], "maxLength": MAX_STRING_LENGTH},
            "set": _JSON_OBJECT,
            "unset": _strings_schema(),
            "requires": _strings_schema(),
        },
        ["set"],
        False,
    ),
    _tool(
        "experiment_checkout",
        "Resolve a revision to its effective setup.",
        {"revision": _string_schema()},
        ["revision"],
        True,
    ),
    _tool(
        "experiment_diff",
        "Compare one revision with a base revision.",
        {
            "revision": _string_schema(),
            "base": {"type": ["string", "null"], "maxLength": MAX_STRING_LENGTH},
        },
        ["revision"],
        True,
    ),
    _tool(
        "experiment_results",
        "List results recorded for the setup resolved by a revision.",
        {"revision": _string_schema(), "limit": _LIMIT_SCHEMA},
        ["revision"],
        True,
    ),
    _tool(
        "experiment_record",
        "Record a result verdict, metrics, and pinned evidence references.",
        {
            "revision": _string_schema(),
            "verdict": _string_schema(),
            "metrics": _JSON_OBJECT,
            "refs": _strings_schema(),
        },
        ["revision", "verdict", "metrics", "refs"],
        False,
    ),
    _tool(
        "experiment_rebase",
        "Plan or apply a rebase of a revision lineage.",
        {
            "base": _string_schema(),
            "tip": _string_schema(),
            "onto": _string_schema(),
            "apply": {"type": "boolean"},
        },
        ["base", "tip", "onto"],
        False,
    ),
    _tool(
        "experiment_log",
        "Read revision history from a lineage head.",
        {"head": _string_schema(), "limit": _LIMIT_SCHEMA},
        ["head"],
        True,
    ),
    _tool(
        "experiment_heads",
        "List current leaf revisions.",
        {"limit": _LIMIT_SCHEMA},
        [],
        True,
    ),
]
_TOOL_BY_NAME = {item["name"]: item for item in TOOLS}


class ToolInputError(ValueError):
    """A concise, user-correctable tool argument error."""


def compact_json(value):
    return json.dumps(
        value,
        ensure_ascii=True,
        separators=(",", ":"),
        sort_keys=True,
        allow_nan=False,
    )


def _json_object(pairs):
    result = {}
    for key, value in pairs:
        try:
            key.encode("utf-8")
        except UnicodeEncodeError:
            raise ValueError("invalid Unicode in JSON object key") from None
        if key in result:
            raise ValueError("duplicate JSON object key")
        result[key] = value
    return result


def _reject_constant(_value):
    raise ValueError("non-finite JSON numbers are not supported")


def _finite_float(value):
    number = float(value)
    if not math.isfinite(number):
        raise ValueError("non-finite JSON numbers are not supported")
    return number


def parse_json(text):
    return json.loads(
        text,
        object_pairs_hook=_json_object,
        parse_constant=_reject_constant,
        parse_float=_finite_float,
    )


def _validate_json_value(value, path="value", depth=0):
    if depth > 64:
        raise ToolInputError(f"{path} is nested too deeply")
    if value is None or isinstance(value, (str, bool, int)):
        if isinstance(value, str):
            try:
                value.encode("utf-8")
            except UnicodeEncodeError:
                raise ToolInputError(f"{path} contains invalid Unicode") from None
            if len(value) > MAX_STRING_LENGTH:
                raise ToolInputError(f"{path} contains a string longer than {MAX_STRING_LENGTH} characters")
        return
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ToolInputError(f"{path} must contain only finite JSON numbers")
        return
    if isinstance(value, list):
        if len(value) > MAX_ARRAY_ITEMS:
            raise ToolInputError(f"{path} has more than {MAX_ARRAY_ITEMS} items")
        for index, item in enumerate(value):
            _validate_json_value(item, f"{path}[{index}]", depth + 1)
        return
    if isinstance(value, dict):
        if len(value) > MAX_OBJECT_ITEMS:
            raise ToolInputError(f"{path} has more than {MAX_OBJECT_ITEMS} properties")
        for key, item in value.items():
            if not isinstance(key, str):
                raise ToolInputError(f"{path} has a non-string key")
            if len(key) > MAX_STRING_LENGTH:
                raise ToolInputError(f"{path} has a key longer than {MAX_STRING_LENGTH} characters")
            _validate_json_value(item, f"{path}.{key}", depth + 1)
        return
    raise ToolInputError(f"{path} is not a JSON value")


def _validate_string(value, name, allow_empty=False):
    if not isinstance(value, str):
        raise ToolInputError(f"{name} must be a string")
    if len(value) > MAX_STRING_LENGTH:
        raise ToolInputError(f"{name} exceeds {MAX_STRING_LENGTH} characters")
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        raise ToolInputError(f"{name} contains invalid Unicode") from None
    if not allow_empty and not value.strip():
        raise ToolInputError(f"{name} must not be empty")
    return value


def _validate_strings(value, name):
    if not isinstance(value, list):
        raise ToolInputError(f"{name} must be an array of strings")
    if len(value) > MAX_ARRAY_ITEMS:
        raise ToolInputError(f"{name} has more than {MAX_ARRAY_ITEMS} items")
    return [_validate_string(item, f"{name}[{index}]") for index, item in enumerate(value)]


def _validate_object(value, name):
    if not isinstance(value, dict):
        raise ToolInputError(f"{name} must be an object")
    _validate_json_value(value, name)
    return value


def _validate_limit(value, name):
    if isinstance(value, bool) or not isinstance(value, int):
        raise ToolInputError(f"{name} must be an integer from 1 to {MAX_LIMIT}")
    if not 1 <= value <= MAX_LIMIT:
        raise ToolInputError(f"{name} must be an integer from 1 to {MAX_LIMIT}")
    return value


def validate_arguments(tool_name, arguments):
    tool = _TOOL_BY_NAME.get(tool_name)
    if tool is None:
        raise ToolInputError(f"unknown tool: {tool_name}")
    if not isinstance(arguments, dict):
        raise ToolInputError("tool arguments must be a JSON object")

    schema = tool["inputSchema"]
    allowed = set(schema["properties"])
    unknown = sorted(set(arguments) - allowed)
    if unknown:
        raise ToolInputError("unknown argument: " + ", ".join(unknown))
    missing = [key for key in schema["required"] if key not in arguments]
    if missing:
        raise ToolInputError("missing required argument: " + ", ".join(missing))

    args = dict(arguments)
    if tool_name == "experiment_commit":
        if "parent" in args and args["parent"] is not None:
            _validate_string(args["parent"], "parent")
        changes = _validate_object(args["set"], "set")
        for key in changes:
            if not key.strip():
                raise ToolInputError("set keys must not be empty")
        if "unset" in args:
            args["unset"] = _validate_strings(args["unset"], "unset")
            if len(args["unset"]) != len(set(args["unset"])):
                raise ToolInputError("unset must not contain duplicate keys")
            conflict = sorted(set(args["unset"]) & set(changes))
            if conflict:
                raise ToolInputError("keys cannot appear in both set and unset: " + ", ".join(conflict))
        if "requires" in args:
            args["requires"] = _validate_strings(args["requires"], "requires")
    elif tool_name == "experiment_checkout":
        _validate_string(args["revision"], "revision")
    elif tool_name == "experiment_diff":
        _validate_string(args["revision"], "revision")
        if "base" in args and args["base"] is not None:
            _validate_string(args["base"], "base")
    elif tool_name == "experiment_results":
        _validate_string(args["revision"], "revision")
        if "limit" in args:
            args["limit"] = _validate_limit(args["limit"], "limit")
        else:
            args["limit"] = DEFAULT_LIMIT
    elif tool_name == "experiment_record":
        _validate_string(args["revision"], "revision")
        _validate_string(args["verdict"], "verdict")
        _validate_object(args["metrics"], "metrics")
        args["refs"] = _validate_strings(args["refs"], "refs")
    elif tool_name == "experiment_rebase":
        for name in ("base", "tip", "onto"):
            _validate_string(args[name], name)
        if "apply" in args and not isinstance(args["apply"], bool):
            raise ToolInputError("apply must be a boolean")
        args.setdefault("apply", False)
    elif tool_name == "experiment_log":
        _validate_string(args["head"], "head")
        if "limit" in args:
            args["limit"] = _validate_limit(args["limit"], "limit")
        else:
            args["limit"] = DEFAULT_LIMIT
    elif tool_name == "experiment_heads":
        if "limit" in args:
            args["limit"] = _validate_limit(args["limit"], "limit")
        else:
            args["limit"] = DEFAULT_LIMIT
    return args


def _mapping_field(value, key):
    if isinstance(value, dict):
        return value.get(key)
    if hasattr(value, key):
        return getattr(value, key)
    try:
        return value[key]
    except (KeyError, IndexError, TypeError):
        return None


def execute_tool(store, tool_name, arguments):
    """Validate and run one tool against an already-open Store."""
    args = validate_arguments(tool_name, arguments)
    if tool_name == "experiment_commit":
        revision = store.derive(
            args.get("parent"),
            args["set"],
            args.get("unset", []),
            args.get("requires", []),
        )
        if isinstance(revision, dict):
            return revision
        return {"revision": revision}
    if tool_name == "experiment_checkout":
        revision = args["revision"]
        return {"revision": store.get(revision), "setup": store.resolve(revision)}
    if tool_name == "experiment_diff":
        return diff(store, args["revision"], args.get("base"))
    if tool_name == "experiment_results":
        revision = args["revision"]
        record = store.get(revision)
        setup_sha256 = _mapping_field(record, "setup_sha256")
        if not isinstance(setup_sha256, str) or not setup_sha256:
            raise RuntimeError("revision record has no setup_sha256")
        results = store.results_for_setup(setup_sha256, args["limit"])
        return {
            "revision": revision,
            "setup_sha256": setup_sha256,
            "results": results,
        }
    if tool_name == "experiment_record":
        recorded = store.record_result(
            args["revision"], args["verdict"], args["metrics"], args["refs"]
        )
        if isinstance(recorded, dict):
            return recorded
        return {"result": recorded}
    if tool_name == "experiment_rebase":
        return rebase(
            store,
            args["base"],
            args["tip"],
            args["onto"],
            args["apply"],
        )
    if tool_name == "experiment_log":
        return history(store, args["head"], args["limit"])
    if tool_name == "experiment_heads":
        return {"heads": store.heads(args["limit"])}
    raise ToolInputError(f"unknown tool: {tool_name}")


def _content_result(payload, is_error=False):
    if not isinstance(payload, dict):
        payload = {"result": payload}
    text = compact_json(payload)
    return {
        "content": [{"type": "text", "text": text}],
        "structuredContent": payload,
        "isError": bool(is_error),
    }


def _error_payload(exc):
    message = str(exc).strip().replace("\r", " ").replace("\n", " ")
    if not message:
        message = type(exc).__name__
    return {"error": message[:500]}


def _open_paths(db_arg, root_arg):
    root = root_arg.expanduser().resolve(strict=True)
    if not root.is_dir():
        raise ValueError("--root must name an existing directory")
    db = db_arg.expanduser().resolve()
    if db.exists() and db.is_dir():
        raise ValueError("--db must name a file, not a directory")
    if not db.parent.is_dir():
        raise ValueError("--db parent directory must already exist")
    return db, root


def _with_store(db_path, root_path, tool_name, arguments):
    validated = validate_arguments(tool_name, arguments)
    with Store(db_path, root_path) as store:
        return execute_tool(store, tool_name, validated)


def _jsonrpc_error(request_id, code, message):
    return {"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}}


def _jsonrpc_result(request_id, result):
    return {"jsonrpc": "2.0", "id": request_id, "result": result}


def _valid_request_id(value):
    if value is None:
        return True
    if isinstance(value, bool):
        return False
    if isinstance(value, float) and not math.isfinite(value):
        return False
    if isinstance(value, str):
        try:
            value.encode("utf-8")
        except UnicodeEncodeError:
            return False
        return True
    return isinstance(value, (int, float))


def _handle_request(request, tools, invoke, encode, server_name):
    if not isinstance(request, dict) or request.get("jsonrpc") != "2.0":
        return _jsonrpc_error(None, -32600, "Invalid Request"), False
    method = request.get("method")
    request_id = request.get("id")
    has_id = "id" in request
    if has_id and not _valid_request_id(request_id):
        return _jsonrpc_error(None, -32600, "Invalid Request"), False
    if not isinstance(method, str):
        return _jsonrpc_error(request_id if has_id else None, -32600, "Invalid Request"), False

    params = request.get("params", {})
    if not isinstance(params, dict):
        if not has_id:
            return None, True
        return _jsonrpc_error(request_id, -32602, "Invalid params"), False

    if method == "initialize":
        if not has_id:
            return None, True
        requested_version = params.get("protocolVersion")
        negotiated_version = (
            requested_version
            if isinstance(requested_version, str)
            and requested_version in SUPPORTED_PROTOCOL_VERSIONS
            else PROTOCOL_VERSION
        )
        result = {
            "protocolVersion": negotiated_version,
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": server_name, "version": SERVER_VERSION},
        }
        return _jsonrpc_result(request_id, result), False
    if method == "ping":
        if not has_id:
            return None, True
        return _jsonrpc_result(request_id, {}), False
    if method == "tools/list":
        if not has_id:
            return None, True
        allowed = {"cursor", "_meta"}
        if set(params) - allowed:
            return _jsonrpc_error(request_id, -32602, "Invalid params"), False
        return _jsonrpc_result(request_id, {"tools": tools}), False
    if method == "tools/call":
        if not has_id:
            return None, True
        allowed = {"name", "arguments", "_meta"}
        if set(params) - allowed or not isinstance(params.get("name"), str):
            return _jsonrpc_error(request_id, -32602, "Invalid params"), False
        name = params["name"]
        arguments = params.get("arguments", {})
        try:
            if not isinstance(arguments, dict):
                raise ToolInputError("tool arguments must be a JSON object")
            result = encode(invoke(name, arguments))
        except Exception as exc:
            result = encode(_error_payload(exc), is_error=True)
        return _jsonrpc_result(request_id, result), False

    # MCP notifications have no response, including unknown notification methods.
    if not has_id:
        return None, True
    return _jsonrpc_error(request_id, -32601, "Method not found"), False


def _write_jsonrpc(stream, response):
    if response is None:
        return
    data = compact_json(response).encode("utf-8") + b"\n"
    stream.write(data)
    stream.flush()


def serve_toolset(tools, invoke, *, encode=None, server_name="research-relay",
                  input_stream=None, output_stream=None):
    """Serve a bound tool collection over MCP's newline-delimited stdio."""
    encode = encode or _content_result
    input_stream = input_stream or sys.stdin.buffer
    output_stream = output_stream or sys.stdout.buffer
    while True:
        raw = input_stream.readline(MAX_INPUT_BYTES + 1)
        if not raw:
            return 0
        if len(raw) > MAX_INPUT_BYTES:
            while raw and not raw.endswith(b"\n"):
                raw = input_stream.readline(MAX_INPUT_BYTES + 1)
            _write_jsonrpc(output_stream, _jsonrpc_error(None, -32700, "Parse error: message too large"))
            continue
        try:
            request = parse_json(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError, ValueError):
            _write_jsonrpc(output_stream, _jsonrpc_error(None, -32700, "Parse error"))
            continue
        response, _notification = _handle_request(request, tools, invoke, encode, server_name)
        _write_jsonrpc(output_stream, response)


def serve_stdio(db_path, root_path, input_stream=None, output_stream=None):
    return serve_toolset(TOOLS, lambda name, args: _with_store(db_path, root_path, name, args),
                         input_stream=input_stream, output_stream=output_stream)


def _read_direct_arguments(stream=None):
    stream = stream or sys.stdin
    text = stream.read(MAX_INPUT_BYTES + 1)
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
    parser.add_argument("--db", required=True, type=Path, help="SQLite database path")
    parser.add_argument("--root", required=True, type=Path, help="existing project evidence root")
    parser.add_argument("--call", metavar="TOOL", help="call one tool using a JSON object read from stdin")
    args = parser.parse_args(argv)

    try:
        db_path, root_path = _open_paths(args.db, args.root)
        if args.call is not None:
            arguments = _read_direct_arguments()
            payload = _with_store(db_path, root_path, args.call, arguments)
            sys.stdout.write(compact_json(payload) + "\n")
            sys.stdout.flush()
            return 0
        return serve_stdio(db_path, root_path)
    except Exception as exc:
        if args.call is not None:
            try:
                sys.stdout.write(compact_json(_error_payload(exc)) + "\n")
                sys.stdout.flush()
            except Exception:
                pass
        else:
            message = _error_payload(exc)["error"]
            sys.stderr.write(f"research-relay MCP: {message}\n")
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
