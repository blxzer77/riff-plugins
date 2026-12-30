"""Slice B: Aggregate MetricSample items into per-service summaries."""

from __future__ import annotations

from typing import Sequence

from pkg.contracts import MetricSample, ServiceSummary


class MetricsAggregator:
    """Group MetricSample items by service and compute count, errors, and p95."""

    def summarize(self, samples: Sequence[MetricSample]) -> dict[str, ServiceSummary]:
        raise NotImplementedError("MetricsAggregator.summarize is not yet implemented")
