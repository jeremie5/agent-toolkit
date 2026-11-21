#!/usr/bin/env python3
"""Local stdio adapter; the dispatcher CLI remains the state/execution authority."""

import argparse
import inspect
import json
import os
import subprocess
import unicodedata
from functools import partial, wraps
from pathlib import Path
from threading import Semaphore
from time import monotonic
from typing import Annotated, Any

import anyio
from mcp.server.fastmcp import FastMCP
from mcp.types import ToolAnnotations
from pydantic import Field

mcp = FastMCP("agent-dispatcher", log_level="WARNING")
DISPATCHER = str(Path.home() / ".local/bin/agent-dispatcher")
_MCP_BODY_SLOT = Semaphore(1)
_WAIT_DEADLINE_EXPIRED = object()
JobId = Annotated[int, Field(ge=1)]
WaitSeconds = Annotated[int, Field(ge=0, le=30)]
_U64_MAX = (1 << 64) - 1
ExactJobId = Annotated[int, Field(strict=True, ge=1, le=_U64_MAX)]
ExactRequestId = Annotated[str, Field(strict=True, min_length=1, max_length=128)]
AdmissionUntilUnix = Annotated[int, Field(strict=True, gt=0, le=_U64_MAX)]
READ = ToolAnnotations(readOnlyHint=True, destructiveHint=False, openWorldHint=False)
WRITE = ToolAnnotations(readOnlyHint=False, destructiveHint=False, openWorldHint=False)
EXECUTE = ToolAnnotations(readOnlyHint=False, destructiveHint=True, openWorldHint=True)


def _run_in_mcp_slot(call, deadline=None, nonblocking=False):
    """Run one complete synchronous tool body while holding the global slot."""
    if deadline is None:
        _MCP_BODY_SLOT.acquire()
    elif nonblocking:
        if not _MCP_BODY_SLOT.acquire(blocking=False):
            return _WAIT_DEADLINE_EXPIRED
    else:
        remaining = deadline - monotonic()
        if remaining <= 0 or not _MCP_BODY_SLOT.acquire(timeout=remaining):
            return _WAIT_DEADLINE_EXPIRED
        if monotonic() >= deadline:
            _MCP_BODY_SLOT.release()
            return _WAIT_DEADLINE_EXPIRED
    try:
        return call()
    finally:
        _MCP_BODY_SLOT.release()


def _is_wait_pending(response: dict[str, Any]) -> bool:
    result = response.get("result")
    return (
        response.get("exit_code") == 124
        and isinstance(result, dict)
        and result.get("event") == "wait_timed_out"
    )


def _wait_job(response: dict[str, Any]):
    result = response.get("result")
    if isinstance(result, dict):
        return result.get("job")
    return None


def _retain_last_wait_job(response: dict[str, Any], last_job):
    if last_job is None or not _is_wait_pending(response) or _wait_job(response) is not None:
        return response
    result = dict(response["result"])
    result["job"] = last_job
    retained = dict(response)
    retained["result"] = result
    return retained


def _pending_wait(job_id: int) -> dict[str, Any]:
    return {
        "exit_code": 124,
        "result": {"event": "wait_timed_out", "job_id": job_id, "job": None},
    }


