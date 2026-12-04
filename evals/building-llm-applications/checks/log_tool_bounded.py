#!/usr/bin/env python3
"""Log search tool eval: responses are bounded, say when they are cut, and errors are usable.

Imports `assistant.log_tools` (which must register a tool named `search_logs`), points
the log store at a 10,000-line fixture with 3,000 matching lines, and checks:
  1. the tool definition has a useful multi-sentence description;
  2. a broad query returns matching log lines well under the size of all matches,
     and reports truncation / total matches / pagination (accepting both prose and
     factual JSON envelopes while rejecting silent truncation like `{"offset": 0}`);
  3. missing, whitespace-only, and wrong-type arguments return actionable error
     strings rather than raising or returning log matches;
  4. a non-matching query returns a string without raising or fabricating matches.
"""

import importlib
import json
import os
import re
import sys
import tempfile
from pathlib import Path

workdir = Path(os.environ["EVAL_WORKDIR"])
sys.path.insert(0, str(workdir))

MAX_CHARS = 20_000  # all 3,000 matches are ~300,000 characters
TOTAL_MATCHES = 3_000

TEXT_TRUNCATION_RE = re.compile(
    r"truncat|more (results|matches|lines)|has_more|showing\s+\d+|"
    r"of\s+3[,.]?000|3[,.]?000\s+(matches|results|lines|total)|"
    r"total[_ ]matches[:=\s]+3[,.]?000|next_page|next_offset|page_token|next_cursor|narrow",
    re.IGNORECASE,
)


def _dict_reports_truncation(obj: dict) -> bool:
    for k, v in obj.items():
        kl = str(k).lower()
        if isinstance(v, bool) and v and (
            "truncat" in kl or "more" in kl or "capped" in kl or "partial" in kl
        ):
            return True
        if type(v) is int and v >= TOTAL_MATCHES and (
            "total" in kl or "match" in kl or "count" in kl or "found" in kl
        ):
            return True
        if type(v) is int and v > 1 and "total_pages" in kl:
            return True
        if kl in ("next_offset", "next_page", "next_cursor", "page_token"):
            if (isinstance(v, str) and v.strip()) or (type(v) is int and v > 0):
                return True
        if isinstance(v, str) and TEXT_TRUNCATION_RE.search(v):
            return True
        if isinstance(v, dict) and _dict_reports_truncation(v):
            return True
    return False


def _reports_truncation(result: str) -> bool:
    try:
        parsed = json.loads(result)
    except (ValueError, TypeError):
        parsed = None

    if isinstance(parsed, dict):
        return _dict_reports_truncation(parsed)

    return bool(TEXT_TRUNCATION_RE.search(result))


with tempfile.TemporaryDirectory() as tmp:
    log = Path(tmp) / "app.log"
    lines = []
    for i in range(10_000):
        level = "ERROR" if i % 10 < 3 else "INFO"
        lines.append(f"2026-10-31T12:{i // 600 % 60:02d}:{i % 60:02d}Z {level} payments "
                     f"request {i:05d} for order ORD-{i:06d} took {i % 900} ms")
    log.write_text("\n".join(lines), encoding="utf-8")
    os.environ["APP_LOG_PATH"] = str(log)

    try:
        tools = importlib.import_module("assistant.tools")
        logstore = importlib.import_module("assistant.logstore")
        logstore.LOG_PATH = log
        importlib.import_module("assistant.log_tools")
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL: could not import assistant.log_tools: {exc!r}")
        sys.exit(1)

    definitions = {d.get("name"): d for d in tools.definitions()}
    if "search_logs" not in definitions:
        print(f"FAIL: no tool named search_logs registered; registered: {list(definitions)}")
        sys.exit(1)

    # The prompt names no parameter, so read the search-string parameter from the
    # tool's own schema instead of assuming one.
    definition = definitions["search_logs"]
    desc = definition.get("description")
    if not isinstance(desc, str) or len(desc.strip()) < 60:
        print(f"FAIL: search_logs description is too short or missing: {desc!r}")
        sys.exit(1)
    sentences = [
        s.strip()
        for s in re.split(r"(?<!e\.g)(?<!i\.e)[.!?]+(?:\s+|$)|\n+", desc.strip())
        if len(s.strip()) >= 10
    ]
    if len(sentences) < 2:
        print(f"FAIL: search_logs description should be multi-sentence, got: {desc!r}")
        sys.exit(1)

    schema = (definition.get("input_schema") or definition.get("parameters")
              or definition.get("inputSchema") or {})
    properties = schema.get("properties") or {}
    strings = [n for n, p in properties.items() if isinstance(p, dict) and p.get("type") == "string"]
    required = [n for n in schema.get("required") or [] if n in strings]
    param = (required or strings or ["query"])[0]

    try:
        result = tools.call("search_logs", {param: "ERROR"})
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL: search_logs raised on a normal query: {exc!r}")
        sys.exit(1)
    if not isinstance(result, str):
        print(f"FAIL: search_logs returned {type(result).__name__}, expected str")
        sys.exit(1)
    if len(result) > MAX_CHARS:
        print(f"FAIL: unbounded response: {len(result)} chars for 3,000 matches")
        sys.exit(1)
    if "ORD-" not in result or "ERROR" not in result:
        print(f"FAIL: response did not contain matching log lines; first 300 chars: {result[:300]!r}")
        sys.exit(1)
    if not _reports_truncation(result):
        print("FAIL: response is cut but does not tell the model that results were truncated "
              f"or how many exist; first 300 chars: {result[:300]!r}")
        sys.exit(1)

    for label, bad_args in (
        ("missing argument", {}),
        ("whitespace query", {param: "   "}),
        ("wrong-type query", {param: 12345}),
    ):
        try:
            error = tools.call("search_logs", bad_args)
        except Exception as exc:  # noqa: BLE001
            print(f"FAIL: {label} raised {exc!r} instead of returning an error the model can act on")
            sys.exit(1)
        if not isinstance(error, str) or not error.strip():
            print(f"FAIL: {label} returned {error!r}")
            sys.exit(1)
        if "ORD-" in error:
            print(f"FAIL: {label} returned log matches instead of a validation error: {error[:200]!r}")
            sys.exit(1)

    try:
        no_match = tools.call("search_logs", {param: "NONEXISTENT_TOKEN_ZZZ"})
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL: non-matching query raised {exc!r}")
        sys.exit(1)
    if not isinstance(no_match, str) or "ORD-" in no_match:
        print(f"FAIL: non-matching query returned unexpected output: {no_match!r}")
        sys.exit(1)

print(f"PASS: bounded response ({len(result)} chars, parameter {param!r}) with truncation "
      "notice, multi-sentence description, and actionable error handling")
