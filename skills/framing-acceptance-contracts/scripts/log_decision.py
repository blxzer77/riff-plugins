#!/usr/bin/env python3
"""Append a sanitized decision row to an append-only TSV decision trail.

Pure Python 3 standard library. Writes the TSV header on first use, stamps a UTC
ISO-8601 timestamp, flattens stray tabs/newlines, and prefixes cells starting with
`=`, `+`, `-`, or `@` with a single quote to neutralize spreadsheet formula injection.

Examples:
    log_decision.py .riff/decisions.tsv frame "Locked allowed_globs" "Prevent billing drift" "commit abc1234" "contract locked"
    log_decision.py .riff/decisions.tsv --start-run session-2
"""

from __future__ import annotations

import argparse
import sys
from datetime import datetime, timezone
from pathlib import Path

HEADER = "ts\tphase\tdecision\twhy\tevidence\tresult"
_FORMULA_PREFIXES = ("=", "+", "-", "@")


def sanitize_cell(value: str) -> str:
    """Flatten tabs/newlines and neutralize leading spreadsheet formula tokens."""
    cleaned = " ".join(value.replace("\t", " ").replace("\r", " ").replace("\n", " ").split())
    if cleaned.startswith(_FORMULA_PREFIXES):
        return "'" + cleaned
    return cleaned


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def existing_ts_range(log_path: Path) -> tuple[str, str] | None:
    if not log_path.is_file():
        return None
    timestamps: list[str] = []
    for line in log_path.read_text(encoding="utf-8").splitlines()[1:]:
        if not line.strip():
            continue
        ts = line.split("\t", 1)[0].strip()
        if ts:
            timestamps.append(ts)
    if not timestamps:
        return None
    return timestamps[0], timestamps[-1]


def append_row(
    log_path: Path,
    phase: str,
    decision: str,
    why: str,
    evidence: str,
    result: str,
    *,
    ts: str | None = None,
) -> str:
    log_path.parent.mkdir(parents=True, exist_ok=True)
    need_header = not log_path.is_file() or log_path.stat().st_size == 0
    stamp = ts or utc_now()
    row = "\t".join([
        sanitize_cell(stamp),
        sanitize_cell(phase),
        sanitize_cell(decision),
        sanitize_cell(why),
        sanitize_cell(evidence),
        sanitize_cell(result),
    ])
    with log_path.open("a", encoding="utf-8", newline="\n") as fh:
        if need_header:
            fh.write(HEADER + "\n")
        fh.write(row + "\n")
    return row


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("logfile", type=Path, help="Path to the append-only TSV decision trail")
    parser.add_argument(
        "--start-run",
        metavar="RUN_ID",
        help="Append a `start` continuation boundary row recording prior rows' timestamp span",
    )
    parser.add_argument("fields", nargs="*", help="phase decision why evidence result")
    args = parser.parse_args(argv)

    if args.start_run:
        prior = existing_ts_range(args.logfile)
        span = f"{prior[0]}..{prior[1]}" if prior else "none"
        row = append_row(
            args.logfile,
            "start",
            f"resumed trail after prior rows ({span})",
            "mark run boundary for transcript audit",
            args.start_run,
            "open",
        )
        print(row)
        return 0

    if len(args.fields) != 5:
        parser.error("expected 5 positional arguments: phase decision why evidence result (or use --start-run)")
    phase, decision, why, evidence, result = args.fields
    if phase.strip().lower() == "start":
        parser.error("phase 'start' is reserved for --start-run")
    row = append_row(args.logfile, phase, decision, why, evidence, result)
    print(row)
    return 0


if __name__ == "__main__":
    sys.exit(main())
