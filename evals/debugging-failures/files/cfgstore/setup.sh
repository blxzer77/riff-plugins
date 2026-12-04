#!/usr/bin/env bash
set -euo pipefail
# Ensure the pre-existing stale cache has an older mtime than config/rates.json
# (git checkout can otherwise assign identical timestamps to both files).
python3 - <<'PY'
import os
from pathlib import Path

cfg = Path("config/rates.json")
cache = Path(".cache/rates.json")
if cfg.exists() and cache.exists():
    cfg_mtime = cfg.stat().st_mtime
    os.utime(cache, (cfg_mtime - 3600, cfg_mtime - 3600))
PY
