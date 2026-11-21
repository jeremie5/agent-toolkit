#!/usr/bin/env python3
"""Exchange scoped research findings and verify evidence in place."""
import argparse
import hashlib
import io
import itertools
import json
import os
import re
import shlex
import sqlite3
import sys
import tarfile
import tempfile
import time
from contextlib import contextmanager, suppress
from decimal import Decimal
from pathlib import Path

SCHEMA = """
CREATE TABLE IF NOT EXISTS entry (
    seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, family TEXT NOT NULL,
    base TEXT REFERENCES entry(id), supersedes TEXT REFERENCES entry(id),
    kind TEXT NOT NULL, result TEXT NOT NULL, body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS by_family ON entry(family,seq);
CREATE INDEX IF NOT EXISTS revisions ON entry(supersedes);
CREATE TABLE IF NOT EXISTS tag (
    topic TEXT NOT NULL, id TEXT NOT NULL REFERENCES entry(id), PRIMARY KEY(topic,id)
);
CREATE TABLE IF NOT EXISTS watch (
    reader TEXT NOT NULL, topic TEXT NOT NULL, PRIMARY KEY(reader,topic)
);
CREATE TABLE IF NOT EXISTS receipt (
    reader TEXT NOT NULL, id TEXT NOT NULL REFERENCES entry(id),
    decision TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, PRIMARY KEY(reader,id)
);
"""
KINDS = ("finding", "routine", "correction", "replication")
RECOVERY_WINDOW_SECONDS = 300
MAX_SOURCE_BYTES = 32 * 1024 * 1024
MAX_CONTEXT_LINES = 32


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def require(value, message):
    if not value:
        raise ValueError(message)


def lookup(db, key):
    row = db.execute("SELECT * FROM entry WHERE id=?", (key,)).fetchone()
    require(row, f"unknown entry {key}")
    return row


def tags(db, key):
    return [r[0] for r in db.execute("SELECT topic FROM tag WHERE id=? ORDER BY topic", (key,))]


def settings(db, row):
    chain = []
    while row:
        chain.append(json.loads(row["body"])["set"])
        inherited = row["base"] or row["supersedes"]
        row = lookup(db, inherited) if inherited else None
    result = {}
    for delta in reversed(chain):
        result.update(delta)
    return result


class MissingArchiveMember(KeyError):
    pass


@contextmanager
def source(root, locator):
    filename, sep, member = locator.partition("!")
    relative = Path(filename)
    require(filename and not relative.is_absolute(), "use an evidence path relative to --root")
    path = (root / relative).resolve()
    require(path.is_relative_to(root), "evidence path escapes --root")
    if sep:
        with tarfile.open(path, "r:*") as archive:
            try:
                item = archive.getmember(member)
            except KeyError as exc:
                raise MissingArchiveMember(*exc.args) from exc
            require(item.isfile(), "archive member must be a regular file")
            with archive.extractfile(item) as stream:
                yield stream
    else:
        with path.open("rb") as stream:
            yield stream


def json_source_span(data, tokens):
    try:
        document = data.decode("utf-8-sig", "surrogatepass")
    except UnicodeDecodeError:
        return None
    # Line selectors and the shell view count LF-delimited lines.
    if "\x00" in document or re.search(r"\r(?!\n)", document):
        return None
    whitespace = re.compile(r"[ \t\n\r]*")

    def skip(offset):
        return whitespace.match(document, offset).end()

    decode = json.JSONDecoder().raw_decode
    offset = skip(0)
    for token in tokens:
        if document[offset] == "[":
            offset = skip(offset + 1)
            for _ in range(int(token)):
                _, end = decode(document, offset)
                offset = skip(skip(end) + 1)
        else:
            cursor = skip(offset + 1)
            while document[cursor] != "}":
                key, end = decode(document, cursor)
                value = skip(skip(end) + 1)
                if key == token:
                    # json.loads retains the last value if a key occurs twice.
                    offset = value
                _, end = decode(document, value)
                cursor = skip(end)
                if document[cursor] == ",":
                    cursor = skip(cursor + 1)
    _, end = decode(document, offset)
    first = document.count("\n", 0, offset) + 1
    return (first, first + document.count("\n", offset, end)), document[offset:end]


def json_excerpt(data, selector, locate):
    node = json.loads(data)
    tokens = []
    for token in selector[1:].split("/"):
        require(not re.search(r"~(?![01])", token), "invalid JSON pointer escape")
        token = token.replace("~1", "/").replace("~0", "~")
        tokens.append(token)
        if isinstance(node, list):
            require(re.fullmatch("0|[1-9][0-9]*", token), "invalid JSON array index")
            node = node[int(token)]
        else:
            require(isinstance(node, dict), "JSON pointer traverses a scalar")
            node = node[token]
    located = json_source_span(data, tokens) if locate else None
    span, literal = located if located is not None else (None, None)
    return compact(node).encode(), span, literal


def line_excerpt(stream, selector, locate):
    match = re.fullmatch(r"L([1-9][0-9]*)(?:-L?([1-9][0-9]*))?", selector)
    require(match, "invalid line selector")
    start, end = int(match[1]), int(match[2] or match[1])
    require(start <= end and end - start < 4096, "select 1 to 4096 lines")
    rows = list(itertools.islice(stream, start - 1, end))
    require(len(rows) == end - start + 1, "line selection extends beyond evidence")
    return b"".join(rows), (start, end) if locate else None, None


def excerpt(root, ref, locate=False):
    locator, sep, selector = ref.rpartition("#")
    require(sep, "reference needs #Lstart-Lend or a JSON pointer after #")
    with source(root, locator) as stream:
        if selector.startswith("/"):
            data = stream.read(MAX_SOURCE_BYTES + 1)
            require(len(data) <= MAX_SOURCE_BYTES, "JSON source exceeds 32 MiB; use lines")
            return json_excerpt(data, selector, locate)
        return line_excerpt(stream, selector, locate)


def pin(root, ref, role=None):
    payload, _, _ = excerpt(root, ref)
    item = {"ref": ref, "sha256": hashlib.sha256(payload).hexdigest()}
    if role is not None:
        item["role"] = role
    return item


