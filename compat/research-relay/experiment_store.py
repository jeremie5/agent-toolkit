"""Immutable, content-addressed experiment revisions and pinned results."""

import hashlib
import json
import math
import sqlite3
import tarfile
from contextlib import contextmanager
from pathlib import Path
from typing import Optional

from relay import MissingArchiveMember, pin


def _validate_json(value, path="$"):
    kind = type(value)
    if value is None or kind in (str, bool, int):
        if kind is str:
            value.encode("utf-8")  # Reject unpaired surrogates.
        return
    if kind is float:
        if not math.isfinite(value):
            raise ValueError(f"non-finite number at {path}")
        return
    if kind is list:
        for index, child in enumerate(value):
            _validate_json(child, f"{path}[{index}]")
        return
    if kind is dict:
        for key, child in value.items():
            if type(key) is not str:
                raise ValueError(f"JSON object key at {path} must be a string")
            key.encode("utf-8")
            _validate_json(child, f"{path}.{key}")
        return
    raise ValueError(f"unsupported JSON value at {path}: {kind.__name__}")


def canonical(value):
    """Return deterministic compact JSON, preserving JSON type distinctions."""
    _validate_json(value)
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"),
                      sort_keys=True, allow_nan=False)


def _sha256(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _setting_map(value, name):
    if type(value) is not dict:
        raise ValueError(f"{name} must be a flat JSON object")
    for key, child in value.items():
        if type(key) is not str or not key.strip():
            raise ValueError(f"{name} keys must be nonempty strings")
        _validate_json(child, f"$.{key}")
    canonical(value)
    return {key: value[key] for key in sorted(value)}


def _key_list(value, name):
    if value is None:
        value = []
    if type(value) is not list:
        raise ValueError(f"{name} must be a list of setting keys")
    if any(type(key) is not str or not key.strip() for key in value):
        raise ValueError(f"{name} keys must be nonempty strings")
    if len(set(value)) != len(value):
        raise ValueError(f"{name} contains a repeated setting key")
    return sorted(value)


class Store:
    """SQLite-backed immutable experiment history and original-evidence pins."""

    def __init__(self, db: Path, root: Path):
        self.db_path = Path(db)
        self.root = Path(root).resolve()
        self._db = None
        self._transaction_depth = 0
        self._savepoint_number = 0

    def __enter__(self):
        if self._db is not None:
            raise RuntimeError("Store is already open")
        db = sqlite3.connect(str(self.db_path), timeout=15, isolation_level=None)
        db.row_factory = sqlite3.Row
        try:
            db.execute("PRAGMA foreign_keys=ON")
            db.execute("PRAGMA busy_timeout=15000")
            # Execute DDL statement-by-statement. executescript() can commit an
            # already active transaction, which is unsafe for callers nesting work.
            for statement in (
                """CREATE TABLE IF NOT EXISTS experiment_delta (
                       id TEXT PRIMARY KEY,
                       patch TEXT NOT NULL
                   )""",
                """CREATE TABLE IF NOT EXISTS experiment_revision (
                       seq INTEGER PRIMARY KEY AUTOINCREMENT,
                       id TEXT NOT NULL UNIQUE,
                       parent TEXT REFERENCES experiment_revision(id),
                       delta_id TEXT NOT NULL REFERENCES experiment_delta(id),
                       setup_sha256 TEXT NOT NULL
                   )""",
                "CREATE INDEX IF NOT EXISTS experiment_revision_parent ON experiment_revision(parent, seq DESC)",
                "CREATE INDEX IF NOT EXISTS experiment_revision_setup ON experiment_revision(setup_sha256, seq DESC)",
                """CREATE TABLE IF NOT EXISTS experiment_pin (
                       id INTEGER PRIMARY KEY,
                       ref TEXT NOT NULL,
                       sha256 TEXT NOT NULL,
                       UNIQUE(ref, sha256)
                   )""",
                """CREATE TABLE IF NOT EXISTS experiment_result (
                       id TEXT PRIMARY KEY,
                       revision TEXT NOT NULL REFERENCES experiment_revision(id),
                       verdict TEXT NOT NULL,
                       metrics TEXT NOT NULL
                   )""",
                "CREATE INDEX IF NOT EXISTS experiment_result_revision ON experiment_result(revision)",
                """CREATE TABLE IF NOT EXISTS experiment_result_pin (
                       result_id TEXT NOT NULL REFERENCES experiment_result(id),
                       pin_id INTEGER NOT NULL REFERENCES experiment_pin(id),
                       ordinal INTEGER NOT NULL,
                       PRIMARY KEY(result_id, ordinal),
                       UNIQUE(result_id, pin_id)
                   )""",
            ):
                db.execute(statement)
        except BaseException:
            db.close()
            raise
        self._db = db
        return self

    def __exit__(self, exc_type, exc, traceback):
        if self._db is not None:
            if self._db.in_transaction:
                self._db.rollback()
            self._db.close()
            self._db = None
        self._transaction_depth = 0
        return False

    def _connection(self):
        if self._db is None:
            raise RuntimeError("use Store inside a with block")
        return self._db

    @contextmanager
    def transaction(self):
        db = self._connection()
        outer = self._transaction_depth == 0
        savepoint = None
        if outer:
            db.execute("BEGIN IMMEDIATE")
        else:
            self._savepoint_number += 1
            savepoint = f"experiment_sp_{self._savepoint_number}"
            db.execute(f"SAVEPOINT {savepoint}")
        self._transaction_depth += 1
        try:
            yield self
        except BaseException:
            self._transaction_depth -= 1
            if outer:
                db.rollback()
            else:
                db.execute(f"ROLLBACK TO SAVEPOINT {savepoint}")
                db.execute(f"RELEASE SAVEPOINT {savepoint}")
            raise
        else:
            self._transaction_depth -= 1
            if outer:
                try:
                    db.commit()
                except BaseException:
                    db.rollback()
                    raise
            else:
                db.execute(f"RELEASE SAVEPOINT {savepoint}")

    def _revision_row(self, revision):
        if type(revision) is not str or not revision:
            raise ValueError("revision ID must be a nonempty string")
        row = self._connection().execute(
            "SELECT id, parent, delta_id, setup_sha256 FROM experiment_revision WHERE id=?",
            (revision,),
        ).fetchone()
        if row is None:
            raise ValueError(f"unknown experiment revision {revision}")
        delta = self._connection().execute(
            "SELECT patch FROM experiment_delta WHERE id=?", (row["delta_id"],)
        ).fetchone()
        if delta is None:
            raise ValueError(f"revision {revision} has a missing delta")
        patch_text = delta["patch"]
        try:
            patch = json.loads(patch_text)
        except (TypeError, ValueError) as exc:
            raise ValueError(f"revision {revision} has an invalid delta") from exc
        if canonical(patch) != patch_text or _sha256(patch_text) != row["delta_id"]:
            raise ValueError(f"revision {revision} has a corrupt delta")
        expected_id = _sha256(canonical({"parent": row["parent"], "delta": row["delta_id"]}))
        if expected_id != revision:
            raise ValueError(f"revision {revision} has a corrupt content address")
        if (type(patch) is not dict or set(patch) != {"set", "unset", "requires"}
                or type(patch["set"]) is not dict or type(patch["unset"]) is not list
                or type(patch["requires"]) is not list):
            raise ValueError(f"revision {revision} has an invalid patch shape")
        normalized_patch = {
            "set": _setting_map(patch["set"], "stored set"),
            "unset": _key_list(patch["unset"], "stored unset"),
            "requires": _key_list(patch["requires"], "stored requires"),
        }
        if canonical(normalized_patch) != patch_text \
                or set(normalized_patch["set"]) & set(normalized_patch["unset"]):
            raise ValueError(f"revision {revision} has an invalid patch")
        return {
            "id": row["id"], "parent": row["parent"], "set": patch["set"],
            "unset": patch["unset"], "requires": patch["requires"],
            "setup_sha256": row["setup_sha256"],
        }, row["delta_id"]

    def get(self, revision):
        return self._revision_row(revision)[0]

    def resolve(self, revision):
        if type(revision) is not str or not revision:
            raise ValueError("revision ID must be a nonempty string")
        chain = []
        seen = set()
        cursor = revision
        while cursor is not None:
            if cursor in seen:
                raise ValueError("experiment revision cycle detected")
            seen.add(cursor)
            record = self.get(cursor)
            chain.append(record)
            cursor = record["parent"]

        setup = {}
        for record in reversed(chain):
            if record["parent"] is None:
                if record["unset"] or record["requires"]:
                    raise ValueError(f"root revision {record['id']} has parent-only operations")
            else:
                missing = [key for key in record["requires"] if key not in setup]
                if missing:
                    raise ValueError(f"revision {record['id']} requires missing parent keys: {', '.join(missing)}")
                missing = [key for key in record["unset"] if key not in setup]
                if missing:
                    raise ValueError(f"revision {record['id']} removes missing parent keys: {', '.join(missing)}")
            if set(record["set"]) & set(record["unset"]):
                raise ValueError(f"revision {record['id']} sets and removes the same key")
            setup.update(record["set"])
            for key in record["unset"]:
                setup.pop(key, None)
            if _sha256(canonical(setup)) != record["setup_sha256"]:
                raise ValueError(f"revision {record['id']} has a corrupt setup digest")
        return setup

    @staticmethod
    def _build_record(parent, changes, unset, requires, parent_setup):
        if parent is not None and (type(parent) is not str or not parent.strip()):
            raise ValueError("parent revision ID must be a nonempty string or None")
        parent_setup = _setting_map(parent_setup, "parent setup")
        changes = _setting_map(changes, "set")
        unset = _key_list(unset, "unset")
        requires = _key_list(requires, "requires")
        if set(changes) & set(unset):
            raise ValueError("a setting cannot be both set and removed")
        if parent is None:
            if parent_setup:
                raise ValueError("a root revision cannot inherit parent settings")
            if unset or requires:
                raise ValueError("a root revision cannot unset or require parent settings")
        else:
            missing = [key for key in requires if key not in parent_setup]
            if missing:
                raise ValueError(f"requires keys must exist on the exact parent: {', '.join(missing)}")
            missing = [key for key in unset if key not in parent_setup]
            if missing:
                raise ValueError(f"cannot remove settings absent from the parent: {', '.join(missing)}")
        setup = dict(parent_setup)
        setup.update(changes)
        for key in unset:
            setup.pop(key)
        patch = {"set": changes, "unset": unset, "requires": requires}
        patch_text = canonical(patch)
        delta_id = _sha256(patch_text)
        revision_id = _sha256(canonical({"parent": parent, "delta": delta_id}))
        return {
            "id": revision_id, "parent": parent, "set": changes, "unset": unset,
            "requires": requires, "setup_sha256": _sha256(canonical(setup)),
        }, delta_id, patch_text

    def _insert_record(self, record, delta_id, patch_text):
        db = self._connection()
        db.execute("INSERT OR IGNORE INTO experiment_delta(id, patch) VALUES(?, ?)",
                   (delta_id, patch_text))
        saved_delta = db.execute("SELECT patch FROM experiment_delta WHERE id=?", (delta_id,)).fetchone()
        if saved_delta is None or saved_delta["patch"] != patch_text:
            raise ValueError("content-addressed delta conflicts with existing content")
        db.execute(
            "INSERT OR IGNORE INTO experiment_revision(id, parent, delta_id, setup_sha256) VALUES(?,?,?,?)",
            (record["id"], record["parent"], delta_id, record["setup_sha256"]),
        )
        saved = db.execute(
            "SELECT parent, delta_id, setup_sha256 FROM experiment_revision WHERE id=?",
            (record["id"],),
        ).fetchone()
        expected = (record["parent"], delta_id, record["setup_sha256"])
        if saved is None or tuple(saved) != expected:
            raise ValueError("content-addressed revision conflicts with existing content")
        return self.get(record["id"])

    def derive(self, parent: Optional[str], changes: dict, unset: Optional[list] = None,
               requires: Optional[list] = None):
        with self.transaction():
            parent_setup = self.resolve(parent) if parent is not None else {}
            record, delta_id, patch_text = self._build_record(
                parent, changes, unset, requires, parent_setup
            )
            return self._insert_record(record, delta_id, patch_text)

    def preview(self, parent, changes, unset, requires, parent_setup):
        if parent is not None and (type(parent) is not str or not parent.strip()):
            raise ValueError("parent revision ID must be a nonempty string or None")
        parent_setup = _setting_map(parent_setup, "parent setup")
        if parent is not None:
            exists = self._connection().execute(
                "SELECT 1 FROM experiment_revision WHERE id=?", (parent,)
            ).fetchone()
            if exists and canonical(self.resolve(parent)) != canonical(parent_setup):
                raise ValueError("parent setup does not match the exact parent revision")
        record, _, _ = self._build_record(parent, changes, unset, requires, parent_setup)
        return record

    def heads(self, limit=20):
        if type(limit) is not int or not 1 <= limit <= 100:
            raise ValueError("choose a head limit from 1 to 100")
        rows = self._connection().execute(
            """SELECT r.id, r.parent, r.setup_sha256
               FROM experiment_revision AS r
               WHERE NOT EXISTS (
                   SELECT 1 FROM experiment_revision AS child WHERE child.parent=r.id
               )
               ORDER BY r.seq DESC LIMIT ?""",
            (limit,),
        ).fetchall()
        return [{"id": row["id"], "parent": row["parent"],
                 "setup_sha256": row["setup_sha256"]} for row in rows]

    def record_result(self, revision: str, verdict: str, metrics: dict, refs: list[str]):
        self.get(revision)
        if type(verdict) is not str or not verdict.strip():
            raise ValueError("verdict must be a nonempty string")
        if type(metrics) is not dict:
            raise ValueError("metrics must be a JSON object")
        metrics_text = canonical(metrics)
        if type(refs) is not list or any(type(ref) is not str or not ref.strip() for ref in refs):
            raise ValueError("refs must be a list of nonempty evidence references")

        pins = []
        seen_pins = set()
        for ref in refs:
            item = pin(self.root, ref)
            key = (item["ref"], item["sha256"])
            if key not in seen_pins:
                seen_pins.add(key)
                pins.append(item)
        payload = {"revision": revision, "verdict": verdict,
                   "metrics": json.loads(metrics_text), "refs": pins}
        result_id = _sha256(canonical(payload))

        with self.transaction():
            self.get(revision)
            db = self._connection()
            pin_ids = []
            for item in pins:
                db.execute("INSERT OR IGNORE INTO experiment_pin(ref, sha256) VALUES(?, ?)",
                           (item["ref"], item["sha256"]))
                row = db.execute("SELECT id FROM experiment_pin WHERE ref=? AND sha256=?",
                                 (item["ref"], item["sha256"])).fetchone()
                if row is None:
                    raise sqlite3.IntegrityError("failed to store evidence pin")
                pin_ids.append(row["id"])
            db.execute(
                "INSERT OR IGNORE INTO experiment_result(id, revision, verdict, metrics) VALUES(?,?,?,?)",
                (result_id, revision, verdict, metrics_text),
            )
            saved = db.execute(
                "SELECT revision, verdict, metrics FROM experiment_result WHERE id=?", (result_id,)
            ).fetchone()
            if saved is None or tuple(saved) != (revision, verdict, metrics_text):
                raise ValueError("content-addressed result conflicts with existing content")
            for ordinal, pin_id in enumerate(pin_ids):
                db.execute(
                    "INSERT OR IGNORE INTO experiment_result_pin(result_id, pin_id, ordinal) VALUES(?,?,?)",
                    (result_id, pin_id, ordinal),
                )
            saved_pins = db.execute(
                """SELECT p.ref, p.sha256 FROM experiment_result_pin AS rp
                   JOIN experiment_pin AS p ON p.id=rp.pin_id
                   WHERE rp.result_id=? ORDER BY rp.ordinal""",
                (result_id,),
            ).fetchall()
            if [(row["ref"], row["sha256"]) for row in saved_pins] != [
                    (item["ref"], item["sha256"]) for item in pins]:
                raise ValueError("content-addressed result conflicts with existing evidence")

        return {"id": result_id, "revision": revision, "verdict": verdict,
                "metrics": json.loads(metrics_text), "refs": pins,
                "evidence_state": "verified", "evidence_failures": []}

    def _result_with_refs(self, row, pins):
        failures = []
        for item in pins:
            try:
                current = pin(self.root, item["ref"])
            except (OSError, MissingArchiveMember):
                failures.append({"ref": item["ref"], "state": "missing"})
            except (KeyError, IndexError, ValueError, tarfile.TarError):
                failures.append({"ref": item["ref"], "state": "stale"})
            else:
                if current["sha256"] != item["sha256"]:
                    failures.append({"ref": item["ref"], "state": "stale"})
        return {
            "id": row["id"], "revision": row["revision"], "verdict": row["verdict"],
            "metrics": json.loads(row["metrics"]), "refs": pins,
            "evidence_state": "stale" if failures else "verified",
            "evidence_failures": failures,
        }

    def results_for_setup(self, setup_sha256, limit=20):
        if type(setup_sha256) is not str or len(setup_sha256) != 64 \
                or any(char not in "0123456789abcdef" for char in setup_sha256):
            raise ValueError("setup_sha256 must be a lowercase SHA-256 digest")
        if limit is not None and (type(limit) is not int or limit < 0):
            raise ValueError("result limit must be a nonnegative integer or None")
        if limit == 0:
            return []
        query = """SELECT x.id, x.revision, x.verdict, x.metrics
                   FROM experiment_result AS x
                   JOIN experiment_revision AS r ON r.id=x.revision
                   WHERE r.setup_sha256=?
                   ORDER BY x.rowid DESC"""
        params = [setup_sha256]
        if limit is not None:
            query += " LIMIT ?"
            params.append(limit)
        rows = self._connection().execute(query, params).fetchall()
        results = []
        for row in rows:
            pin_rows = self._connection().execute(
                """SELECT p.ref, p.sha256 FROM experiment_result_pin AS rp
                   JOIN experiment_pin AS p ON p.id=rp.pin_id
                   WHERE rp.result_id=? ORDER BY rp.ordinal""",
                (row["id"],),
            ).fetchall()
            refs = [{"ref": item["ref"], "sha256": item["sha256"]} for item in pin_rows]
            results.append(self._result_with_refs(row, refs))
        return results