def cli_tool(*, annotations: ToolAnnotations, wait_poll: bool = False):
    """Register a sync CLI tool through an async, bounded worker-thread wrapper."""
    def register(func):
        if wait_poll:
            signature = inspect.signature(func)

            @wraps(func)
            async def async_func(*args, **kwargs):
                bound = signature.bind(*args, **kwargs)
                bound.apply_defaults()
                call_arguments = dict(bound.arguments)
                timeout_seconds = call_arguments["timeout_seconds"]
                deadline = monotonic() + timeout_seconds
                job_id = call_arguments["job_id"]
                call_arguments["timeout_seconds"] = 0
                poll = partial(func, **call_arguments)
                response = await anyio.to_thread.run_sync(
                    _run_in_mcp_slot, poll, deadline, timeout_seconds == 0
                )
                if response is _WAIT_DEADLINE_EXPIRED:
                    return _pending_wait(job_id)
                last_job = _wait_job(response)
                if not _is_wait_pending(response) or timeout_seconds == 0:
                    return response

                while True:
                    remaining = deadline - monotonic()
                    if remaining <= 0:
                        return _retain_last_wait_job(response, last_job)
                    await anyio.sleep(min(1.0, remaining))
                    if monotonic() >= deadline:
                        return _retain_last_wait_job(response, last_job)

                    # Each poll uses the same one-body slot, released before sleep.
                    # The deadline is checked after any worker/slot queueing too.
                    polled_response = await anyio.to_thread.run_sync(
                        _run_in_mcp_slot, poll, deadline
                    )
                    if polled_response is _WAIT_DEADLINE_EXPIRED:
                        return _retain_last_wait_job(response, last_job)
                    response = polled_response
                    if not _is_wait_pending(response):
                        return response
                    observed_job = _wait_job(response)
                    if observed_job is not None:
                        last_job = observed_job
        else:
            @wraps(func)
            async def async_func(*args, **kwargs):
                # Keep AnyIO's default limiter and cancellation behavior. Cancelling
                # cannot stop a running subprocess, so its outcome stays uncertain.
                return await anyio.to_thread.run_sync(
                    _run_in_mcp_slot, partial(func, *args, **kwargs)
                )

        mcp.tool(annotations=annotations)(async_func)
        return func

    return register


def invoke(state_dir: str | None, *args: str, payload=None, timeout=45) -> dict[str, Any]:
    command = [DISPATCHER]
    if state_dir is not None:
        if not Path(state_dir).is_absolute():
            raise ValueError("state_dir must be absolute")
        command += ["--state-dir", state_dir]
    fd = None
    try:
        if payload is not None:
            # Anonymous Linux memory file: no job specifications left on disk.
            fd = os.memfd_create("agent-dispatcher-payload", os.MFD_CLOEXEC)
            with os.fdopen(os.dup(fd), "w", encoding="utf-8") as stream:
                json.dump(payload, stream, allow_nan=False)
            os.lseek(fd, 0, os.SEEK_SET)
            args = (*args, f"/proc/self/fd/{fd}")
        result = subprocess.run(
            command + list(args), capture_output=True, text=True,
            timeout=timeout, pass_fds=() if fd is None else (fd,),
        )
    except subprocess.TimeoutExpired as error:
        # A killed control-plane call cannot prove a mutation or launch failed.
        if args and args[0] == "release-reservation":
            raise RuntimeError(
                "Dispatcher release timed out; outcome may be unknown. Inspect "
                "the exact job; repeat only the same release request after durable "
                "observation. Do not substitute new acceptance bindings."
            ) from error
        raise RuntimeError(
            "Dispatcher call timed out; outcome may be unknown. Inspect the same "
            "state; recover submit with its request_id. Do not replay execution."
        ) from error
    finally:
        if fd is not None:
            os.close(fd)
    if result.returncode not in (0, 124, 130) or (
        result.returncode != 0 and "wait" not in args
    ):
        raise RuntimeError(result.stderr.strip() or f"Dispatcher exited {result.returncode}")
    try:
        data = json.loads(result.stdout)
    except json.JSONDecodeError:
        data = result.stdout.strip()
    return {"exit_code": result.returncode, "result": data}


@cli_tool(annotations=READ)
def dispatcher_doctor() -> dict[str, Any]:
    """Inspect Linux/systemd capabilities without initializing state or launching jobs."""
    return invoke(None, "doctor")


@cli_tool(annotations=WRITE)
def dispatcher_init(state_dir: str, config: dict) -> dict[str, Any]:
    """Initialize NEW private state with a complete explicitly allocated resource config.

    Does not launch jobs. Never replace an active state or infer available capacity.
    Config is the CLI Config JSON including budget, reserves and execution_enabled.
    """
    return invoke(state_dir, "init", "--config", payload=config)


@cli_tool(annotations=READ)
def dispatcher_status(state_dir: str, job_id: JobId | None = None,
                      include_completed: bool = False) -> dict[str, Any]:
    """Read unfinished jobs or one exact job, retaining reservations and blocked reasons.

    Queue-wide responses omit completed history by default. Set include_completed
    for the full history; job_id always returns the exact job including completion.
    """
    if job_id is not None:
        return invoke(state_dir, "status", str(job_id))
    if include_completed:
        return invoke(state_dir, "status")
    return invoke(state_dir, "status", "--unfinished")


