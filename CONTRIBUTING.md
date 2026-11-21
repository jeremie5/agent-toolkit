# Contributing

Changes should include focused tests and documentation when they affect
observable behavior or command usage. Keep compatibility behavior for the
individual crate commands and the unified `agent-toolkit` command aligned.

The `agent-dispatcher` and `goal-ledger` crates retain their existing MIT
copyright notices in their crate-specific `LICENSE` files.

## Prerequisites

- Rust 1.88 or later
- A platform C compiler for bundled SQLite
- Python 3.12 for the Research Relay compatibility tests

## Validate changes

From the repository root, run:

```sh
cargo fmt --all -- --check
cargo test --workspace --locked -- --test-threads=1
python -B -m unittest discover -s compat/research-relay
```

The Rust test suite is run on Linux, macOS, and Windows. The Research Relay
compatibility suite runs on Linux because its subprocess tests exercise
POSIX shebang and symlink behavior.

The Goal Ledger desktop compaction scripts in `crates/goal-ledger/tests`
require a separately installed Codex CLI that supports immediate compact
hooks. They use a local loopback fixture and are not part of the default CI
run. See the Goal Ledger README for their invocation.

## Pull requests

- Keep changes scoped and describe user-visible behavior in the summary.
- Include the commands you ran and any platform limitations.
- Do not commit local databases, state directories, build output, credentials,
  or machine-specific paths.
- Keep `Cargo.lock` in sync when dependencies change.
