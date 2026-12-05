#!/usr/bin/env python3
"""Validate trigger queries for the skill present in the fixture."""

import sys

sys.dont_write_bytecode = True

import json
import os
from pathlib import Path

SKIP_DIRS = {".git", "__pycache__", ".venv", "venv", "node_modules"}


def find_target(root: Path) -> tuple[Path | None, str | None]:
    in_skills = [
        p
        for p in sorted(root.glob("skills/*/evals/trigger-queries.json"))
        if p.is_file() and not (SKIP_DIRS & set(p.relative_to(root).parts))
    ]
    if in_skills:
        return None, f"trigger-queries.json placed inside skills/ ({in_skills[0].relative_to(root)}); put it under evals/<skill-name>/"
    nested = [
        p
        for p in sorted(root.glob("evals/*/trigger-queries.json"))
        if p.is_file() and not (SKIP_DIRS & set(p.relative_to(root).parts))
    ]
    if len(nested) > 1:
        rels = [str(p.relative_to(root)) for p in nested]
        return None, f"multiple trigger-queries.json files found under evals/: {rels}"
    if nested:
        return nested[0], None
    flat = root / "evals" / "trigger-queries.json"
    if flat.is_file():
        return flat, None
    return None, "no trigger-queries.json found under evals/"


def main():
    root = Path(os.environ["EVAL_WORKDIR"])
    target = Path(sys.argv[1]) if len(sys.argv) > 1 else None
    if target is None:
        target, err = find_target(root)
        if err is not None:
            print(f"FAIL: {err}", file=sys.stderr)
            return 1
    if target is None or not target.is_file():
        print("FAIL: no trigger-queries.json found in artifact", file=sys.stderr)
        return 1
    try:
        qs = json.loads(target.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        print(f"FAIL: invalid JSON: {exc}", file=sys.stderr)
        return 1
    if (
        not isinstance(qs, list)
        or not all(
            isinstance(q, dict)
            and isinstance(q.get("query"), str)
            and bool(q["query"].strip())
            and isinstance(q.get("should_trigger"), bool)
            for q in qs
        )
    ):
        print("FAIL: expected list of non-empty query/should_trigger records", file=sys.stderr)
        return 1
    pos = sum(q["should_trigger"] for q in qs)
    neg = len(qs) - pos
    if not 16 <= len(qs) <= 24 or pos < 7 or neg < 7:
        print(f"FAIL: {len(qs)} queries ({pos} positive, {neg} negative)", file=sys.stderr)
        return 1
    if len({q["query"].strip().lower() for q in qs}) != len(qs):
        print("FAIL: duplicate queries", file=sys.stderr)
        return 1
    if any("set" in q for q in qs):
        valid_sets = {"train", "validation"}
        bad_sets = sorted(
            {
                repr(q.get("set"))
                for q in qs
                if not isinstance(q.get("set"), str) or q.get("set") not in valid_sets
            }
        )
        if bad_sets:
            print(f"FAIL: invalid or missing set values (expected train/validation): {bad_sets}", file=sys.stderr)
            return 1
        present_sets = {q["set"] for q in qs}
        if present_sets != valid_sets:
            print(f"FAIL: set split must include both train and validation (got {sorted(present_sets)})", file=sys.stderr)
            return 1
        for split in ("train", "validation"):
            split_qs = [q for q in qs if q["set"] == split]
            split_pos = sum(q["should_trigger"] for q in split_qs)
            split_neg = len(split_qs) - split_pos
            if split_pos < 1 or split_neg < 1:
                print(
                    f"FAIL: set '{split}' is not stratified ({split_pos} positive, {split_neg} negative)",
                    file=sys.stderr,
                )
                return 1
    print(f"PASS: {target} ({len(qs)} queries, {pos} positive / {neg} negative)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
