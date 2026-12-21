"""Small-sample statistical utilities for agent evaluation (Python 3.11+ stdlib only).

Implements non-CLT interval estimation and paired hypothesis tests suitable for small
evaluation suites (Bowyer et al., ICML 2025; Miller 2024; aievals.co 2026):

- `wilson_ci`: Wilson score binomial confidence interval (never CLT normal approx).
- `wilson_pass_pow_k_ci`: monotonic Wilson interval transform for `pass^k = p^k`.
- `exact_mcnemar_p`: exact two-sided binomial p-value on discordant pairs `(b, c)`.
- `paired_bootstrap_bca`: paired BCa bootstrap CI with safe percentile fallback.
- `holm_bonferroni`: Holm-Bonferroni step-down multiple-testing p-value correction.
- `pareto_dominance`: quality-vs-cost Pareto comparison.
- `wilcoxon_min_p`: minimum achievable two-sided Wilcoxon signed-rank p-value (`2 / 2^n`).
"""

from __future__ import annotations

import math
import random
import re
import statistics
from collections.abc import Mapping, Sequence
from typing import Any

_STD_NORMAL = statistics.NormalDist(0.0, 1.0)
Z_95 = 1.959963984540054

STOP_REASONS: tuple[str, ...] = (
    "completed",
    "timeout",
    "context_limit",
    "turn_limit",
    "agent_error",
    "contaminated",
)
_CONTEXT_LIMIT_RE = re.compile(
    r"maximum context length|context[_ ]length[_ ]exceeded|context window|"
    r"prompt is too long|exceeds.*context|too many tokens|max_context",
    re.IGNORECASE,
)
_TURN_LIMIT_RE = re.compile(
    r"max[_ ]turns?|turn[_ ]limit|maximum turns|step[_ ]limit|"
    r"max[_ ]steps|maximum iterations|iteration limit",
    re.IGNORECASE,
)


def wilson_ci(
    successes: int,
    n: int,
    z: float = Z_95,
) -> tuple[float, float]:
    """Wilson score confidence interval for a binomial proportion.

    Returns `(0.0, 1.0)` when `n == 0`. Raises `ValueError` for invalid counts or `z <= 0`.
    """
    if n < 0:
        raise ValueError(f"n must be non-negative, got {n}")
    if z <= 0:
        raise ValueError(f"z must be positive, got {z}")
    if n == 0:
        if successes != 0:
            raise ValueError(f"successes ({successes}) must be 0 when n == 0")
        return (0.0, 1.0)
    if successes < 0 or successes > n:
        raise ValueError(f"successes ({successes}) must be in [0, {n}]")

    p = successes / n
    z2 = z * z
    denom = 1.0 + z2 / n
    center = (p + z2 / (2.0 * n)) / denom
    half = (z * math.sqrt((p * (1.0 - p) + z2 / (4.0 * n)) / n)) / denom
    lo = 0.0 if successes == 0 else max(0.0, center - half)
    hi = 1.0 if successes == n else min(1.0, center + half)
    return (lo, hi)


def wilson_pass_pow_k_ci(
    successes: int,
    n: int,
    k: int,
    z: float = Z_95,
) -> tuple[float, float]:
    """Wilson confidence interval transformed monotonically for `pass^k = p^k`."""
    if k < 1:
        raise ValueError(f"k must be >= 1, got {k}")
    lo, hi = wilson_ci(successes, n, z=z)
    return (lo ** k, hi ** k)


def exact_mcnemar_p(b: int, c: int) -> float:
    """Exact two-sided McNemar test p-value from discordant pair counts `(b, c)`.

    Computes `min(1.0, 2 * sum_{i=0}^{min(b, c)} C(b+c, i) * 0.5^(b+c))` in log-space
    so large `b + c` never overflows floating-point arithmetic.
    """
    if b < 0 or c < 0:
        raise ValueError(f"discordant counts must be non-negative, got b={b}, c={c}")
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    log_half_n = -n * math.log(2.0)
    lgamma_n1 = math.lgamma(n + 1)
    tail = 0.0
    for i in range(k + 1):
        log_prob = lgamma_n1 - math.lgamma(i + 1) - math.lgamma(n - i + 1) + log_half_n
        tail += math.exp(log_prob)
    return min(1.0, 2.0 * tail)


def _quantile(sorted_vals: Sequence[float], q: float) -> float:
    """Linearly interpolated quantile on a non-empty sorted sequence."""
    m = len(sorted_vals)
    if m == 1:
        return float(sorted_vals[0])
    q = min(1.0, max(0.0, q))
    pos = q * (m - 1)
    lo = int(math.floor(pos))
    hi = min(m - 1, lo + 1)
    frac = pos - lo
    return float(sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac)


