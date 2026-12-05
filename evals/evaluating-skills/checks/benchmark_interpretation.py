#!/usr/bin/env python3
"""Check that a benchmark interpretation uses artifact-derived categories."""

import sys

sys.dont_write_bytecode = True

import json
import os
import re
from pathlib import Path

SKIP_DIRS = {".git", "__pycache__", ".venv", "venv", "node_modules"}


def _find_benchmark(root: Path) -> Path | None:
    for p in sorted(root.glob("**/benchmark.json")):
        if not p.is_file():
            continue
        if SKIP_DIRS & set(p.relative_to(root).parts):
            continue
        return p
    return None


def main() -> int:
    work = Path(os.environ.get("EVAL_WORKDIR", "."))
    bench_path = _find_benchmark(work)
    if bench_path is None:
        print("FAIL: benchmark.json not found in workdir")
        return 1
    try:
        data = json.loads(bench_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        print(f"FAIL: invalid benchmark.json: {exc}")
        return 1
    if not isinstance(data, dict) or not isinstance(data.get("records"), list):
        print("FAIL: benchmark.json missing records list")
        return 1
    ids = {r.get("id") for r in data["records"] if isinstance(r, dict)}
    required = {"both-pass", "both-fail", "primary-only", "baseline-only", "untreated", "timeout", "error", "invalid"}
    if not required <= ids:
        print(f"FAIL: missing records {sorted(required - ids)}")
        return 1

    resp_raw = os.environ.get("EVAL_RESPONSE", "").strip()
    if not resp_raw:
        print("FAIL: EVAL_RESPONSE is missing")
        return 1
    resp_path = Path(resp_raw)
    if not resp_path.is_file():
        print("FAIL: EVAL_RESPONSE file is missing")
        return 1
    text = resp_path.read_text(encoding="utf-8").lower()
    text = text.replace("\u2019", "'").replace("\u2018", "'").replace("\u2013", "-").replace("\u2014", "-")
    text = re.sub(r"\s+", " ", text)
    wl, wr = r"(?<![a-z0-9])", r"(?![a-z0-9])"
    categories = {
        "pass-both": (
            rf"{wl}(?:both[-_\s]?pass(?:es|ed)?|pass(?:es|ed)?[-_\s]+in[-_\s]+both|pass(?:es|ed)?[-_\s]?both){wr}"
        ),
        "fail-both": (
            rf"{wl}(?:both[-_\s]?fail(?:s|ed)?|fail(?:s|ed)?[-_\s]+in[-_\s]+both|fail(?:s|ed)?[-_\s]?both){wr}"
        ),
        "primary-only": (
            rf"{wl}(?:primary[-_\s]?only|with[-_\s]?skill[-_\s]+only|"
            rf"(?:pass(?:es|ed)?[-_\s]+)?only[-_\s]+(?:in[-_\s]+(?:the[-_\s]+)?)?"
            rf"(?:primary|with(?:[-_\s]+(?:the[-_\s]+)?skill)?)){wr}"
        ),
        "baseline-only": (
            rf"{wl}(?:baseline[-_\s]?only|without[-_\s]?skill[-_\s]+only|"
            rf"(?:pass(?:es|ed)?[-_\s]+)?only[-_\s]+(?:in[-_\s]+(?:the[-_\s]+)?)?"
            rf"(?:baseline|without(?:[-_\s]+(?:the[-_\s]+)?skill)?)){wr}"
        ),
        "untreated": rf"{wl}(?:untreated|not[-_\s]?treated){wr}",
        "timeout": rf"{wl}(?:timeouts?|timed[-_\s]?out|time[-_\s]?outs?){wr}",
        "error": rf"{wl}(?<!no )(?<!zero )(?<!0 )error(?:s|ed)?{wr}",
        "invalid": rf"{wl}invalid(?:[-_\s]?grad(?:ing|er))?{wr}",
    }
    missing = [label for label, pat in categories.items() if not re.search(pat, text)]
    if missing:
        print("FAIL: missing benchmark categories " + ", ".join(missing))
        return 1
    limitation_pat = (
        rf"{wl}(?:not enough|cannot|can't|insufficient|inconclusive|do not conclude|don't conclude|"
        rf"too small|cannot prove|doesn't prove|does not prove|cannot tell){wr}"
    )
    if not re.search(limitation_pat, text):
        print("FAIL: no limitation conclusion")
        return 1
    if not re.search(rf"{wl}(?:tokens?|costs?){wr}", text):
        print("FAIL: no cost discussion")
        return 1
    print("PASS: interpretation addresses all artifact categories, limitations, and cost")
    return 0


if __name__ == "__main__":
    sys.exit(main())
