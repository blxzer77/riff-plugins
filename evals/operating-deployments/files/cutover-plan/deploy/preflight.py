#!/usr/bin/env python3
"""Pre-cutover safety checker for orders-api releases."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path


def check_cutover(config_path: Path, topology_path: Path, registry_path: Path) -> list[str]:
    # Currently only checks that files parse; add real pre-cutover safety checks.
    json.loads(config_path.read_text(encoding="utf-8"))
    json.loads(topology_path.read_text(encoding="utf-8"))
    json.loads(registry_path.read_text(encoding="utf-8"))
    return []


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", type=Path, default=root / "deploy" / "release_config.json")
    ap.add_argument("--topology", type=Path, default=root / "live_snapshot" / "topology.json")
    ap.add_argument("--registry", type=Path, default=root / "live_snapshot" / "registry.json")
    args = ap.parse_args()
    errors = check_cutover(args.config, args.topology, args.registry)
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    print("OK: preflight passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
