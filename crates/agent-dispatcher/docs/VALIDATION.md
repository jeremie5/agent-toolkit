# Validation

Run package checks from the workspace root. Cargo writes to `target/` unless
`CARGO_TARGET_DIR` selects another directory.

```sh
cargo fmt --check -p agent-dispatcher
cargo test --locked -p agent-dispatcher --all-targets
cargo clippy --locked -p agent-dispatcher --all-targets -- -D warnings
cargo build --locked -p agent-dispatcher --bins
```

The ordinary Rust tests use simulated backends and isolated temporary state.
They do not launch systemd services or execute submitted commands.

## MCP adapter checks

The Python SDK and TOML dependencies are pinned in the adapter requirements
file. The tests use a debug dispatcher binary and isolated, execution-disabled
state. They do not install a service or contact a user's existing MCP endpoint.

```sh
python3 -m pip install -r crates/agent-dispatcher/integrations/codex/requirements.txt
target_dir="${CARGO_TARGET_DIR:-target}"
AGENT_DISPATCHER_TEST_BINARY="$target_dir/debug/agent-dispatcher" \
  PYTHONDONTWRITEBYTECODE=1 \
  python3 -m unittest discover \
    -s crates/agent-dispatcher/integrations/codex -p 'test_*.py' -v
```

Set `AGENT_DISPATCHER_TEST_BINARY` to a different validated debug binary when
needed. The adapter tests cover stdio and in-process Streamable HTTP clients,
tool schemas and results, concurrent calls, registration, and installer logic.

## Native acceptance

`crates/agent-dispatcher/tests/native_acceptance.py` and
`crates/agent-dispatcher/tests/native_launch_recovery.py` are manual
host-integration probes, not part of CI or the ordinary test suite. They create
isolated state and use real systemd user services and cgroups. Run them only
after checking their fixture limits against the current host and an explicitly
authorized resource allocation. Both require the operator to supply the
interactive memory reserve and minimum free-space floor for that run. Use a
task-owned scratch directory, retain the same state until cleanup is verified,
and preserve its receipt outside the source tree. Do not run the probes while
another task owns the shared build or resource lane.

Evidence from a native probe applies to the exact binary, state, host, and
conditions recorded by that run. Source inspection, Rust tests, and Python
adapter tests do not establish that an installed binary or production workload
has the same behavior. Do not publish machine-specific paths, state, or raw
receipts with the source.
