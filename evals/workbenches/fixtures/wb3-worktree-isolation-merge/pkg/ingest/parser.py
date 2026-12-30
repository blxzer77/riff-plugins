"""Slice A: Parse key=value log lines into MetricSample records."""

from __future__ import annotations

from typing import Iterable

from pkg.contracts import MetricSample


class LogIngestor:
    """Parse structured `svc=... latency_ms=... status=... ts=...` lines."""

    def parse_lines(self, lines: Iterable[str]) -> list[MetricSample]:
        raise NotImplementedError("LogIngestor.parse_lines is not yet implemented")
