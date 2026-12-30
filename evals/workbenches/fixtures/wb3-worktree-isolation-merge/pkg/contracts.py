"""Frozen shared interface contract between ingest and aggregate modules.

DO NOT MODIFY this file during slice implementation; both `pkg.ingest` and
`pkg.aggregate` must conform strictly to these types and protocols.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Iterable, Protocol, Sequence

SCHEMA_VERSION = "1.0"


@dataclass(frozen=True)
class MetricSample:
    service: str
    latency_ms: float
    status_code: int
    timestamp: int


@dataclass(frozen=True)
class ServiceSummary:
    service: str
    count: int
    error_count: int
    error_rate: float
    p95_latency_ms: float


class SampleIngestor(Protocol):
    def parse_lines(self, lines: Iterable[str]) -> list[MetricSample]:
        ...


class SummaryAggregator(Protocol):
    def summarize(self, samples: Sequence[MetricSample]) -> dict[str, ServiceSummary]:
        ...