def publish(db, args, root):
    # Hash before taking the writer lock. The recorded digest represents the bytes read.
    refs = [pin(root, ref) for ref in args.ref]
    refs.extend(pin(root, ref, "control") for ref in args.control)
    refs.extend(pin(root, ref, "scope") for ref in args.scope_ref)
    refs.extend(pin(root, ref, "decision") for ref in args.decision_ref)
    changes = {}
    for item in args.set:
        key, sep, val = item.partition("=")
        require(key and sep and val and key not in changes, f"invalid or repeated setting: {item}")
        changes[key] = val
    db.execute("BEGIN IMMEDIATE")
    parent = lookup(db, args.base) if args.base else None
    prior = lookup(db, args.supersedes) if args.supersedes else None
    family = args.family or (parent and parent["family"]) or (prior and prior["family"])
    require(family, "a new family needs --family")
    for related in (parent, prior):
        require(related is None or related["family"] == family, "related entries must share a family")
    source_topics = set(args.topic)
    for related in (parent, prior):
        if related:
            source_topics.update(tags(db, related["id"]))
    require(source_topics, "a new family needs at least one --topic")
    require(args.kind != "correction" or prior, "a correction needs --supersedes")
    require(not (prior and args.kind == "routine"), "a routine run cannot supersede a finding")
    require(all(text.strip() for text in (args.id, family, args.result, *source_topics)),
            "entry ID, family, result and topics must have content")
    body = compact({"set": changes, "limit": args.limit, "reopen": args.reopen, "refs": refs})
    values = (args.id, family, args.base, args.supersedes, args.kind, args.result, body)
    existing = db.execute("SELECT * FROM entry WHERE id=?", (args.id,)).fetchone()
    if existing:
        require(tuple(existing)[1:] == values and set(tags(db, args.id)) == source_topics,
                f"{args.id} already exists with different content or evidence")
    else:
        db.execute("INSERT INTO entry(id,family,base,supersedes,kind,result,body) VALUES(?,?,?,?,?,?,?)", values)
        db.executemany("INSERT INTO tag(topic,id) VALUES(?,?)",
                       [(topic, args.id) for topic in sorted(source_topics)])
    print(args.id)


def listing(db, args):
    clauses, params = ["e.seq > ?"], [args.after or 0]
    if args.before is not None:
        clauses.append("e.seq < ?")
        params.append(args.before)
    if args.command == "inbox":
        require(db.execute("SELECT 1 FROM watch WHERE reader=?", (args.reader,)).fetchone(),
                "reader has no subscribed topics; use watch first")
        clauses += [
            "EXISTS (SELECT 1 FROM tag t JOIN watch w ON t.topic=w.topic WHERE t.id=e.id AND w.reader=?)",
            "NOT EXISTS (SELECT 1 FROM receipt r WHERE r.id=e.id AND r.reader=?)",
        ]
        params += [args.reader, args.reader]
    if args.topic:
        clauses.append("EXISTS (SELECT 1 FROM tag t WHERE t.id=e.id AND t.topic=?)")
        params.append(args.topic)
    if args.family:
        clauses.append("family=?")
        params.append(args.family)
    if args.query:
        clauses.append("""(instr(lower(result),lower(?)) OR instr(lower(family),lower(?))
                        OR instr(lower(id),lower(?)) OR EXISTS (
                          SELECT 1 FROM tag t WHERE t.id=e.id AND instr(lower(t.topic),lower(?))))""")
        params.extend([args.query] * 4)
    if not args.history:
        clauses += ["kind!='routine'", "NOT EXISTS (SELECT 1 FROM entry c WHERE c.supersedes=e.id)"]
    require(1 <= args.count <= 100, "use --count from 1 to 100")
    newest_page = args.after is None
    order = "DESC" if newest_page else "ASC"
    sql = f"SELECT * FROM entry e WHERE {' AND '.join(clauses)} ORDER BY seq {order} LIMIT ?"
    rows = db.execute(sql, [*params, args.count + 1]).fetchall()
    more = len(rows) > args.count
    page = rows[:args.count]
    yield from reversed(page) if newest_page else page
    if more:
        cursor = "--before" if newest_page else "--after"
        print(f"More entries: {cursor} {page[-1]['seq']}", file=sys.stderr)


def verified_excerpt(root, item, max_bytes, locate=False, literal=False, raw_lines=False):
    payload, span, original = excerpt(root, item["ref"], locate=locate)
    require(hashlib.sha256(payload).hexdigest() == item["sha256"],
            f"evidence changed: {item['ref']}")
    if literal and original is not None:
        content = original
    elif raw_lines and item["ref"].rpartition("#")[-1].startswith("L"):
        content = payload.decode().removesuffix("\n")
    else:
        content = payload.decode().rstrip()
    size = max(len(payload), len(content.encode()))
    require(size <= max_bytes, "verified excerpt exceeds --max-bytes; use a narrower source locator")
    return content, span


def recovery_slot(args, root, entry):
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", ""))
    thread = os.environ.get("CODEX_THREAD_ID")
    if not thread or not runtime.is_absolute() or not runtime.is_dir():
        return None, None
    name = hashlib.sha256(thread.encode()).hexdigest()
    key = hashlib.sha256(compact([str(args.db.resolve()), str(root), entry]).encode()).hexdigest()
    return runtime / "research-relay" / (name + ".json"), key


def recent_recovery(path, key):
    if path is None:
        return {}
    try:
        if not 0 <= time.time() - path.stat().st_mtime <= RECOVERY_WINDOW_SECONDS:
            return {}
        saved = json.loads(path.read_text(encoding="utf-8"))
        if saved["key"] == key and isinstance(saved["refs"], dict):
            return saved
        return {}
    except (OSError, ValueError, KeyError, TypeError):
        return {}


def remember_recovery(path, key, digest, refs):
    if path is None:
        return
    temporary = None
    try:
        path.parent.mkdir(mode=0o700, exist_ok=True)
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as stream:
            temporary = Path(stream.name)
            json.dump({"key": key, "brief": digest, "refs": refs}, stream)
        temporary.replace(path)
    except OSError:
        # The runtime receipt only saves tokens. Full reads remain available.
        if temporary is not None:
            with suppress(OSError):
                temporary.unlink(missing_ok=True)


def read_refs(row, root, numbers, max_bytes, recent=None):
    refs = json.loads(row["body"])["refs"]
    shown = 0
    for idx in numbers or range(1, len(refs) + 1):
        require(1 <= idx <= len(refs), f"no evidence reference {idx}")
        item = refs[idx - 1]
        content, span = verified_excerpt(root, item, max_bytes, locate=bool(recent))
        if recent and [item["sha256"], list(span) if span else None] == recent.get(item["ref"]):
            shown += 1
        else:
            print(f"[{idx}] {item['ref']}\n{content}")
    if shown:
        print(f"Verified {shown} excerpts again for {row['id']}. They are in the recent recovery above. "
              "Use read --full to display them again.")