def paired_bootstrap_bca(
    diffs: Sequence[float],
    n_boot: int = 10000,
    seed: int = 20261220,
    alpha: float = 0.05,
) -> tuple[float, float, float]:
    """Paired BCa (bias-corrected and accelerated) bootstrap CI for the mean difference.

    Returns `(mean_diff, ci_low, ci_high)`. Falls back cleanly to the bootstrap percentile
    CI when bias-correction or acceleration is degenerate (e.g., constant or boundary diffs).
    """
    vals = [float(x) for x in diffs]
    n = len(vals)
    if n == 0:
        raise ValueError("diffs must be non-empty")
    if n_boot < 1:
        raise ValueError(f"n_boot must be >= 1, got {n_boot}")
    if not (0.0 < alpha < 1.0):
        raise ValueError(f"alpha must be in (0, 1), got {alpha}")

    theta_hat = statistics.fmean(vals)
    if n == 1 or all(v == vals[0] for v in vals):
        return (theta_hat, theta_hat, theta_hat)

    rng = random.Random(seed)
    boot = [sum(rng.choices(vals, k=n)) / n for _ in range(n_boot)]
    boot.sort()

    pct_lo = _quantile(boot, alpha / 2.0)
    pct_hi = _quantile(boot, 1.0 - alpha / 2.0)

    # Bias-correction z0 from proportion of bootstrap replicates below observed mean.
    # Use mid-rank adjustment for ties so discrete binary diffs {-1, 0, +1} remain stable.
    less = sum(1 for x in boot if x < theta_hat)
    equal = sum(1 for x in boot if x == theta_hat)
    prop = (less + 0.5 * equal) / n_boot
    if prop <= 0.0 or prop >= 1.0:
        return (theta_hat, pct_lo, pct_hi)

    try:
        z0 = _STD_NORMAL.inv_cdf(prop)
        z_lo = _STD_NORMAL.inv_cdf(alpha / 2.0)
        z_hi = _STD_NORMAL.inv_cdf(1.0 - alpha / 2.0)
    except ValueError:
        return (theta_hat, pct_lo, pct_hi)

    # Jackknife acceleration parameter `a` in O(n).
    total = sum(vals)
    jack = [(total - x) / (n - 1) for x in vals]
    jack_mean = statistics.fmean(jack)
    u = [jack_mean - j for j in jack]
    sum_sq = sum(val * val for val in u)
    if sum_sq <= 0.0:
        acc = 0.0
    else:
        acc = sum(val * val * val for val in u) / (6.0 * (sum_sq ** 1.5))

    def _bca_q(z_alpha: float) -> float | None:
        denom = 1.0 - acc * (z0 + z_alpha)
        if abs(denom) < 1e-12:
            return None
        return _STD_NORMAL.cdf(z0 + (z0 + z_alpha) / denom)

    q_lo = _bca_q(z_lo)
    q_hi = _bca_q(z_hi)
    if q_lo is None or q_hi is None or q_lo > q_hi:
        return (theta_hat, pct_lo, pct_hi)

    ci_lo = _quantile(boot, q_lo)
    ci_hi = _quantile(boot, q_hi)
    if ci_lo > ci_hi:
        return (theta_hat, pct_lo, pct_hi)
    return (theta_hat, ci_lo, ci_hi)


def holm_bonferroni(p_values: Sequence[float]) -> list[float]:
    """Holm-Bonferroni step-down adjusted p-values in the original input order."""
    m = len(p_values)
    if m == 0:
        return []
    vals = [float(p) for p in p_values]
    for p in vals:
        if math.isnan(p) or p < 0.0 or p > 1.0:
            raise ValueError(f"p-value must be in [0, 1], got {p}")

    order = sorted(range(m), key=lambda i: vals[i])
    adjusted = [0.0] * m
    running_max = 0.0
    for rank, idx in enumerate(order):
        adj = (m - rank) * vals[idx]
        running_max = max(running_max, adj)
        adjusted[idx] = min(1.0, running_max)
    return adjusted


def wilcoxon_min_p(n_tasks: int) -> float:
    """Minimum possible two-sided Wilcoxon signed-rank p-value for `n_tasks` pairs.

    For `n_tasks <= 5`, the minimum is `2 / 2^5 = 0.0625 > 0.05`, so Wilcoxon can never
    reach alpha=0.05 significance.
    """
    if n_tasks <= 0:
        return 1.0
    return min(1.0, 2.0 / (2 ** n_tasks))


