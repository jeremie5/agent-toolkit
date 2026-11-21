# tmp-ttl

A Rust CLI and Linux daemon for explicitly expiring temporary task directories.
Agents register a deadline once; cleanup continues after the agent exits or
crashes. It does not discover or delete arbitrary folders named `tmp`.

The Linux backend requires Linux 5.6 or later (`openat2`), mounted `/proc`, and a
systemd user session. On macOS and Windows, `create`, `register`, `allow-root`,
`renew`, `forget`, and `list` use a separate portable registry. `sweep` and
`daemon` return an unsupported error on those platforms; they never recursively
delete paths. The portable `tmp-ttl-portable-v1` schema uses separate registry
and lock filenames, so it does not migrate or overwrite the Linux registry.

## Install

From the workspace root, run the user-level installer without `sudo`:

```sh
crates/tmp-ttl/install.sh
```

The installer builds this crate with the workspace's current target directory,
installs `~/.local/bin/tmp-ttl`, enables the user service, and installs the
[`tmp-ttl` agent skill](../../.agents/skills/tmp-ttl/SKILL.md) under
`${CODEX_HOME:-~/.codex}/skills/tmp-ttl`. The service starts with the user
manager. To clean leases while logged out, enable user lingering with
`loginctl enable-linger "$USER"`. Overdue leases are cleaned at the next startup
after power-off or downtime.

The Rust library exports `tmp_ttl::run(Vec<OsString>) -> anyhow::Result<()>`.
Pass the full argv vector, including the executable name; the `tmp-ttl` binary
is a compatibility wrapper.

## Use

```sh
# Prints only the unique absolute directory path. Default TTL: 24h.
task_tmp=$(~/.local/bin/tmp-ttl create build-check --ttl 24h)
# Write disposable files under "$task_tmp".
~/.local/bin/tmp-ttl renew "$task_tmp" --ttl 2d
~/.local/bin/tmp-ttl list
~/.local/bin/tmp-ttl sweep --dry-run
```

TTL syntax is a positive integer plus `s`, `m`, `h`, or `d`. Deadlines use Unix
wall-clock seconds. Cleanup runs every 30 seconds; clock changes affect expiry.
Filesystem activity and running processes do not extend leases. Renew before the
deadline if a job needs more time, and copy permanent results out before expiry.

To use an existing location:

```sh
mkdir -p /absolute/temporary-container/task-name
~/.local/bin/tmp-ttl allow-root /absolute/temporary-container
~/.local/bin/tmp-ttl register /absolute/temporary-container/task-name --ttl 24h
# Or create a unique directory within that allowed container:
~/.local/bin/tmp-ttl create another-task --parent /absolute/temporary-container --ttl 1d
```

An allowed root is only a boundary: it is never itself registered and its
children are not automatically enrolled. Registering a directory authorizes
deletion of everything inside it at expiry. Use task-specific disposable
directories. `forget PATH` cancels a registration without deleting data and
refuses leases whose deletion has already started.

## Persistence and cleanup

On Linux, state defaults to `$XDG_STATE_HOME/tmp-ttl` or
`~/.local/state/tmp-ttl`; the default scratch container is `STATE/workspaces`.
`--state-dir PATH` or `TMP_TTL_STATE_DIR` selects an isolated registry, and the
daemon must use the same state directory as its clients. Writers hold an exclusive
advisory lock, sync the complete JSON file to disk, then publish it by atomic
rename. Cleanup holds that lock during a sweep. Clients also work while the
daemon is stopped.

On all platforms, `list` reads the last published snapshot. It works in a
read-only sandbox, including while a writer holds the lock. During a Linux
sweep, a lease can show its quarantine path until cleanup finishes and the
daemon publishes its removal.
An uninitialized registry returns `[]` and creates no files. An unreadable or
malformed registry returns an error.

Cleanup checks device/inode identity and a random `.tmp-ttl-lease` marker. It
journals a same-parent quarantine rename before deleting, then revalidates the
moved directory. Directory operations use pinned descriptors and `openat2`
restrictions to reject symlink traversal and mount crossings, including bind
mounts. Symlinks inside scratch directories are unlinked, not followed.
Permission and mount errors block cleanup and retry on later sweeps; some other
contents may already have been removed. Nesting is capped at 256 directories.

The service runs as the current user and refuses root. Home and ancestor paths,
broad roots, registry storage, immediate Git repository roots, and overlapping
leases are rejected. These are accident safeguards for cooperative processes,
not isolation from a malicious process running under the same account. Protect
the registry and do not edit lease markers. A registered scratch folder may
contain nested checkout/build output; all of its contents are disposable.

`--dry-run` validates expired lease identities and reports candidates without
mutation; it does not recursively preflight permissions or mounts. If interrupted
after removing the final marker but before removing the empty quarantine
directory, cleanup blocks for inspection rather than guessing ownership.

## Operate and recover

```sh
systemctl --user status tmp-ttl.service
journalctl --user -u tmp-ttl.service
systemctl --user stop tmp-ttl.service
```

Use `list` to inspect `last_error`, the original `path`, and any `cleanup_path`.
Fix a permission or mount obstruction and let the next sweep retry. Do not
overwrite a changed marker to force deletion. For a changed original directory
with no quarantine, `forget` cancels the old record while preserving the
replacement. For partial quarantine cleanup, stop the daemon and inspect the
remaining folder before manual recovery; deleted contents cannot be restored by
this tool.

To uninstall, disable the service with
`systemctl --user disable --now tmp-ttl.service` and remove its unit, binary, and
installed skill. Existing scratch data and state remain for inspection. Do not
remove state while cleanup expectations are active.

## Verify

Run from the workspace root:

```sh
cargo test --locked -p tmp-ttl
cargo clippy --all-targets --locked -p tmp-ttl -- -D warnings
cargo fmt --check -p tmp-ttl
```

Tests use isolated temporary directories and never register real user data.