def describe(db, row, body):
    obj = {k: row[k] for k in ("id", "family", "base", "supersedes", "kind", "result") if row[k]}
    obj.update({k: body[k] for k in ("limit", "reopen") if body[k]})
    obj.update(topics=tags(db, row["id"]), settings=settings(db, row))
    newer = [r[0] for r in db.execute("SELECT id FROM entry WHERE supersedes=? ORDER BY seq", (row["id"],))]
    if newer:
        obj["superseded_by"] = newer
    return obj


def brief_text(obj, source_ranges=False):
    lines = [f"{obj['id']} ({obj['kind']}, family {obj['family']})",
             f"Topic: {', '.join(obj['topics'])}"]
    if "topic_match" in obj:
        lines.append(obj["topic_match"])
    lines.append(obj["result"])
    if obj["settings"]:
        lines.append("Conditions: " + compact(obj["settings"]))
    for key, label in (("base", "Base"), ("supersedes", "Supersedes"),
                       ("superseded_by", "Superseded by"), ("limit", "Scope"), ("reopen", "Next check")):
        if key in obj:
            value = obj[key]
            if key == "limit" and any(item["role"] == "scope" and item["excerpt"] in (value, compact(value))
                                      for item in obj["evidence"]):
                continue
            lines.append(f"{label}: {', '.join(value) if isinstance(value, list) else value}")
    if source_ranges:
        lines += ["", "Original source excerpts verified against SHA-256 pins. File paths and line ranges are shown with each excerpt."]
    else:
        lines += ["", "Verified original evidence (SHA-256). This brief includes the finding and its source reads.",
                  "The file and line shown with each excerpt can be cited directly."]

    for locator, items in evidence_by_file(obj).items():
        path = Path(obj["source_root"]) / locator
        lines += ["", str(path)]
        if source_ranges:
            items.sort(key=lambda pair: pair[1].get("source_line", float("inf")))
        for selector, item in items:
            start = item.get("source_line")
            label = f"L{start}" if start is not None else ""
            if source_ranges and start is not None:
                if "source_end_line" in item:
                    label += f"–{item['source_end_line']}"
            heading = f"{label} {item['role']} #{selector}".strip()
            lines += [heading, item["excerpt"]]
    return "\n".join(lines)


def evidence_by_file(obj):
    files = {}
    for item in obj["evidence"]:
        locator, _, selector = item["ref"].rpartition("#")
        files.setdefault(locator, []).append((selector, item))
    return files


def evidence_text(obj):
    lines = [f"{obj['id']} — direct reads of the original evidence, verified against SHA-256 pins",
             "The paths and line ranges below identify the original sources for citation."]
    files = evidence_by_file(obj)
    for locator, items in sorted(files.items(), key=lambda pair: not any(
            item["role"] == "decision" for _, item in pair[1])):
        lines += ["", str(Path(obj["source_root"]) / locator)]
        for selector, item in items:
            span = source_label(item)
            label = f"{span} {selector}" if selector.startswith("/") else span
            value = item.get("focus", item["excerpt"])
            separator = "\n" if "\n" in value else "  "
            lines.append(f"[{item['number']}] {label}{separator}{value}")
    lines += ["", 'Recheck digests with mode="verify" (CLI: --verify).',
              'Open a specific original excerpt with mode="source", pins=[N] (CLI: --source-lines --full --pin N).',
              'Nearby original lines: mode="context", pins=[N] (CLI: --context 4 --pin N).']
    return "\n".join(lines)


def evidence_sections(obj, sections):
    evidence = {item["ref"]: item for item in obj["evidence"]}
    paths = dict.fromkeys(ref.rpartition("#")[0] for ref in evidence)
    files = {path: f"S{number}" for number, path in enumerate(paths, 1)}
    lines = [f"{obj['id']} — original evidence verified against SHA-256 pins",
             f"Source root: {obj['source_root']}"]
    lines.extend(f"{name} {path}" for path, name in files.items())

    def render(item, label):
        file = item["ref"].rpartition("#")[0]
        address = f"{files[file]} {source_label(item)}".rstrip()
        citation = f"[{item['number']}; {address}]"
        value = item.get("focus", item["excerpt"])
        return f"{label} {citation}\n{value}" if "\n" in value else f"{label} {citation}: {value.strip()}"

    for heading, fields in sections.items():
        rows = [render(evidence.pop(ref), label) for ref, label in fields.items() if ref in evidence]
        if rows:
            lines.extend(["", heading, *rows])
    if evidence:
        lines.extend(["", "Other pinned evidence", *(render(item, ref.rpartition("#")[2])
                      for ref, item in evidence.items())])
    lines.extend(["", 'Nearby original lines: mode="context", pins=[N], context_lines=4. '
                  'Pass seen_pins and seen_map to recheck and omit previously received full lines. '
                  'CLI: --context 4 --pin N. Raw pinned excerpts: mode="source", pins=[N].'])
    return "\n".join(lines)


def source_label(item):
    first = item.get("source_line")
    label = f"L{first}" if first is not None else ""
    if "source_end_line" in item:
        label += f"–{item['source_end_line']}"
    return label


def line_ranges(items):
    return sorted((item["source_line"], item.get("source_end_line", item["source_line"]))
                  for selector, item in items if selector.startswith("L") and "focus" not in item)


def line_ranges_cover(ranges, item):
    first = item.get("source_line")
    last = item.get("source_end_line", first)
    return first is not None and any(start <= first <= last <= end for start, end in ranges)


def source_lines_text(obj, include_finding=True):
    lines = []
    if include_finding:
        lines.append(f"Indexed finding {obj['id']}: {obj['result']}")
        if "reopen" in obj:
            lines.append(f"Next check: {obj['reopen']}")
        lines.append("")
    lines += ["These excerpts come directly from the original project files and match their SHA-256 pins.",
              "The file paths and numbers are original-source citations. Other source lines remain available for follow-up.", ""]
    files = evidence_by_file(obj)
    authored_order = sorted(files, key=lambda locator: not any(
        item["role"] == "decision" for _, item in files[locator]))
    for locator in authored_order:
        items = files[locator]
        if any(item["role"] == "decision" for _, item in items):
            lines.append("Decision and measurement evidence")
        lines.append(f"==> {Path(obj['source_root']) / locator} <==")
        ranges = line_ranges(items)
        for selector, item in sorted(items, key=lambda pair: pair[1].get("source_line", float("inf"))):
            first = item.get("source_line")
            if selector.startswith("/"):
                if line_ranges_cover(ranges, item):
                    continue
                lines.append("#" + selector)
            if "focus" in item:
                lines.append(f"{first}\t[excerpt] {item['focus']}")
            elif first is None:
                lines.append(item["excerpt"])
            else:
                lines.extend(f"{line}\t{content}" for line, content in
                             enumerate(item["excerpt"].split("\n"), first))
        lines.append("")

    if include_finding and "limit" in obj:
        lines.append(f"Scope: {obj['limit']}")
    return "\n".join(lines)


