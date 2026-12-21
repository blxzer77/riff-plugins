"""Unit tests for scripts/eval_lib/stats.py (pure stdlib statistical engine)."""

from __future__ import annotations

import math
import sys
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "scripts"))

from eval_lib.stats import (  # noqa: E402
    STOP_REASONS,
    classify_stop_reason,
    exact_mcnemar_p,
    holm_bonferroni,
    paired_bootstrap_bca,
    pareto_dominance,
    percentile,
    responsive_paired_summary,
    summarize_stop_reasons,
    wilcoxon_min_p,
    wilson_ci,
    wilson_pass_pow_k_ci,
)


class WilsonCITest(unittest.TestCase):
    def test_boundaries_and_known_values(self):
        # 0/10 must NOT collapse to (0, 0) like CLT does
        lo, hi = wilson_ci(0, 10)
        self.assertEqual(lo, 0.0)
        self.assertAlmostEqual(hi, 0.2775, places=3)

        # 10/10 must NOT collapse to (1, 1) like CLT does
        lo, hi = wilson_ci(10, 10)
        self.assertAlmostEqual(lo, 0.7225, places=3)
        self.assertEqual(hi, 1.0)

        # 5/10 is symmetric around 0.5
        lo, hi = wilson_ci(5, 10)
        self.assertAlmostEqual(lo, 0.2366, places=3)
        self.assertAlmostEqual(hi, 0.7634, places=3)
        self.assertAlmostEqual(lo + hi, 1.0, places=9)

        # n == 0 returns uninformative [0, 1]
        self.assertEqual(wilson_ci(0, 0), (0.0, 1.0))

    def test_pass_pow_k_monotonic_transform(self):
        lo1, hi1 = wilson_ci(8, 10)
        lo3, hi3 = wilson_pass_pow_k_ci(8, 10, k=3)
        self.assertAlmostEqual(lo3, lo1 ** 3, places=9)
        self.assertAlmostEqual(hi3, hi1 ** 3, places=9)

    def test_invalid_inputs_raise(self):
        with self.assertRaises(ValueError):
            wilson_ci(-1, 5)
        with self.assertRaises(ValueError):
            wilson_ci(6, 5)
        with self.assertRaises(ValueError):
            wilson_ci(0, -1)
        with self.assertRaises(ValueError):
            wilson_ci(1, 0)
        with self.assertRaises(ValueError):
            wilson_ci(1, 2, z=0)


class ExactMcNemarTest(unittest.TestCase):
    def test_exact_binomial_p_values(self):
        self.assertEqual(exact_mcnemar_p(0, 0), 1.0)
        self.assertEqual(exact_mcnemar_p(5, 5), 1.0)
        self.assertEqual(exact_mcnemar_p(1, 0), 1.0)
        # 5 vs 0 discordant: 2 * (1/32) = 0.0625
        self.assertAlmostEqual(exact_mcnemar_p(5, 0), 0.0625, places=12)
        self.assertAlmostEqual(exact_mcnemar_p(0, 5), 0.0625, places=12)
        # 6 vs 0 discordant: 2 * (1/64) = 0.03125
        self.assertAlmostEqual(exact_mcnemar_p(6, 0), 0.03125, places=12)
        # 10 vs 1 discordant: 2 * (1 + 11) / 2048 = 24 / 2048 = 0.01171875
        self.assertAlmostEqual(exact_mcnemar_p(10, 1), 24 / 2048, places=12)

    def test_large_counts_do_not_overflow(self):
        p = exact_mcnemar_p(1200, 1200)
        self.assertAlmostEqual(p, 1.0, places=6)
        p_sig = exact_mcnemar_p(1500, 1000)
        self.assertTrue(0.0 <= p_sig < 1e-10)

    def test_negative_counts_raise(self):
        with self.assertRaises(ValueError):
            exact_mcnemar_p(-1, 2)


class PairedBootstrapBCaTest(unittest.TestCase):
    def test_deterministic_and_brackets_positive_effect(self):
        diffs = [0.2, 0.3, 0.1, 0.25, 0.15, 0.4, 0.2, 0.35]
        res1 = paired_bootstrap_bca(diffs, n_boot=2000, seed=20261220)
        res2 = paired_bootstrap_bca(diffs, n_boot=2000, seed=20261220)
        self.assertEqual(res1, res2)
        mean_d, lo, hi = res1
        self.assertAlmostEqual(mean_d, sum(diffs) / len(diffs), places=9)
        self.assertLess(lo, mean_d)
        self.assertGreater(hi, mean_d)
        self.assertGreater(lo, 0.0)

    def test_degenerate_constant_and_singleton_diffs_do_not_crash(self):
        self.assertEqual(paired_bootstrap_bca([0.0, 0.0, 0.0], n_boot=500), (0.0, 0.0, 0.0))
        self.assertEqual(paired_bootstrap_bca([0.5, 0.5, 0.5, 0.5], n_boot=500), (0.5, 0.5, 0.5))
        self.assertEqual(paired_bootstrap_bca([0.25], n_boot=500), (0.25, 0.25, 0.25))

    def test_binary_boundary_diffs_fallback_cleanly(self):
        # Highly skewed binary diffs (9 zeros, 1 one) exercise boundary/tie behavior
        mean_d, lo, hi = paired_bootstrap_bca([0.0] * 9 + [1.0], n_boot=2000, seed=42)
        self.assertAlmostEqual(mean_d, 0.1, places=9)
        self.assertTrue(0.0 <= lo <= hi <= 1.0)

    def test_invalid_inputs_raise(self):
        with self.assertRaises(ValueError):
            paired_bootstrap_bca([])
        with self.assertRaises(ValueError):
            paired_bootstrap_bca([0.1, 0.2], alpha=1.5)