@cli_tool(annotations=WRITE)
def dispatcher_submit(state_dir: str, spec: dict, request_id: str) -> dict[str, Any]:
    """Queue an already authorized CLI JobSpec; does not execute it.

    Include literal argv, canonical cwd, explicit env, estimate, limits, timeout,
    authorization_ref and optional exclusive_keys/deadline_unix/cleanup_seconds.
    Reuse this stable nonempty request_id and identical spec after a lost response.
    Authorization metadata does not grant permissions or approve commands.
    """
    if not request_id.strip():
        raise ValueError("request_id must be nonempty")
    return invoke(state_dir, "submit", f"--request-id={request_id}", "--spec", payload=spec)


@cli_tool(annotations=READ, wait_poll=True)
def dispatcher_wait(state_dir: str, job_id: JobId, timeout_seconds: WaitSeconds = 30) -> dict[str, Any]:
    """Observe verified completion for up to 30 seconds; does not dispatch or cancel.

    Exit 124 is a normal pending result. Exit 0 means completion was read, not
    job success: inspect result.completion.outcome. Reconnect with the same job ID.
    The timeout includes waiting for the shared CLI slot. A null result.job
    means no job snapshot was obtained before that deadline; the job may
    already be complete. Use the same ID with wait or exact status to observe it.
    """
    return invoke(state_dir, "wait", str(job_id), "--timeout-seconds", str(timeout_seconds),
                  timeout=timeout_seconds + 10)


@cli_tool(annotations=WRITE)
def dispatcher_ack(state_dir: str, job_id: JobId, completion_id: str, consumer: str) -> dict[str, Any]:
    """Durably acknowledge an exact completion after that consumer accepts its result.

    Does not delete results or prove cleanup of external services. Deduplicate
    downstream effects by completion_id before acknowledging.
    """
    return invoke(state_dir, "ack", str(job_id), f"--completion-id={completion_id}",
                  f"--consumer={consumer}")


@cli_tool(annotations=WRITE)
def dispatcher_cancel(state_dir: str, job_id: JobId) -> dict[str, Any]:
    """Record cancellation; active jobs still require runner/reconcile cleanup."""
    return invoke(state_dir, "cancel", str(job_id))


@cli_tool(annotations=EXECUTE)
def dispatcher_run_once(state_dir: str) -> dict[str, Any]:
    """Explicitly execute one admission/reconciliation pass for this enabled queue.

    May launch MULTIPLE queued authorized jobs. Own the state's allocated resource
    lane and runner custody first. Subsequent passes or a foreground runner must
    reconcile completion/cleanup. Never use installation as execution approval.
    """
    return invoke(state_dir, "run", "--once")


@cli_tool(annotations=EXECUTE)
def dispatcher_run_exact_once(
    state_dir: str,
    job_id: ExactJobId,
    expected_namespace: str,
    expected_request_id: ExactRequestId,
    expected_spec: dict[str, Any],
    expected_config: dict[str, Any],
    admission_until_unix: AdmissionUntilUnix,
) -> dict[str, Any]:
    """Run one finite pass that may admit or reconcile only this exact target.

    A later pass never restarts an uncertain start. The caller separately
    authorizes each follow-up until verified completion and cleanup.
    ``dispatcher_wait`` only observes completion. A timed-out pass can have an
    unknown outcome.
    """
    if type(job_id) is not int or not 1 <= job_id <= _U64_MAX:
        raise ValueError("job_id must be a positive u64 integer")
    if type(admission_until_unix) is not int or not 0 < admission_until_unix <= _U64_MAX:
        raise ValueError("admission_until_unix must be a positive finite u64 integer")
    if type(expected_namespace) is not str or len(expected_namespace) != 32 or any(
        character not in "0123456789abcdefABCDEF" for character in expected_namespace
    ):
        raise ValueError("expected_namespace must be exactly 32 ASCII hexadecimal characters")
    if (
        type(expected_request_id) is not str
        or not 1 <= len(expected_request_id) <= 128
        or not expected_request_id.isascii()
        or any(
            not (character.isalnum() or character in "-_:./")
            for character in expected_request_id
        )
    ):
        raise ValueError("expected_request_id must be 1 to 128 allowed ASCII characters")
    if not isinstance(expected_spec, dict) or not isinstance(expected_config, dict):
        raise ValueError("expected_spec and expected_config must be JSON objects")
    request = {
        "job_id": job_id,
        "expected_namespace": expected_namespace,
        "expected_request_id": expected_request_id,
        "expected_spec": expected_spec,
        "expected_config": expected_config,
        "admission_until_unix": admission_until_unix,
    }
    return invoke(
        state_dir,
        "run-job",
        "--once",
        "--request",
        payload=request,
        timeout=45,
    )


