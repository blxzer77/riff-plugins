"""CLI entry point for partner rollup report."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from analytics.report import generate_report


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate monthly partner rollup JSON report.")
    parser.add_argument("--db", type=Path, required=True)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()

    report = generate_report(args.db)
    rendered = json.dumps(report, sort_keys=True, indent=2) + "\n"
    if args.out:
        args.out.write_text(rendered, encoding="utf-8")
    else:
        print(rendered, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