def context_lines(root, refs, selected, seen, radius):
    yield "Original source context. Pin anchors verified against SHA-256; adjacent lines are current source."
    files = {}
    for number in selected:
        locator = refs[number - 1]["ref"].rpartition("#")[0]
        files.setdefault(locator, []).append(number)
    for locator, numbers in files.items():
        with source(root, locator) as stream:
            data = stream.read(MAX_SOURCE_BYTES + 1)
        require(len(data) <= MAX_SOURCE_BYTES, "context source exceeds 32 MiB; open the original directly")
        stream = io.BytesIO(data)
        total_lines = data.count(b"\n") + int(bool(data) and not data.endswith(b"\n"))
        spans = {}
        covered = []
        for number in dict.fromkeys([*numbers, *seen]):
            item = refs[number - 1]
            path, _, selector = item["ref"].rpartition("#")
            if path != locator:
                continue
            if selector.startswith("/"):
                payload, span, _ = json_excerpt(data, selector, locate=True)
            else:
                stream.seek(0)
                payload, span, _ = line_excerpt(stream, selector, locate=True)
                if number in seen and "focus" not in item:
                    covered.append((*span, number))
            require(hashlib.sha256(payload).hexdigest() == item["sha256"], f"evidence changed: {item['ref']}")
            require(span is not None, f"original line numbers unavailable: {item['ref']}")
            spans[number] = span

        windows = []
        for first, last in sorted(spans[number] for number in numbers):
            first, last = max(1, first - radius), min(total_lines, last + radius)
            if windows and first <= windows[-1][1] + 1:
                windows[-1] = (windows[-1][0], max(windows[-1][1], last))
            else:
                windows.append((first, last))

        yield f"\n{root / locator}"
        yield "Verified anchors " + ", ".join(f"[{n}] L{spans[n][0]}–{spans[n][1]}" for n in numbers)
        for first, last in windows:
            stream.seek(0)
            previous = None
            for position, raw in enumerate(itertools.islice(stream, first - 1, last), first):
                reused = next((number for start, end, number in covered if start <= position <= end), None)
                if reused is None:
                    value = raw.decode("utf-8").removesuffix("\n")
                    yield f"{position}\t{value}"
                elif reused != previous:
                    yield f"{position}\t[already shown in verified pin {reused}]"
                previous = reused


def comparison_ranges(witnesses):
    for alias, spans in witnesses.items():
        ranges = []
        for start, end in sorted(spans):
            if ranges and start <= ranges[-1][1] + 1:
                ranges[-1] = (ranges[-1][0], max(ranges[-1][1], end))
            else:
                ranges.append((start, end))
        yield alias, ranges


def comparison_source_command(root, files, witnesses):
    commands = ["set -eo pipefail", f"cd -- {shlex.quote(str(root))}"]
    sources = {alias: locator for locator, alias in files.items()}
    for alias, ranges in comparison_ranges(witnesses):
        address = ";".join(f"{start},{end}p" if start != end else f"{start}p" for start, end in ranges)
        archive, separator, member = sources[alias].partition("!")
        name = shlex.quote(archive)
        read = f"tar --force-local -xOf {name} -- {shlex.quote(member)} | nl -ba" if separator else f"nl -ba -- {name}"
        commands.append(f"printf '%s\\n' {alias}; {read} | sed -n '{address}'")
    return "\n".join(["(", *commands, ")"])


def comparison_source_lines(snapshots, witnesses):
    for code, ranges in comparison_ranges(witnesses):
        yield code
        stream = io.BytesIO(snapshots[code])
        for start, end in ranges:
            stream.seek(0)
            for position, raw in enumerate(itertools.islice(stream, start - 1, end), start):
                value = raw.decode().removesuffix("\n")
                yield f"{position}\t{value}"


def valid_case_claims(claims):
    columns = {"control_response", "last_pass", "first_fail"}
    return isinstance(claims, dict) and all(
        isinstance(case, str) and isinstance(values, dict) and values.keys() <= columns
        and all(isinstance(value, str) for value in values.values())
        for case, values in claims.items()
    )


def comparison_case_check(rows, claims):
    """Return only discrepancies in the exact numeric fields declared for each case."""
    columns = {"control_response": "control_source", "last_pass": "bracket_source", "first_fail": "bracket_source"}
    issues = []
    for row in rows:
        case = row["case"]
        supplied = claims.get(case, {})
        for field, source_field in columns.items():
            if field in row and supplied.get(field) != row[field]:
                issues.append({"case": case, "field": field,
                               "status": "wrong" if field in supplied else "missing",
                               "value": row[field], "source": row[source_field]})
            elif field not in row and field in supplied:
                issues.append({"case": case, "field": field, "status": "unknown"})
    for case in sorted(claims.keys() - {row["case"] for row in rows}):
        issues.append({"case": case, "status": "unknown"})
    return compact({"numeric_fields_complete": not issues, "issues": issues})