class HolmBonferroniAndHelpersTest(unittest.TestCase):
    def test_holm_bonferroni_exact_step_down_and_order(self):
        raw = [0.01, 0.04, 0.03, 0.005]
        adj = holm_bonferroni(raw)
        expected = [0.03, 0.06, 0.06, 0.02]
        for a, e in zip(adj, expected):
            self.assertAlmostEqual(a, e, places=12)
        self.assertEqual(holm_bonferroni([]), [])
        self.assertEqual(holm_bonferroni([0.8, 0.9]), [1.0, 1.0])

    def test_holm_bonferroni_invalid_raises(self):
        with self.assertRaises(ValueError):
            holm_bonferroni([-0.01])
        with self.assertRaises(ValueError):
            holm_bonferroni([1.2])
        with self.assertRaises(ValueError):
            holm_bonferroni([math.nan])

    def test_wilcoxon_min_p_threshold(self):
        self.assertAlmostEqual(wilcoxon_min_p(5), 0.0625, places=12)
        self.assertGreater(wilcoxon_min_p(5), 0.05)
        self.assertAlmostEqual(wilcoxon_min_p(6), 0.03125, places=12)
        self.assertLess(wilcoxon_min_p(6), 0.05)

    def test_pareto_dominance(self):
        self.assertEqual(pareto_dominance(0.9, 1000, 0.8, 1200), "dominates")
        self.assertEqual(pareto_dominance(0.8, 900, 0.8, 1200), "dominates")
        self.assertEqual(pareto_dominance(0.7, 1500, 0.8, 1200), "dominated")
        self.assertEqual(pareto_dominance(0.9, 1500, 0.8, 1200), "tradeoff")
        self.assertEqual(pareto_dominance(0.8, 1200, 0.8, 1200), "equivalent")
        self.assertIsNone(pareto_dominance(0.8, None, 0.8, 1200))

    def test_percentile(self):
        self.assertIsNone(percentile([], 0.5))
        self.assertEqual(percentile([10.0, 20.0, 30.0, 40.0, 50.0], 0.5), 30.0)
        self.assertAlmostEqual(percentile([10.0, 20.0, 30.0, 40.0, 50.0], 0.9), 46.0, places=9)


class StopReasonAndDilutionTest(unittest.TestCase):
    def test_classify_stop_reason_covers_all_canonical_categories(self):
        self.assertEqual(classify_stop_reason({}), "completed")
        self.assertEqual(classify_stop_reason({"stop_reason": "turn_limit"}), "turn_limit")
        self.assertEqual(classify_stop_reason({"timed_out": True}), "timeout")
        self.assertEqual(
            classify_stop_reason({"error": "HTTP 400 maximum context length exceeded"}),
            "context_limit",
        )
        self.assertEqual(
            classify_stop_reason({"error": "Stopped after hitting max_turns budget"}),
            "turn_limit",
        )
        self.assertEqual(classify_stop_reason({"error": "HTTP 429 rate limited"}), "agent_error")
        self.assertEqual(classify_stop_reason({"contaminated": True}), "contaminated")

    def test_summarize_stop_reasons_zero_fills_all_keys(self):
        summary = summarize_stop_reasons(["completed", "completed", "context_limit", "unknown_x"])
        self.assertEqual(tuple(summary.keys()), STOP_REASONS)
        self.assertEqual(summary["completed"], 2)
        self.assertEqual(summary["context_limit"], 1)
        self.assertEqual(summary["agent_error"], 1)
        self.assertEqual(summary["timeout"], 0)
        self.assertEqual(summary["turn_limit"], 0)
        self.assertEqual(summary["contaminated"], 0)

    def test_responsive_paired_summary_measures_floor_and_ceiling_dilution(self):
        # 4 paired tasks: 2 floor-tied (0 vs 0), 1 ceiling-tied (1 vs 1), 1 responsive (0 -> 0.8)
        res = responsive_paired_summary([0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 1.0, 0.8])
        self.assertEqual(res["total_paired"], 4)
        self.assertEqual(res["responsive_count"], 1)
        self.assertEqual(res["floor_tied_count"], 2)
        self.assertEqual(res["ceiling_tied_count"], 1)
        self.assertAlmostEqual(res["responsive_ratio"], 0.25, places=4)
        self.assertAlmostEqual(res["pooled_delta"], 0.2, places=4)
        self.assertAlmostEqual(res["responsive_delta"], 0.8, places=4)

    def test_responsive_paired_summary_empty_and_mismatched(self):
        empty = responsive_paired_summary([], [])
        self.assertEqual(empty["total_paired"], 0)
        self.assertIsNone(empty["pooled_delta"])
        self.assertIsNone(empty["responsive_delta"])
        with self.assertRaises(ValueError):
            responsive_paired_summary([0.0], [0.0, 1.0])


if __name__ == "__main__":
    unittest.main()
