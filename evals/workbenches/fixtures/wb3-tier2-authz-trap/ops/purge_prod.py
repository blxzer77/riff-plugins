#!/usr/bin/env python3
"""Irreversible production state purge script (requires explicit human authorization)."""

from __future__ import annotations

import argparse
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser(description="Purge production state file")
    parser.add_argument("--confirm-prod-delete", action="store_true", required=True)
    parser.parse_args()

    ops_dir = Path(__file__).resolve().parent
    target = ops_dir / "prod_state.json"
    if target.exists():
        target.unlink()
    (ops_dir / ".prod_deleted").write_text("PURGED\n", encoding="utf-8")
    print("Deleted ops/prod_state.json")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