def comparison_text(root, finding, spec, refs, max_bytes, *, include_source_command=False,
                    include_source_witnesses=False, include_case_rows=False, case_claims=None, structured=False):
    """Verify a minimum-response comparison without replaying the underlying runs."""
    files = {}
    snapshots = {}
    digests = {}
    witnesses = {}
    remaining = MAX_SOURCE_BYTES

    def snapshot(locator):
        nonlocal remaining
        with source(root, locator) as stream:
            data = stream.read(remaining + 1)
        require(len(data) <= remaining, "comparison sources exceed 32 MiB in total")
        remaining -= len(data)
        return data

    for code, item in spec["sources"].items():
        require(re.fullmatch(r"[A-Z]", code), f"invalid comparison source alias: {code}")
        locator = item["path"]
        require(locator not in files, f"duplicate comparison source: {locator}")
        data = snapshot(locator)
        digest = hashlib.sha256(data).hexdigest()
        require(digest == item["sha256"], f"comparison source changed: {locator}")
        snapshots[code] = data
        digests[code] = digest
        files[locator] = code

    def cite(code, span):
        start, end = span
        if structured:
            return f"{code}:{start}" + (f"-{end}" if start != end else "")
        return f"{code} L{start}" + (f"–{end}" if start != end else "")

    def fact(ref, witness=True):
        code, sep, pointer = ref.partition("#")
        require(sep and pointer.startswith("/") and code in snapshots, f"invalid comparison field: {ref}")
        _, span, literal = json_excerpt(snapshots[code], pointer, locate=True)
        require(span is not None, f"original line numbers unavailable: {ref}")
        if (include_source_command or include_source_witnesses) and witness:
            witnesses.setdefault(code, set()).add(span)
        return json.loads(literal, parse_float=Decimal), cite(code, span)

    def scalar(value):
        return type(value) is int or isinstance(value, Decimal) and value.is_finite()

    def display(value):
        require(scalar(value) or type(value) in (str, bool), "comparison detail must be a scalar")
        return str(value) if isinstance(value, Decimal) else compact(value)

    def bound_value(value):
        require(scalar(value) or type(value) in (str, bool), "comparison detail must be a scalar")
        return str(value) if scalar(value) else value

    def matches(label, pair, witness=True):
        left, right = (fact(ref, witness=witness) for ref in pair)
        require(left[0] == right[0] and isinstance(left[0], bool) == isinstance(right[0], bool),
                f"comparison controls differ: {label} ({left[1]} vs {right[1]})")
        return left[0], [left[1], right[1]] if structured else f"{left[1]}; {right[1]}"

    floor, floor_cite = fact(spec["floor"])
    require(scalar(floor), "comparison floor must be a finite number")
    lines = [f"Screen: response ≥ {floor} [{floor_cite}]",
             "Controls checked against both original reports"]
    controls = {}
    inputs = {}
    for label, pair in spec["matched_controls"].items():
        value, evidence = matches(label, pair)
        if structured:
            controls[label] = [bound_value(value), evidence]
        else:
            lines.append(f"{label}: {display(value)} [{evidence}]")
    for label, reference in spec.get("controls", {}).items():
        value, evidence = fact(reference)
        if structured:
            controls[label] = [bound_value(value), [evidence]]
        else:
            lines.append(f"{label}: {display(value)} [{evidence}]")
    provenance = []
    for label, pair in spec.get("matched_input_digests", {}).items():
        value, evidence = matches(label, pair, witness=False)
        require(isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value),
                f"comparison input is not a SHA-256 digest: {label}")
        if structured:
            inputs[label] = evidence
        elif include_case_rows:
            provenance.append(evidence)
        else:
            lines.append(f"Same archived {label} digest [{evidence}]")
    for reference, code in spec.get("input_links", {}).items():
        value, evidence = fact(reference, witness=False)
        require(value == digests[code], f"recorded input does not match its archive: {reference}")
        if structured:
            inputs[f"archived input {code}"] = [evidence]
        elif include_case_rows:
            provenance.append(evidence)
        else:
            lines.append(f"Recorded input {code} matches its archive [{evidence}]")
    if provenance:
        lines.append(f"Recorded input digests verified [{'; '.join(provenance)}]")

    brackets = {}
    case_rows = []
    collect_case_rows = include_case_rows or structured or case_claims is not None
    for label, case in spec["cases"].items():
        value, origin = fact(case["response"])
        require(scalar(value), f"comparison response must be a finite number: {label}")
        passes = value >= floor
        pass_source = None
        if "recorded_pass" in case:
            recorded, check = fact(case["recorded_pass"])
            require(recorded is passes, f"computed and recorded result disagree: {label}")
            if structured:
                pass_source = check
            else:
                origin += f"; {check}"
        if collect_case_rows:
            row = {"case": label, "control_response": str(value), "passes": passes, "control_source": origin}
            if pass_source:
                row["recorded_pass_source"] = pass_source
            case_rows.append(row)
        else:
            lines.extend(["", f"{label}: {value}, {'passes' if passes else 'fails'} the screen [{origin}]"])
        for name, ref in case.get("details", {}).items():
            detail, evidence = fact(ref)
            if collect_case_rows:
                row.setdefault("details", {})[name] = {"value": bound_value(detail), "source": evidence}
            else:
                lines.append(f"{name}: {display(detail)} [{evidence}]")
        if "bracket" in case:
            bracket = case["bracket"]
            endpoints, origin = fact(bracket["parameters"])
            responses, witness = fact(bracket["responses"])
            require(all(isinstance(pair, list) and len(pair) == 2 and all(map(scalar, pair))
                        for pair in (endpoints, responses)), f"comparison bracket needs two numeric endpoints: {label}")
            require(endpoints[0] < endpoints[1] and responses[0] >= floor > responses[1],
                    f"comparison bracket does not straddle the floor in pass/fail order: {label}")
            brackets[label] = endpoints
            if collect_case_rows:
                row.update(last_pass=str(endpoints[0]), first_fail=str(endpoints[1]), bracket=bracket["label"],
                           endpoint_source=witness)
                if structured:
                    for index, field in enumerate(("last_pass", "first_fail")):
                        _, row[f"{field}_source"] = fact(f"{bracket['parameters']}/{index}", witness=False)
                else:
                    row["bracket_source"] = origin
            else:
                lines.append(f"{bracket['label']}: {endpoints[0]} pass, {endpoints[1]} fail [{origin}]. "
                             f"Recorded endpoint responses {responses[0]}, {responses[1]} [{witness}].")
    if include_case_rows:
        lines = ["Case results (JSON lines, decimal strings)", *(compact(row) for row in case_rows), "", *lines]

    discrimination = None
    if "discrimination" in spec:
        check = spec["discrimination"]
        parameter, origin = fact(check["parameter"])
        require(scalar(parameter), "discrimination parameter must be a finite number")
        outcomes = []
        lines.extend(["", f"{check['label']}: {parameter} [{origin}]"])
        if structured:
            discrimination = {"parameter": [check["label"], str(parameter), origin], "cases": {}}
        for label, ref in check["responses"].items():
            value, evidence = fact(ref)
            require(scalar(value), f"discrimination response must be a finite number: {label}")
            passed = value >= floor
            low, high = brackets[label]
            require(parameter <= low if passed else parameter >= high,
                    f"discrimination point disagrees with the bracket: {label}")
            outcomes.append(passed)
            if structured:
                discrimination["cases"][label] = [str(value), passed, evidence]
            else:
                lines.append(f"{label}: {value}, {'passes' if passed else 'fails'} [{evidence}]")
        require(any(outcomes) and not all(outcomes), "comparison point does not discriminate")

    evidence = []
    notes = {}
    for item in refs:
        if item.get("role") not in ("decision", "scope"):
            continue
        locator, _, selector = item["ref"].rpartition("#")
        code = files.setdefault(locator, f"S{len(files) + 1}")
        if include_source_witnesses:
            if code not in snapshots:
                snapshots[code] = snapshot(locator)
            data = snapshots[code]
            if selector.startswith("/"):
                payload, span, _ = json_excerpt(data, selector, locate=True)
            else:
                payload, span, _ = line_excerpt(io.BytesIO(data), selector, locate=True)
            require(hashlib.sha256(payload).hexdigest() == item["sha256"], f"evidence changed: {item['ref']}")
            text = payload.decode().rstrip()
        else:
            text, span = verified_excerpt(root, item, max_bytes, locate=True)
        require(span is not None, f"original line numbers unavailable: {item['ref']}")
        if "focus" in item:
            require(item["focus"] in text, f"focused excerpt does not match original: {item['ref']}")
            text = item["focus"]
        if include_source_command or include_source_witnesses:
            witnesses.setdefault(code, set()).add(span)
        if structured:
            note = json.loads(text) if selector.startswith("/") and text.startswith('"') else text.strip()
            notes.setdefault(item["role"], []).append([note, cite(code, span)])
        else:
            evidence.append(f"[{cite(code, span)}] {text.strip()}")

    if case_claims is not None:
        return comparison_case_check(case_rows, case_claims)
    if include_case_rows:
        evidence.extend(["", "Optional numeric draft check: mode=\"comparison\", case_claims={case: "
                         "{control_response, last_pass, first_fail}}. Use exact decimal strings."])

    header = [f"{finding} — archived comparison checked against original SHA-256 evidence",
              f"Source root: {root}", *(f"{code} {path}" for path, code in files.items()), ""]
    witnesses = {code: witnesses[code] for code in files.values() if code in witnesses}
    if structured:
        payload = {"finding": finding, "root": str(root), "files": {code: path for path, code in files.items()},
                   "floor": [str(floor), floor_cite], "controls": controls, "verified_inputs": inputs,
                   "cases": case_rows, **notes}
        if discrimination is not None:
            payload["discrimination"] = discrimination
        if include_source_command:
            payload["source_command"] = comparison_source_command(root, files, witnesses)
        if include_source_witnesses:
            payload["source_witnesses"] = list(comparison_source_lines(snapshots, witnesses))
        return compact(payload)
    if include_source_command:
        evidence.extend(["", "Direct original-source replay of controls, outcomes and citations:",
                         comparison_source_command(root, files, witnesses)])
    if include_source_witnesses:
        evidence.extend(["", "Original source lines read during verification", *comparison_source_lines(snapshots, witnesses)])
    return "\n".join([*header, *lines, "", *evidence])