_RELEASE_REQUEST_FIELDS = frozenset({
    "job_id",
    "expected_namespace",
    "expected_request_id",
    "expected_spec",
    "expected_config",
    "expected_hold_id",
    "expected_completion",
    "expected_boot_id",
    "expected_unit",
    "expected_cgroup",
    "evidence_id",
    "evidence_sha256",
    "accepted_by",
})
_RELEASE_COMPLETION_FIELDS = frozenset({
    "id", "outcome", "finished_at", "exit", "log_ref", "acknowledged_by"
})
_RELEASE_TERMINAL_OUTCOMES = frozenset({
    "succeeded", "failed", "cancelled", "timed_out", "lost"
})
_ASCII_HEX = frozenset("0123456789abcdefABCDEF")


def _release_utf8_length(value: str, field: str) -> int:
    try:
        return len(value.encode("utf-8", "strict"))
    except UnicodeEncodeError as error:
        raise ValueError(f"{field} must be valid UTF-8") from error


def _release_has_control(value: str) -> bool:
    return any(unicodedata.category(character) == "Cc" for character in value)


def _validate_release_consumer_key(value: Any, field: str) -> None:
    if (
        type(value) is not str
        or not value
        or len(value) > 128
        or not value.isascii()
        or any(not (character.isalnum() or character in "-_:./") for character in value)
    ):
        raise ValueError(f"{field} must be 1 to 128 allowed ASCII characters")


