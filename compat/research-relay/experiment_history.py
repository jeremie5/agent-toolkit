"""Inspect and replay immutable experiment deltas."""

from contextlib import nullcontext

from experiment_store import canonical


def same_value(left, right, key):
    if key not in left or key not in right:
        return (key in left) == (key in right)
    return canonical(left[key]) == canonical(right[key])


def diff(store, revision, base=None):
    record = store.get(revision)
    base = record["parent"] if base is None else base
    if base == record["parent"]:
        return {"from": base, "to": revision, "set": record["set"], "unset": record["unset"],
                "requires": record["requires"]}

    before = store.resolve(base)
    after = store.resolve(revision)
    return {"from": base, "to": revision,
            "set": {key: value for key, value in after.items() if not same_value(before, after, key)},
            "unset": sorted(before.keys() - after.keys())}


def history(store, head, limit=20):
    if type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("choose a history limit from 1 to 100")
    revisions = []
    while head is not None and len(revisions) < limit:
        record = store.get(head)
        revisions.append(record)
        head = record["parent"]
    return {"revisions": revisions, "next_head": head}


def state(setup, key):
    return {"present": True, "value": setup[key]} if key in setup else {"present": False}


def replay_delta(record, before, onto):
    edits = record["set"]
    expected_after = {**before, **edits}
    for key in record["unset"]:
        del expected_after[key]

    conflicts = []
    changed = set(edits) | set(record["unset"])
    dependencies = set(record["requires"])
    for key in sorted(changed | dependencies):
        if same_value(before, onto, key):
            continue
        if key in dependencies or not same_value(expected_after, onto, key):
            reason = "dependency_changed" if key in dependencies else "edited_value_changed"
            conflicts.append({"key": key, "reason": reason, "expected": state(before, key),
                              "actual": state(onto, key)})
    return ({key: value for key, value in edits.items() if not same_value(expected_after, onto, key)},
            [key for key in record["unset"] if key in onto], expected_after, conflicts)


def rebase(store, base, tip, onto, apply=False):
    if type(apply) is not bool:
        raise ValueError("apply must be a boolean")
    with store.transaction() if apply else nullcontext():
        before = store.resolve(base)
        current = store.resolve(onto)
        current_revision = store.get(onto)
        chain = []
        cursor = tip
        while cursor != base:
            if cursor is None:
                raise ValueError("base must be an ancestor of tip")
            record = store.get(cursor)
            chain.append(record)
            cursor = record["parent"]

        plan, pending = [], []
        blocked = False
        for record in reversed(chain):
            step = {"original": record["id"]}
            plan.append(step)
            if blocked:
                step["status"] = "blocked"
                continue
            changes, removals, before, conflicts = replay_delta(record, before, current)
            if conflicts:
                step.update(status="conflict", conflicts=conflicts)
                blocked = True
                continue
            if changes or removals:
                parent = current_revision["id"]
                guards = record["requires"]
                current_revision = store.preview(parent, changes, removals, guards, current)
                pending.append((parent, changes, removals, guards, current_revision["id"]))
                current = {**current, **changes}
                for key in removals:
                    del current[key]

            results = store.results_for_setup(current_revision["setup_sha256"], limit=None)
            verified = [result["id"] for result in results if result["evidence_state"] == "verified"]
            step.update(revision=current_revision["id"], status="evidence_available" if verified else "rerun",
                        evidence=verified)
            stale = [result["id"] for result in results if result["evidence_state"] == "stale"]
            if stale:
                step["stale_evidence"] = stale

        if apply and not blocked:
            for parent, changes, removals, guards, expected in pending:
                if store.derive(parent, changes, removals, guards)["id"] != expected:
                    raise RuntimeError("rebase changed between preview and apply")
        return {"base": base, "original_tip": tip, "onto": onto,
                "tip": None if blocked else current_revision["id"], "applied": apply and not blocked,
                "steps": plan}
