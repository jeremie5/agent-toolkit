---
name: tmp-ttl
description: Create and register temporary task folders with automatic expiry through the local tmp-ttl daemon. Use when creating scratch files, downloads, build output, browser artifacts, or other disposable agent work.
---

# Temporary folders with expiry

Use `$HOME/.local/bin/tmp-ttl` to create a registered task folder **before writing disposable files**:

```bash
task_tmp=$("$HOME/.local/bin/tmp-ttl" create task-name --ttl 24h)
```

Check command success before using the returned path. Put the task's temporary files below that folder. For tools that respect them, point `TMPDIR` or `CARGO_TARGET_DIR` into this folder. Give each task its own folder. Copy final deliverables to their intended permanent location before expiry.

The daemon deletes the entire registered directory after the deadline, regardless of access, modification, or running processes. Choose a TTL longer than the expected job; use `7d` for multi-day work. Renew before expiry when work extends:

```bash
"$HOME/.local/bin/tmp-ttl" renew "$task_tmp" --ttl 24h
```

Supported TTLs are positive integers ending in `s`, `m`, `h`, or `d`. The default for `create` is 24 hours. A successful create/register is durable even if the agent crashes. Check `systemctl --user is-active tmp-ttl.service` once per task; if inactive, start it with `systemctl --user start tmp-ttl.service`. If unavailable, report that automatic cleanup is not running; do not assume registration alone runs cleanup.

For a tool that requires a specific location, allow a dedicated temporary container, then register only the task subdirectory immediately after creating it:

```bash
"$HOME/.local/bin/tmp-ttl" allow-root /absolute/path/to/temporary-container
"$HOME/.local/bin/tmp-ttl" register /absolute/path/to/temporary-container/task-name --ttl 24h
```

Use only disposable data you created for this task or data the user explicitly authorized for cleanup. Do not enroll existing shared temporary trees, project roots, repositories, user deliverables, or another task's folder merely because its name contains `tmp`. Allowing a root does not register or delete its contents. Paths must be absolute and free of symlinks; registrations may not overlap.

Inspect with `list` and preview expired cleanup with `sweep --dry-run`. `forget PATH` cancels a lease without deleting data; it is not a cleanup command. Clean up your own scratch folder early when finished if convenient; expiry is the fallback. Never remove or edit `.tmp-ttl-lease` or registry files to bypass a blocked cleanup. `list` exposes `last_error` and any quarantine `cleanup_path` for recovery.