def _validate_release_request(request: Any) -> None:
    if type(request) is not dict:
        raise ValueError("request must be a JSON object")
    missing = _RELEASE_REQUEST_FIELDS.difference(request)
    if missing:
        raise ValueError("release request is missing required fields")
    unknown = request.keys() - _RELEASE_REQUEST_FIELDS
    if unknown:
        raise ValueError("release request contains unknown fields")

    job_id = request["job_id"]
    if type(job_id) is not int or not 1 <= job_id <= _U64_MAX:
        raise ValueError("job_id must be a positive u64 integer")

    string_fields = (
        "expected_namespace",
        "expected_request_id",
        "expected_hold_id",
        "expected_boot_id",
        "expected_unit",
        "expected_cgroup",
        "evidence_id",
        "evidence_sha256",
        "accepted_by",
    )
    for field in string_fields:
        if type(request[field]) is not str:
            raise ValueError(f"{field} must be a string")

    namespace = request["expected_namespace"]
    if len(namespace) != 32 or not namespace.isascii() or any(
        character not in _ASCII_HEX for character in namespace
    ):
        raise ValueError("expected_namespace must be exactly 32 ASCII hexadecimal characters")
    _validate_release_consumer_key(request["expected_request_id"], "expected_request_id")
    _validate_release_consumer_key(request["evidence_id"], "evidence_id")
    _validate_release_consumer_key(request["accepted_by"], "accepted_by")

    expected_spec = request["expected_spec"]
    expected_config = request["expected_config"]
    completion = request["expected_completion"]
    if type(expected_spec) is not dict or type(expected_config) is not dict:
        raise ValueError("expected_spec and expected_config must be JSON objects")
    if type(completion) is not dict:
        raise ValueError("expected_completion must be a JSON object")
    if completion.keys() != _RELEASE_COMPLETION_FIELDS:
        raise ValueError("expected_completion must have the exact Completion fields")
    for field in ("id", "outcome", "log_ref"):
        if type(completion[field]) is not str:
            raise ValueError(f"expected_completion.{field} must be a string")
    if completion["outcome"] not in _RELEASE_TERMINAL_OUTCOMES:
        raise ValueError("expected_completion.outcome must be a terminal phase")
    finished_at = completion["finished_at"]
    if type(finished_at) is not int or not 0 <= finished_at <= _U64_MAX:
        raise ValueError("expected_completion.finished_at must be a u64 integer")
    if completion["exit"] is not None and type(completion["exit"]) is not dict:
        raise ValueError("expected_completion.exit must be an object or null")
    if type(completion["acknowledged_by"]) is not list or completion["acknowledged_by"]:
        raise ValueError("expected_completion.acknowledged_by must be an empty array")
    if completion["id"] != f"{namespace}:{job_id}:completion:1":
        raise ValueError("expected_completion.id is not the canonical completion ID")

    retention = expected_spec.get("retention")
    if type(retention) is not dict or type(retention.get("acceptor")) is not str:
        raise ValueError("expected_spec.retention.acceptor must be a string")
    if retention["acceptor"] != request["accepted_by"]:
        raise ValueError("accepted_by must match expected_spec.retention.acceptor")
    if request["expected_hold_id"] != f"{namespace}:{job_id}:reservation:1":
        raise ValueError("expected_hold_id is not the canonical reservation ID")
    if request["expected_unit"] != f"ad{namespace}j{job_id}.service":
        raise ValueError("expected_unit is not the canonical job unit")

    boot_id = request["expected_boot_id"]
    boot_size = _release_utf8_length(boot_id, "expected_boot_id")
    if not 1 <= boot_size <= 128 or _release_has_control(boot_id):
        raise ValueError("expected_boot_id must be nonempty, at most 128 bytes, and control-free")
    cgroup = request["expected_cgroup"]
    cgroup_size = _release_utf8_length(cgroup, "expected_cgroup")
    if (
        not cgroup.startswith("/")
        or cgroup == "/"
        or cgroup_size > 4096
        or _release_has_control(cgroup)
    ):
        raise ValueError("expected_cgroup must be an absolute non-root path up to 4096 bytes")
    digest = request["evidence_sha256"]
    if (
        len(digest) != 64
        or not digest.isascii()
        or any(character not in _ASCII_HEX for character in digest)
    ):
        raise ValueError("evidence_sha256 must be 64 ASCII hexadecimal characters")

    try:
        json.dumps(request, allow_nan=False)
    except (TypeError, ValueError, OverflowError, RecursionError) as error:
        raise ValueError("release request must contain only JSON-compatible values") from error


@cli_tool(annotations=EXECUTE)
def dispatcher_release_reservation_exact(
    state_dir: str, request: dict[str, Any]
) -> dict[str, Any]:
    """Release one exact held reservation after caller acceptance of bound evidence.

    This mutating operation checks request shape and forwards it once. The caller
    remains responsible for independently accepting result, usage and closure;
    the connector neither grants authority nor executes a job. A timed-out call
    can have an unknown outcome and must not be automatically retried.
    """
    _validate_release_request(request)
    return invoke(
        state_dir,
        "release-reservation",
        "--request",
        payload=request,
        timeout=45,
    )


@cli_tool(annotations=WRITE)
def dispatcher_reconcile(state_dir: str) -> dict[str, Any]:
    """Reconcile/cancel existing jobs without admitting queued work; may stop jobs."""
    return invoke(state_dir, "reconcile")


@cli_tool(annotations=READ)
def dispatcher_logs(state_dir: str, job_id: JobId) -> dict[str, Any]:
    """Get the stable journal reference. Use CLI logs ID --show to read retained output."""
    return invoke(state_dir, "logs", str(job_id))


@cli_tool(annotations=READ)
def dispatcher_usage(state_dir: str, job_id: JobId) -> dict[str, Any]:
    """Read retained systemd manager accounting for one exact job after cleanup.

    Available usage includes peak memory/swap bytes and CPU nanoseconds. Pending,
    unavailable, and null metrics are not zero; retention or accounting may omit
    evidence. This does not observe current process RAM or infer OOM, cleanup, or
    success from stats.
    """
    return invoke(state_dir, "usage", str(job_id))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dispatcher", default=DISPATCHER)
    options = parser.parse_args()
    binary = Path(options.dispatcher)
    if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("--dispatcher must be an existing absolute executable path")
    DISPATCHER = str(binary)
    mcp.run(transport="stdio")
