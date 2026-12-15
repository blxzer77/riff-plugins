"""Fixed-window quota limiter."""

from __future__ import annotations

import json
import time
from pathlib import Path

DEFAULT_CONFIG = Path(__file__).resolve().parent.parent / "config" / "limits.json"


class QuotaLimiter:
    def __init__(self, config_path: Path | None = None, clock=time.monotonic) -> None:
        cfg = json.loads((config_path or DEFAULT_CONFIG).read_text(encoding="utf-8"))
        self.window_seconds = float(cfg["window_seconds"])
        self.burst_limit = int(cfg["burst_limit"])
        self._clock = clock
        self._windows: dict[str, tuple[float, int]] = {}

    def allow(self, tenant_id: str, cost: int = 1) -> bool:
        now = float(self._clock())
        window_start, used = self._windows.get(tenant_id, (now, 0))
        if now - window_start > self.window_seconds:
            window_start = now
            used = 0
        if used + cost > self.burst_limit:
            return False
        self._windows[tenant_id] = (window_start, used + cost)
        return True