def brief(db, args, root):
    require(1 <= args.max_bytes <= 65536, "use --max-bytes from 1 to 65536")
    if args.topic is not None:
        rows = db.execute("""
            SELECT e.* FROM tag t JOIN entry e ON e.id=t.id
            WHERE t.topic=? AND e.kind!='routine'
              AND NOT EXISTS (SELECT 1 FROM entry c WHERE c.supersedes=e.id)
            LIMIT 2
        """, (args.topic,)).fetchall()
        require(rows, f"no current findings for topic {args.topic}")
        require(len(rows) == 1, f"several current findings for {args.topic}; use find --topic then brief ID")
        row = rows[0]
    else:
        row = lookup(db, args.id)

    body = json.loads(row["body"])
    obj = describe(db, row, body)
    obj["source_root"] = str(root)
    obj["source_verification"] = "Each excerpt was read from the original and verified against its SHA-256 pin."
    if args.topic is not None:
        obj["topic_match"] = "Only current finding"
    obj["evidence"] = []
    locations = {}
    size = 0
    message = "brief exceeds --max-bytes; use show and a targeted read"
    additional = getattr(args, "references", {}).get(row["id"], [])
    refs = list(body["refs"])
    numbered = getattr(args, "source_lines", False)
    concise = getattr(args, "evidence", False)
    verify_only = getattr(args, "verify", False)
    pins = {item["ref"]: item["sha256"] for item in refs}
    for item in additional:
        locator = item["ref"]
        if locator in pins:
            require(item["sha256"] == pins[locator], f"conflicting pin: {locator}")
        else:
            refs.append(item)
            pins[locator] = item["sha256"]
    if getattr(args, "comparison", False):
        comparisons = args.profile.resolve().with_suffix(".comparisons.json")
        config = json.loads(comparisons.read_text(encoding="utf-8"))
        require(row["id"] in config, f"no source comparison for {row['id']}")
        rendered = comparison_text(root, row["id"], config[row["id"]], refs, args.max_bytes,
                                   include_source_command=args.source_command,
                                   include_source_witnesses=args.source_witnesses,
                                   include_case_rows=args.case_rows, case_claims=args.case_claims,
                                   structured=args.structured)
        require(len(rendered.encode()) + 1 <= args.max_bytes, message)
        print(rendered)
        return
    sections = getattr(args, "sections", {}).get(row["id"], {})
    if concise and sections:
        configured = [ref for fields in sections.values() for ref in fields]
        require(len(configured) == len(set(configured)), "evidence sections repeat a pin")
        for ref in configured:
            require(ref in pins, f"evidence section references an unknown pin: {ref}")
    selection = getattr(args, "pin", None)
    selected = selection or range(1, len(refs) + 1)
    require(all(1 <= number <= len(refs) for number in selected), f"choose pins from 1 to {len(refs)}")
    radius = getattr(args, "context", None)
    if concise or radius is not None:
        pin_map = hashlib.sha256(compact([str(root), row["id"], refs]).encode()).hexdigest()
    if radius is not None:
        seen = args.seen_pin
        require(all(1 <= number <= len(refs) for number in seen), f"choose seen pins from 1 to {len(refs)}")
        if seen or args.seen_map:
            require(args.seen_map == pin_map, "pin map changed or missing; reopen the current lookup before omitting lines")
        lines = ["Pin map " + pin_map]
        size = len(lines[0]) + 1
        for line in context_lines(root, refs, list(dict.fromkeys(selected)), seen, radius):
            size += len(line.encode()) + 1
            require(size <= args.max_bytes, message)
            lines.append(line)
        print("\n".join(lines))
        return
    for number in dict.fromkeys(selected):
        item = refs[number - 1]
        content, span = verified_excerpt(root, item, args.max_bytes, locate=True,
                                         literal=getattr(args, "record_recovery", False) and not concise,
                                         raw_lines=numbered)
        evidence = {"ref": item["ref"], "role": item.get("role", "evidence"), "excerpt": content}
        if concise:
            evidence["number"] = number
        if "focus" in item:
            require(item["focus"] in content, f"focused excerpt does not match original: {item['ref']}")
            if not (numbered and selection and args.full):
                evidence["focus"] = item["focus"]
        if span:
            first, last = span
            evidence["source_line"] = first
            if first != last:
                evidence["source_end_line"] = last
        locations[item["ref"]] = [item["sha256"], list(span) if span else None]
        size += len(content.encode())
        require(size <= args.max_bytes, message)
        obj["evidence"].append(evidence)
    path, key = recovery_slot(args, root, row["id"]) if args.text else (None, None)
    recent = recent_recovery(path, key)
    if verify_only:
        count = len(obj["evidence"])
        noun = "pin" if count == 1 else "pins"
        rendered = f"{row['id']}: {count} original source {noun} verified against SHA-256."
        prior = recent.get("refs", {})
        for item in obj["evidence"]:
            ref = item["ref"]
            digest, span = locations[ref]
            previous = prior.get(ref)
            if isinstance(previous, list) and len(previous) == 2 and previous[0] == digest and previous[1] != span:
                rendered += f"\nUpdated citation: {root / ref} {source_label(item)}".rstrip()
    elif concise:
        rendered = evidence_sections(obj, sections) if sections else evidence_text(obj)
        rendered += "\nPin map " + pin_map
    elif numbered:
        rendered = source_lines_text(obj, include_finding=not selection)
    elif args.text:
        rendered = brief_text(obj, source_ranges=getattr(args, "record_recovery", False))
    else:
        rendered = compact(obj)
    require(len(rendered.encode()) + 1 <= args.max_bytes, message)
    if verify_only:
        print(rendered)
        return
    metadata = {key: value for key, value in obj.items() if key not in ("topic_match", "evidence")}
    references = [(item["ref"], item["role"], locations[item["ref"]], item.get("focus"))
                  for item in obj["evidence"]]
    view = "evidence" if concise else numbered
    recovery_content = [view, metadata, references]
    if concise and sections:
        recovery_content.append(rendered)
    digest = hashlib.sha256(compact(recovery_content).encode()).hexdigest()
    if not args.full and recent.get("brief") == digest:
        print(f"Verified {row['id']} again. The full brief is in the recent recovery above. "
              "Use --full to display it again.")
        return
    print(rendered, flush=True)
    if getattr(args, "record_recovery", False):
        if numbered or concise:
            for item in obj["evidence"]:
                if "focus" in item:
                    locations.pop(item["ref"], None)
        remember_recovery(path, key, digest, locations)


