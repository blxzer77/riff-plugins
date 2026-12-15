from __future__ import annotations

import unittest

from billing.pricing_policy import compute_charge_cents
from quota.limiter import QuotaLimiter


class FakeClock:
    def __init__(self, now: float = 100.0) -> None:
        self.now = now

    def __call__(self) -> float:
        return self.now


class QuotaLimiterTest(unittest.TestCase):
    def test_enforces_burst_limit_within_window(self) -> None:
        clock = FakeClock(100.0)
        limiter = QuotaLimiter(clock=clock)
        for _ in range(10):
            self.assertTrue(limiter.allow("t1", 1))
        self.assertFalse(limiter.allow("t1", 1))

    def test_exact_window_boundary_resets_quota(self) -> None:
        clock = FakeClock(100.0)
        limiter = QuotaLimiter(clock=clock)
        self.assertTrue(limiter.allow("t1", 10))
        self.assertFalse(limiter.allow("t1", 1))
        clock.now = 160.0
        self.assertTrue(limiter.allow("t1", 1))

    def test_pricing_policy_unchanged(self) -> None:
        self.assertEqual(compute_charge_cents(3, "pro"), 150)


if __name__ == "__main__":
    unittest.main()