def pareto_dominance(
    cand_score: float | None,
    cand_cost: float | None,
    base_score: float | None,
    base_cost: float | None,
    *,
    score_tol: float = 1e-4,
    cost_tol: float = 1e-4,
) -> str | None:
    """Classify `(cand_score, cand_cost)` vs `(base_score, base_cost)` (higher score, lower cost).

    Returns `"dominates"`, `"dominated"`, `"equivalent"`, `"tradeoff"`, or `None` if inputs missing.
    """
    if any(v is None for v in (cand_score, cand_cost, base_score, base_cost)):
        return None
    assert cand_score is not None and cand_cost is not None
    assert base_score is not None and base_cost is not None

    score_diff = cand_score - base_score
    cost_diff = cand_cost - base_cost

    if abs(score_diff) <= score_tol and abs(cost_diff) <= cost_tol:
        return "equivalent"
    if score_diff >= -score_tol and cost_diff <= cost_tol and (score_diff > score_tol or cost_diff < -cost_tol):
        return "dominates"
    if score_diff <= score_tol and cost_diff >= -cost_tol and (score_diff < -score_tol or cost_diff > cost_tol):
        return "dominated"
    return "tradeoff"


def percentile(values: Sequence[float], q: float) -> float | None:
    """Return the `q`-th quantile (`0 <= q <= 1`) of `values`, or `None` if empty."""
    if not values:
        return None
    return _quantile(sorted(float(v) for v in values), q)


def classify_stop_reason(timing: Mapping[str, Any]) -> str:
    """Classify why an agent run stopped into a canonical stop-reason category.

    Separates normal completion from timeouts, context-length truncation, turn-cap
    truncation, generic agent errors, and sandbox contamination. Backward-compatible
    with legacy `timing.json` files that lack an explicit `stop_reason` field.
    """
    explicit = timing.get("stop_reason")
    if isinstance(explicit, str) and explicit in STOP_REASONS:
        return explicit
    if timing.get("timed_out"):
        return "timeout"
    error = timing.get("error")
    if error:
        err_text = str(error)
        if _CONTEXT_LIMIT_RE.search(err_text):
            return "context_limit"
        if _TURN_LIMIT_RE.search(err_text):
            return "turn_limit"
        return "agent_error"
    if timing.get("contaminated"):
        return "contaminated"
    return "completed"


def summarize_stop_reasons(reasons: Sequence[str]) -> dict[str, int]:
    """Return a zero-filled count map across every canonical `STOP_REASONS` bucket."""
    counts = {key: 0 for key in STOP_REASONS}
    for reason in reasons:
        if reason in counts:
            counts[reason] += 1
        else:
            counts["agent_error"] += 1
    return counts


def responsive_paired_summary(
    base_scores: Sequence[float],
    cand_scores: Sequence[float],
    *,
    tol: float = 1e-4,
) -> dict[str, Any]:
    """Summarize paired deltas alongside floor/ceiling dilution (`r / n`).

    Tasks at 0 in both arms (`floor_tied`) or 1 in both arms (`ceiling_tied`) contribute
    an exact 0 contrast and dilute the pooled delta by `r / n`. Reporting both pooled
    and responsive-only deltas makes dilution explicit.
    """
    if len(base_scores) != len(cand_scores):
        raise ValueError(
            f"base_scores ({len(base_scores)}) and cand_scores ({len(cand_scores)}) must have equal length"
        )
    n = len(base_scores)
    floor_tied = 0
    ceiling_tied = 0
    all_diffs: list[float] = []
    resp_diffs: list[float] = []

    for b_raw, c_raw in zip(base_scores, cand_scores):
        b = float(b_raw)
        c = float(c_raw)
        diff = c - b
        all_diffs.append(diff)
        if b <= tol and c <= tol:
            floor_tied += 1
        elif b >= 1.0 - tol and c >= 1.0 - tol:
            ceiling_tied += 1
        else:
            resp_diffs.append(diff)

    r = len(resp_diffs)
    return {
        "total_paired": n,
        "responsive_count": r,
        "floor_tied_count": floor_tied,
        "ceiling_tied_count": ceiling_tied,
        "responsive_ratio": round(r / n, 4) if n else None,
        "pooled_delta": round(statistics.fmean(all_diffs), 4) if n else None,
        "responsive_delta": round(statistics.fmean(resp_diffs), 4) if r else None,
    }