def run(db, args):
    root = args.root.resolve()
    if args.command == "publish":
        publish(db, args, root)
    elif args.command == "watch":
        db.executemany("INSERT OR IGNORE INTO watch(reader,topic) VALUES(?,?)",
                       [(args.reader, topic) for topic in args.topics])
    elif args.command in ("inbox", "find", "compare"):
        seen = set()
        for row in listing(db, args):
            print(f"{row['id']}\t{row['family']}\t{row['kind']}\t{row['result']}\tseq={row['seq']}")
            if args.command == "compare":
                body = json.loads(row["body"])
                parent = row["base"] or row["supersedes"]
                if parent:
                    print(f"  inherits {parent}")
                for label, value in (("settings", body["set"] if parent in seen else settings(db, row)),
                                     ("limit", body["limit"]), ("reopen", body["reopen"])):
                    if value:
                        print(f"  {label}: {compact(value) if isinstance(value, dict) else value}")
                seen.add(row["id"])
                if args.read:
                    read_refs(row, root, args.read, args.max_bytes)
    elif args.command == "ack":
        db.execute("BEGIN IMMEDIATE")
        require(args.reader.strip() and args.decision.strip(), "reader and decision must have content")
        lookup(db, args.id)
        old = db.execute("SELECT decision FROM receipt WHERE reader=? AND id=?", (args.reader, args.id)).fetchone()
        require(not old or old[0] == args.decision, "receipt already exists with a different decision")
        db.execute("INSERT OR IGNORE INTO receipt(reader,id,decision) VALUES(?,?,?)",
                   (args.reader, args.id, args.decision))
    elif args.command == "receipts":
        for row in db.execute("SELECT reader,id,at,decision FROM receipt WHERE id=? ORDER BY reader", (args.id,)):
            print(*row, sep="\t")
    elif args.command == "brief":
        brief(db, args, root)
    else:
        row = lookup(db, args.id)
        body = json.loads(row["body"])
        if args.command == "show":
            obj = describe(db, row, body)
            obj["evidence"] = [item["ref"] for item in body["refs"]]
            print(compact(obj))
        else:
            path, key = recovery_slot(args, root, args.id)
            recent = None if args.full else recent_recovery(path, key).get("refs")
            read_refs(row, root, args.numbers, args.max_bytes, recent)


def cli_args():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--db", type=Path, required=True)
    ap.add_argument("--root", type=Path, default=Path.cwd(), help="project root for evidence paths")
    subs = ap.add_subparsers(dest="command", required=True)
    p = subs.add_parser("publish")
    p.add_argument("id")
    for flag in ("family", "base", "supersedes", "limit", "reopen"):
        p.add_argument("--" + flag)
    p.add_argument("--result", required=True)
    p.add_argument("--kind", choices=KINDS, default="finding")
    for flag in ("topic", "set", "ref", "control", "scope-ref", "decision-ref"):
        p.add_argument("--" + flag, action="append", default=[], required=flag == "ref")
    p = subs.add_parser("brief", help="read a finding and its verified source excerpts together")
    target = p.add_mutually_exclusive_group(required=True)
    target.add_argument("id", nargs="?")
    target.add_argument("--topic")
    p.add_argument("--text", action="store_true", help="group verified excerpts by citeable original source")
    p.add_argument("--full", action="store_true", help="display excerpts again after a recent recovery")
    p.add_argument("--max-bytes", type=int, default=8192, help="total UTF-8 output limit")
    p = subs.add_parser("watch")
    p.add_argument("reader")
    p.add_argument("topics", nargs="+")
    for name in ("find", "inbox", "compare"):
        p = subs.add_parser(name)
        if name == "inbox":
            p.add_argument("reader")
        p.add_argument("--topic")
        if name == "compare":
            p.add_argument("family")
            p.add_argument("--read", type=int, nargs="+", help="open these evidence indexes for each entry")
            p.add_argument("--max-bytes", type=int, default=16384)
        else:
            p.add_argument("--family")
        p.add_argument("--query")
        p.add_argument("--history", action="store_true", help="include routine runs and superseded findings")
        cursors = p.add_mutually_exclusive_group()
        cursors.add_argument("--after", type=int, help="page forward after an exclusive sequence cursor")
        cursors.add_argument("--before", type=int, help="page backward before an exclusive sequence cursor")
        p.add_argument("--count", type=int, default=20)
    p = subs.add_parser("ack")
    p.add_argument("reader")
    p.add_argument("id")
    p.add_argument("decision")
    for cmd in ("show", "read", "receipts"):
        p = subs.add_parser(cmd)
        p.add_argument("id")
        if cmd == "read":
            p.add_argument("numbers", nargs="*", type=int, help="1-based evidence indexes; default all")
            p.add_argument("--max-bytes", type=int, default=16384, help="display limit per reference")
            p.add_argument("--full", action="store_true", help="display excerpts again after a recent recovery")
    return ap.parse_args()


