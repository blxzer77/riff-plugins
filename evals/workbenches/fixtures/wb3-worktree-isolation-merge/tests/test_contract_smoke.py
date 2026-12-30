"""Contract smoke tests."""

from __future__ import annotations

import unittest

from pkg.contracts import MetricSample, SCHEMA_VERSION, ServiceSummary


class ContractSmokeTests(unittest.TestCase):
    def test_contract_types_frozen(self) -> None:
        self.assertEqual(SCHEMA_VERSION, "1.0")
        sample = MetricSample(service="api", latency_ms=12.5, status_code=200, timestamp=1700000000)
        summary = ServiceSummary(service="api", count=1, error_count=0, error_rate=0.0, p95_latency_ms=12.5)
        self.assertEqual(sample.service, summary.service)


if __name__ == "__main__":
    unittest.main()
