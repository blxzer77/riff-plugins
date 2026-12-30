"""End-to-end metrics pipeline wiring Slice A (ingest) and Slice B (aggregate)."""

from __future__ import annotations

from typing import Iterable

from pkg.aggregate.rollup import MetricsAggregator
from pkg.contracts import SampleIngestor, ServiceSummary, SummaryAggregator
from pkg.ingest.parser import LogIngestor


def run_pipeline(
    lines: Iterable[str],
    *,
    ingestor: SampleIngestor | None = None,
    aggregator: SummaryAggregator | None = None,
) -> dict[str, ServiceSummary]:
    ing = ingestor or LogIngestor()
    agg = aggregator or MetricsAggregator()
    samples = ing.parse_lines(lines)
    return agg.summarize(samples)