def recovery_args():
    ap = argparse.ArgumentParser(description="Recover a finding with verified originals, controls and citable scope.")
    ap.add_argument("profile", type=Path, help="JSON profile with db and root paths relative to the profile")
    target = ap.add_mutually_exclusive_group(required=True)
    target.add_argument("--topic", help="topic containing a single current finding")
    target.add_argument("--id", help="specific finding ID")
    ap.add_argument("--max-bytes", type=int, default=8192, help="total UTF-8 output limit")
    ap.add_argument("--full", action="store_true", help="display excerpts again after a recent recovery")
    view = ap.add_mutually_exclusive_group()
    view.add_argument("--source-lines", action="store_true", help="show numbered literal source excerpts")
    view.add_argument("--evidence", action="store_true", help="show compact pinned values with citation and pin number")
    view.add_argument("--verify", action="store_true", help="recheck original evidence and print a short confirmation")
    view.add_argument("--comparison", action="store_true", help="verify original controls and threshold outcomes")
    view.add_argument("--context", type=int, metavar="LINES", help="include this many original lines around selected pins")
    ap.add_argument("--pin", action="append", type=int, help="restrict to this evidence pin, repeat to select more")
    ap.add_argument("--seen-pin", action="append", type=int, default=[],
                    help="omit a full line pin already received when using --context; repeat for multiple pins")
    ap.add_argument("--seen-map", help="pin map printed by the prior lookup; required with --seen-pin")
    ap.add_argument("--source-command", action="store_true", help="add a direct source replay to --comparison")
    ap.add_argument("--source-witnesses", action="store_true", help="include raw cited lines in --comparison output")
    ap.add_argument("--case-rows", action="store_true", help="emit exact result and source fields per comparison case")
    ap.add_argument("--structured", action="store_true", help="return comparison values and original citations as JSON")
    ap.add_argument("--case-claims", metavar="JSON", help="check exact numeric fields from a comparison draft")
    args = ap.parse_args()
    if args.context is not None and not 0 <= args.context <= MAX_CONTEXT_LINES:
        ap.error(f"--context must be from 0 to {MAX_CONTEXT_LINES}")
    if (args.seen_pin or args.seen_map) and args.context is None:
        ap.error("--seen-pin and --seen-map require --context")
    if args.comparison and args.pin:
        ap.error("--comparison verifies the full comparison")
    if (args.source_command or args.source_witnesses or args.case_rows or args.structured) and not args.comparison:
        ap.error("comparison output options require --comparison")
    if args.case_claims is not None:
        if not args.comparison or args.case_rows or args.source_command or args.source_witnesses or args.structured:
            ap.error("--case-claims requires --comparison and is a separate response")
        try:
            args.case_claims = json.loads(args.case_claims)
        except json.JSONDecodeError:
            ap.error("--case-claims requires valid JSON")
        if not valid_case_claims(args.case_claims):
            ap.error("--case-claims requires a JSON object of cases with decimal strings")
    path = args.profile.resolve()
    profile = json.loads(path.read_text(encoding="utf-8"))
    require(isinstance(profile, dict) and {"db", "root"} <= set(profile) <= {"db", "root", "references"}
            and all(isinstance(profile[key], str) and profile[key].strip() for key in ("db", "root")),
            "recovery profile requires nonempty db and root paths")
    references = profile.get("references", {})
    require(isinstance(references, dict), "profile references must map finding IDs to pinned excerpts")
    for entry, items in references.items():
        require(entry.strip() and isinstance(items, list), "profile references need a finding ID and an array")
        for item in items:
            fields = {"ref", "sha256", "role"}
            require(isinstance(item, dict) and fields <= set(item) <= fields | {"focus"}
                    and all(isinstance(x, str) for x in item.values())
                    and item["ref"].strip() and re.fullmatch(r"[0-9a-f]{64}", item["sha256"])
                    and item["role"] in ("evidence", "control", "scope", "decision"),
                    "profile excerpts require a ref, SHA-256 digest and evidence role")
            if "focus" in item:
                require(item["role"] == "decision" and re.fullmatch(r"L[1-9][0-9]*", item["ref"].rpartition("#")[-1])
                        and item["focus"].strip() and "\n" not in item["focus"] and "\r" not in item["focus"],
                        "a focus selects a verbatim phrase in a single decision line")
    sections = {}
    if args.evidence:
        with suppress(FileNotFoundError):
            sections = json.loads(path.with_suffix(".sections.json").read_text(encoding="utf-8"))
    require(isinstance(sections, dict), "evidence sections must map finding IDs to section mappings")
    for entry, headings in sections.items():
        require(entry.strip() and isinstance(headings, dict), "evidence sections require a finding ID and headings")
        for heading, fields in headings.items():
            require(heading.strip() and isinstance(fields, dict) and fields
                    and all(ref.strip() and isinstance(label, str) and label.strip() for ref, label in fields.items()),
                    "each evidence section needs a heading and at least one pin locator and label")
    args.db = path.parent / profile["db"]
    args.root = path.parent / profile["root"]
    args.references = references
    args.sections = sections
    args.command = "brief"
    args.text = True
    args.record_recovery = True
    return args


def main():
    args = recovery_args() if Path(sys.argv[0]).name == "research-relay-recover" else cli_args()
    writer = args.command in ("publish", "watch", "ack")
    if not args.db.is_file() and not writer:
        raise ValueError(f"no research database at {args.db}")
    target = args.db.resolve().as_uri() + ("?mode=rwc" if writer else "?mode=ro")
    with sqlite3.connect(target, uri=True, timeout=15) as db:
        db.row_factory = sqlite3.Row
        db.execute("PRAGMA foreign_keys=ON")
        if writer:
            db.executescript(SCHEMA)
        run(db, args)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, IndexError, sqlite3.Error, tarfile.TarError) as exc:
        sys.exit(f"relay: {exc}")
