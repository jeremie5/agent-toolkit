# Contributing

Changes should include focused tests and documentation when they affect
observable behavior or command usage. Keep compatibility behavior for the
individual crate commands and the unified `agent-toolkit` command aligned.

The `agent-dispatcher` and `goal-ledger` crates retain their existing MIT
copyright notices in their crate-specific `LICENSE` files.

## Prerequisites

- Rust 1.88 or later
- A platform C compiler for bundled SQLite
- Python 3.12 for compatibility tests

## Validate changes

From the repository root, run:

```sh
cargo fmt --all -- --check
cargo test --workspace --locked -- --test-threads=1
python3 -B -m unittest discover -s compat -p 'test_*.py'
python3 -B -m unittest discover -s compat/research-relay
cargo build --locked -p agent-dispatcher
python3 -m pip install -r crates/agent-dispatcher/integrations/codex/requirements.txt
AGENT_DISPATCHER_TEST_BINARY="$PWD/target/debug/agent-dispatcher" \
  PYTHONDONTWRITEBYTECODE=1 \
  python3 -B -m unittest discover -s crates/agent-dispatcher/integrations/codex -p 'test_*.py'
```

The Rust test suite is run on Linux, macOS, and Windows. The Python
compatibility and SDK tests run on Linux; the Research Relay subprocess tests
exercise POSIX shebang and symlink behavior.

The Goal Ledger desktop compaction scripts in `crates/goal-ledger/tests`
require a separately installed Codex CLI that supports immediate compact
hooks. They use a local loopback fixture and are not part of the default CI
run. See the Goal Ledger README for their invocation.

The Dispatcher Python SDK tests use local ASGI/stdio clients and a debug CLI
binary with execution-disabled test queues. The native acceptance and launch
recovery scripts are not part of CI because they exercise host systemd/cgroup
behavior; run them only in a dedicated isolated environment.

## Pull requests

- Keep changes scoped and describe user-visible behavior in the summary.
- Include the commands you ran and any platform limitations.
- Do not commit local databases, state directories, build output, credentials,
  or machine-specific paths.
- Keep `Cargo.lock` in sync when dependencies change.
