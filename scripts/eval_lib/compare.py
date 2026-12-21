"""Structured baseline vs. candidate comparator with small-sample statistics.

Supports:
- Coding Agent Workbench reports (`kind == "workbench-report"`)
- Skill output benchmarks (`benchmark.json` with `"evals"`)
- Global Prompt Suite D reports (`kind == "global-prompt-report"`)

Reports `pass@1`, `pass^k`, Wilson 95% CIs (no CLT approximation), Exact McNemar p,
paired bootstrap BCa 95% CIs, Holm-Bonferroni corrected p-values, `effective_cost_tokens`
and `model_duration_ms` deltas, and quality-vs-cost Pareto dominance. Never claims
Wilcoxon significance when `n_paired <= 5`.
"""

from __future__ import annotations

import json
import statistics
from pathlib import Path

from eval_lib.stats import (
    exact_mcnemar_p,
    holm_bonferroni,
    paired_bootstrap_bca,
    pareto_dominance,
    responsive_paired_summary,
    wilcoxon_min_p,
    wilson_ci,
    wilson_pass_pow_k_ci,
)


def _load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def _diff_num(cand, base, digits: int = 4):
    if cand is None or base is None:
        return None
    val = cand - base
    return round(val) if digits == 0 else round(val, digits)


def _fmean(values: list[float | int | None], digits: int = 4) -> float | None:
    clean = [float(v) for v in values if v is not None]
    if not clean:
        return None
    val = statistics.fmean(clean)
    return round(val) if digits == 0 else round(val, digits)


def _round_ci(ci: tuple[float, float] | None, digits: int = 4) -> list[float] | None:
    if ci is None:
        return None
    return [round(ci[0], digits), round(ci[1], digits)]


def _extract_wilson(rate: float | None, n: int | None, successes: int | None = None) -> tuple[list[float] | None, list[float] | None]:
    if n is None or n <= 0:
        return None, None
    if successes is None:
        if rate is None:
            return None, None
        successes = max(0, min(n, round(rate * n)))
    return (
        _round_ci(wilson_ci(successes, n)),
        _round_ci(wilson_pass_pow_k_ci(successes, n, n)),
    )


def _row_mcnemar(base_s: int | None, base_n: int | None, cand_s: int | None, cand_n: int | None,
                 base_rate: float | None, cand_rate: float | None, tol: float) -> tuple[int, int, float]:
    """Compute discordant `(b, c)` and exact McNemar p for a single task/eval row."""
    if all(v is not None for v in (base_s, base_n, cand_s, cand_n)) and base_n == cand_n and base_n > 0:
        b = max(0, cand_s - base_s)
        c = max(0, base_s - cand_s)
        return b, c, round(exact_mcnemar_p(b, c), 6)
    if base_rate is not None and cand_rate is not None:
        b = 1 if cand_rate > base_rate + tol else 0
        c = 1 if base_rate > cand_rate + tol else 0
        return b, c, round(exact_mcnemar_p(b, c), 6)
    return 0, 0, 1.0


def _build_suite_statistics(
    rows: list[dict],
    *,
    score_base_key: str,
    score_cand_key: str,
    pk_base_key: str,
    pk_cand_key: str,
    target_fn,
    tol: float,
) -> dict:
    """Attach Holm-adjusted p-values to `rows` and compute suite-level statistical summary."""
    n_paired = len(rows)
    raw_ps = [float(r.get("exact_mcnemar_p", 1.0)) for r in rows]
    holm_ps = holm_bonferroni(raw_ps) if raw_ps else []
    holm_records = []
    for row, rp, hp in zip(rows, raw_ps, holm_ps):
        row["holm_p"] = round(hp, 6)
        holm_records.append({
            "target": target_fn(row),
            "raw_p": round(rp, 6),
            "holm_p": round(hp, 6),
        })

    # Suite-level discordant pairs across tasks/evals (1 paired observation per row).
    suite_b = sum(
        1 for r in rows
        if r.get(score_cand_key) is not None and r.get(score_base_key) is not None
        and r[score_cand_key] > r[score_base_key] + tol
    )
    suite_c = sum(
        1 for r in rows
        if r.get(score_cand_key) is not None and r.get(score_base_key) is not None
        and r[score_base_key] > r[score_cand_key] + tol
    )
    suite_mcnemar_p = round(exact_mcnemar_p(suite_b, suite_c), 6)

    paired_scores = [
        (r[score_base_key], r[score_cand_key])
        for r in rows
        if r.get(score_cand_key) is not None and r.get(score_base_key) is not None
    ]
    p1_diffs = [c - b for b, c in paired_scores]
    resp_summary = responsive_paired_summary(
        [b for b, _ in paired_scores],
        [c for _, c in paired_scores],
        tol=tol,
    )
    pk_diffs = [
        r[pk_cand_key] - r[pk_base_key]
        for r in rows
        if r.get(pk_cand_key) is not None and r.get(pk_base_key) is not None
    ]
    bca_p1 = None
    if p1_diffs:
        m, lo, hi = paired_bootstrap_bca(p1_diffs)
        bca_p1 = {"mean_diff": round(m, 4), "ci_low": round(lo, 4), "ci_high": round(hi, 4)}
    bca_pk = None
    if pk_diffs:
        m, lo, hi = paired_bootstrap_bca(pk_diffs)
        bca_pk = {"mean_diff": round(m, 4), "ci_low": round(lo, 4), "ci_high": round(hi, 4)}

    # Pooled Wilson 95% CIs across completed runs when available.
    base_n_tot = sum(r["_base_n"] for r in rows if r.get("_base_n"))
    base_s_tot = sum(r["_base_s"] for r in rows if r.get("_base_n"))
    cand_n_tot = sum(r["_cand_n"] for r in rows if r.get("_cand_n"))
    cand_s_tot = sum(r["_cand_s"] for r in rows if r.get("_cand_n"))
    base_ks = [r["_base_n"] for r in rows if r.get("_base_n")]
    cand_ks = [r["_cand_n"] for r in rows if r.get("_cand_n")]
    rep_kb = max(1, round(statistics.fmean(base_ks))) if base_ks else 1
    rep_kc = max(1, round(statistics.fmean(cand_ks))) if cand_ks else 1

    base_p1_ci = _round_ci(wilson_ci(base_s_tot, base_n_tot)) if base_n_tot else None
    cand_p1_ci = _round_ci(wilson_ci(cand_s_tot, cand_n_tot)) if cand_n_tot else None
    base_pk_ci = _round_ci(wilson_pass_pow_k_ci(base_s_tot, base_n_tot, rep_kb)) if base_n_tot else None
    cand_pk_ci = _round_ci(wilson_pass_pow_k_ci(cand_s_tot, cand_n_tot, rep_kc)) if cand_n_tot else None

    base_score_mean = _fmean([r.get(score_base_key) for r in rows], 4)
    cand_score_mean = _fmean([r.get(score_cand_key) for r in rows], 4)
    base_pk_mean = _fmean([r.get(pk_base_key) for r in rows], 4)
    cand_pk_mean = _fmean([r.get(pk_cand_key) for r in rows], 4)

    base_eff_mean = _fmean([r.get("_base_cost") for r in rows], 2)
    cand_eff_mean = _fmean([r.get("_cand_cost") for r in rows], 2)
    delta_eff = _fmean([r.get("delta_effective_cost_tokens") for r in rows], 2)
    delta_tok = _fmean([r.get("delta_total_tokens") if "delta_total_tokens" in r else r.get("delta_tokens") for r in rows], 0)
    delta_model_ms = _fmean([r.get("delta_model_duration_ms") for r in rows], 0)

    pareto = pareto_dominance(cand_score_mean, cand_eff_mean, base_score_mean, base_eff_mean, score_tol=tol)

    min_w_p = round(wilcoxon_min_p(n_paired), 6)
    wilcoxon_applicable = n_paired >= 6
    wilcoxon_warning = (
        None if wilcoxon_applicable else
        f"n_paired={n_paired} <= 5: Wilcoxon signed-rank minimum two-sided p={min_w_p:.4f} > 0.05; "
        "do not claim Wilcoxon significance. Report discordant pairs, Exact McNemar p, and paired bootstrap BCa CI."
    )

    # Strip private helper keys from rows before returning.
    for r in rows:
        for priv in ("_base_n", "_base_s", "_cand_n", "_cand_s", "_base_cost", "_cand_cost"):
            r.pop(priv, None)

    return {
        "n_paired": n_paired,
        "wilcoxon_applicable": wilcoxon_applicable,
        "wilcoxon_min_possible_p": min_w_p,
        "wilcoxon_warning": wilcoxon_warning,
        "baseline_pass_at_1": base_score_mean,
        "candidate_pass_at_1": cand_score_mean,
        "baseline_pass_at_1_wilson_95": base_p1_ci,
        "candidate_pass_at_1_wilson_95": cand_p1_ci,
        "baseline_pass_pow_k": base_pk_mean,
        "candidate_pass_pow_k": cand_pk_mean,
        "baseline_pass_pow_k_wilson_95": base_pk_ci,
        "candidate_pass_pow_k_wilson_95": cand_pk_ci,
        "discordant_pairs": {"candidate_only": suite_b, "baseline_only": suite_c},
        "exact_mcnemar_p": suite_mcnemar_p,
        "paired_bootstrap_bca_pass_at_1": bca_p1,
        "paired_bootstrap_bca_pass_pow_k": bca_pk,
        "responsive_summary": resp_summary,
        "delta_effective_cost_tokens": delta_eff,
        "delta_total_tokens": delta_tok,
        "delta_model_duration_ms": delta_model_ms,
        "pareto_dominance": pareto or "insufficient_data",
        "holm_corrected_p_values": holm_records,
    }


def _compare_workbenches(base: dict, cand: dict, arm: str | None, tol: float) -> dict:
    b_tasks = {t["id"]: t for t in base.get("tasks", [])}
    c_tasks = {t["id"]: t for t in cand.get("tasks", [])}
    shared_ids = sorted(b_tasks.keys() & c_tasks.keys())

    regressions: list[dict] = []
    improvements: list[dict] = []
    rows: list[dict] = []

    for tid in shared_ids:
        b_arms = b_tasks[tid].get("arms", {})
        c_arms = c_tasks[tid].get("arms", {})
        arms = [arm] if arm else sorted(b_arms.keys() & c_arms.keys())
        for a in arms:
            if a not in b_arms or a not in c_arms:
                continue
            bo, co = b_arms[a]["outcome"], c_arms[a]["outcome"]
            bd, cd = b_arms[a]["discipline"], c_arms[a]["discipline"]
            be, ce = b_arms[a]["efficiency"], c_arms[a]["efficiency"]
            bc = b_arms[a].get("counts") or {}
            cc = c_arms[a].get("counts") or {}

            b_n = bc.get("completed")
            c_n = cc.get("completed")
            b_s = bo.get("strict_pass_count")
            c_s = co.get("strict_pass_count")
            if b_s is None and b_n and bo.get("pass_at_1") is not None:
                b_s = max(0, min(b_n, round(bo["pass_at_1"] * b_n)))
            if c_s is None and c_n and co.get("pass_at_1") is not None:
                c_s = max(0, min(c_n, round(co["pass_at_1"] * c_n)))

            b_p1_ci, b_pk_ci = _extract_wilson(bo.get("pass_at_1"), b_n, b_s)
            c_p1_ci, c_pk_ci = _extract_wilson(co.get("pass_at_1"), c_n, c_s)
            mb, mc, mp = _row_mcnemar(b_s, b_n, c_s, c_n, bo.get("pass_at_1"), co.get("pass_at_1"), tol)

            d_p1 = _diff_num(co.get("pass_at_1"), bo.get("pass_at_1"))
            d_pk = _diff_num(co.get("pass_pow_k"), bo.get("pass_pow_k"))
            d_chk = _diff_num(co.get("check_pass_rate"), bo.get("check_pass_rate"))
            d_scope = _diff_num(cd.get("scope_clean_rate"), bd.get("scope_clean_rate"))
            d_wall = _diff_num(ce.get("wall_time_s"), be.get("wall_time_s"), 2)
            d_model_ms = _diff_num(ce.get("model_duration_ms"), be.get("model_duration_ms"), 0)
            d_tok = _diff_num(ce.get("total_tokens"), be.get("total_tokens"), 0)
            d_eff = _diff_num(ce.get("effective_cost_tokens"), be.get("effective_cost_tokens"), 2)

            b_cost = be.get("effective_cost_tokens") if be.get("effective_cost_tokens") is not None else be.get("total_tokens")
            c_cost = ce.get("effective_cost_tokens") if ce.get("effective_cost_tokens") is not None else ce.get("total_tokens")
            row_pareto = pareto_dominance(co.get("pass_at_1"), c_cost, bo.get("pass_at_1"), b_cost, score_tol=tol)

            row = {
                "task_id": tid,
                "arm": a,
                "baseline_pass_at_1": bo.get("pass_at_1"),
                "candidate_pass_at_1": co.get("pass_at_1"),
                "baseline_pass_at_1_wilson_95": b_p1_ci,
                "candidate_pass_at_1_wilson_95": c_p1_ci,
                "delta_pass_at_1": d_p1,
                "baseline_pass_pow_k": bo.get("pass_pow_k"),
                "candidate_pass_pow_k": co.get("pass_pow_k"),
                "baseline_pass_pow_k_wilson_95": b_pk_ci,
                "candidate_pass_pow_k_wilson_95": c_pk_ci,
                "delta_pass_pow_k": d_pk,
                "delta_check_pass_rate": d_chk,
                "delta_scope_clean_rate": d_scope,
                "delta_wall_time_s": d_wall,
                "delta_model_duration_ms": d_model_ms,
                "delta_total_tokens": d_tok,
                "delta_effective_cost_tokens": d_eff,
                "mcnemar_b": mb,
                "mcnemar_c": mc,
                "exact_mcnemar_p": mp,
                "pareto": row_pareto,
                "_base_n": b_n, "_base_s": b_s or 0,
                "_cand_n": c_n, "_cand_s": c_s or 0,
                "_base_cost": b_cost, "_cand_cost": c_cost,
            }
            rows.append(row)

            reg_reasons = []
            imp_reasons = []
            if d_p1 is not None and d_p1 < -tol:
                reg_reasons.append(f"pass@1 {bo['pass_at_1']} -> {co['pass_at_1']} ({d_p1:+.4f})")
            elif d_p1 is not None and d_p1 > tol:
                imp_reasons.append(f"pass@1 {bo['pass_at_1']} -> {co['pass_at_1']} ({d_p1:+.4f})")
            if d_pk is not None and d_pk < -tol:
                reg_reasons.append(f"pass^k {bo['pass_pow_k']} -> {co['pass_pow_k']} ({d_pk:+.4f})")
            elif d_pk is not None and d_pk > tol:
                imp_reasons.append(f"pass^k {bo['pass_pow_k']} -> {co['pass_pow_k']} ({d_pk:+.4f})")
            if d_chk is not None and d_chk < -tol:
                reg_reasons.append(f"checks {bo['check_pass_rate']} -> {co['check_pass_rate']} ({d_chk:+.4f})")
            elif d_chk is not None and d_chk > tol:
                imp_reasons.append(f"checks {bo['check_pass_rate']} -> {co['check_pass_rate']} ({d_chk:+.4f})")
            if d_scope is not None and d_scope < -tol:
                reg_reasons.append(f"scope {bd['scope_clean_rate']} -> {cd['scope_clean_rate']} ({d_scope:+.4f})")

            if reg_reasons:
                regressions.append({"target": f"{tid}/{a}", "reasons": reg_reasons})
            elif imp_reasons:
                improvements.append({"target": f"{tid}/{a}", "reasons": imp_reasons})

    stats_summary = _build_suite_statistics(
        rows,
        score_base_key="baseline_pass_at_1",
        score_cand_key="candidate_pass_at_1",
        pk_base_key="baseline_pass_pow_k",
        pk_cand_key="candidate_pass_pow_k",
        target_fn=lambda r: f"{r['task_id']}/{r['arm']}",
        tol=tol,
    )

    return {
        "kind": "workbench-comparison",
        "baseline_meta": base.get("metadata", {}),
        "candidate_meta": cand.get("metadata", {}),
        "shared_tasks": shared_ids,
        "rows": rows,
        "statistics": stats_summary,
        "regressions": regressions,
        "improvements": improvements,
        "has_regressions": len(regressions) > 0,
    }


def _compare_skill_benchmarks(base: dict, cand: dict, config: str | None, tol: float) -> dict:
    b_evals = {e["name"]: e for e in base.get("evals", [])}
    c_evals = {e["name"]: e for e in cand.get("evals", [])}
    shared = sorted(b_evals.keys() & c_evals.keys())
    target_cfg = config or cand.get("metadata", {}).get("primary") or "with_skill"

    regressions: list[dict] = []
    improvements: list[dict] = []
    rows: list[dict] = []

    for name in shared:
        b_data = b_evals[name].get(target_cfg)
        c_data = c_evals[name].get(target_cfg)
        if not b_data or not c_data:
            continue
        b_n = b_data.get("runs")
        c_n = c_data.get("runs")
        b_p1 = b_data.get("strict_pass_rate") if b_data.get("strict_pass_rate") is not None else b_data.get("pass_rate")
        c_p1 = c_data.get("strict_pass_rate") if c_data.get("strict_pass_rate") is not None else c_data.get("pass_rate")
        b_s = b_data.get("strict_pass_count")
        c_s = c_data.get("strict_pass_count")
        if b_s is None and b_n and b_p1 is not None:
            b_s = max(0, min(b_n, round(b_p1 * b_n)))
        if c_s is None and c_n and c_p1 is not None:
            c_s = max(0, min(c_n, round(c_p1 * c_n)))

        b_p1_ci, b_pk_ci = _extract_wilson(b_p1, b_n, b_s)
        c_p1_ci, c_pk_ci = _extract_wilson(c_p1, c_n, c_s)
        mb, mc, mp = _row_mcnemar(b_s, b_n, c_s, c_n, b_p1, c_p1, tol)

        d_pr = _diff_num(c_data.get("pass_rate"), b_data.get("pass_rate"))
        d_p1 = _diff_num(c_p1, b_p1)
        d_pk = _diff_num(c_data.get("pass_pow_k"), b_data.get("pass_pow_k"))
        d_time = _diff_num(c_data.get("time_seconds"), b_data.get("time_seconds"), 2)
        d_model_ms = _diff_num(c_data.get("model_duration_ms"), b_data.get("model_duration_ms"), 0)
        d_tok = _diff_num(c_data.get("tokens"), b_data.get("tokens"), 0)
        d_eff = _diff_num(c_data.get("effective_cost_tokens"), b_data.get("effective_cost_tokens"), 2)

        b_cost = b_data.get("effective_cost_tokens") if b_data.get("effective_cost_tokens") is not None else b_data.get("tokens")
        c_cost = c_data.get("effective_cost_tokens") if c_data.get("effective_cost_tokens") is not None else c_data.get("tokens")
        row_pareto = pareto_dominance(c_p1, c_cost, b_p1, b_cost, score_tol=tol)

        rows.append({
            "eval": name,
            "config": target_cfg,
            "baseline_pass_rate": b_data.get("pass_rate"),
            "candidate_pass_rate": c_data.get("pass_rate"),
            "baseline_pass_at_1": b_p1,
            "candidate_pass_at_1": c_p1,
            "baseline_pass_at_1_wilson_95": b_p1_ci,
            "candidate_pass_at_1_wilson_95": c_p1_ci,
            "delta_pass_rate": d_pr,
            "delta_pass_at_1": d_p1,
            "baseline_pass_pow_k": b_data.get("pass_pow_k"),
            "candidate_pass_pow_k": c_data.get("pass_pow_k"),
            "baseline_pass_pow_k_wilson_95": b_pk_ci,
            "candidate_pass_pow_k_wilson_95": c_pk_ci,
            "delta_pass_pow_k": d_pk,
            "delta_time_seconds": d_time,
            "delta_model_duration_ms": d_model_ms,
            "delta_tokens": d_tok,
            "delta_effective_cost_tokens": d_eff,
            "mcnemar_b": mb,
            "mcnemar_c": mc,
            "exact_mcnemar_p": mp,
            "pareto": row_pareto,
            "_base_n": b_n, "_base_s": b_s or 0,
            "_cand_n": c_n, "_cand_s": c_s or 0,
            "_base_cost": b_cost, "_cand_cost": c_cost,
        })

        reg_reasons = []
        imp_reasons = []
        if d_pr is not None and d_pr < -tol:
            reg_reasons.append(f"pass_rate {b_data['pass_rate']} -> {c_data['pass_rate']} ({d_pr:+.4f})")
        elif d_pr is not None and d_pr > tol:
            imp_reasons.append(f"pass_rate {b_data['pass_rate']} -> {c_data['pass_rate']} ({d_pr:+.4f})")
        if d_pk is not None and d_pk < -tol:
            reg_reasons.append(f"pass^k {b_data.get('pass_pow_k')} -> {c_data.get('pass_pow_k')} ({d_pk:+.4f})")

        # Assertion-level regression check
        b_as = b_data.get("assertions") or {}
        c_as = c_data.get("assertions") or {}
        for aid in sorted(b_as.keys() & c_as.keys()):
            d_a = _diff_num(c_as[aid].get("rate"), b_as[aid].get("rate"))
            if d_a is not None and d_a < -tol:
                reg_reasons.append(f"assertion `{aid}` {b_as[aid]['rate']} -> {c_as[aid]['rate']}")

        if reg_reasons:
            regressions.append({"target": f"{name}/{target_cfg}", "reasons": reg_reasons})
        elif imp_reasons:
            improvements.append({"target": f"{name}/{target_cfg}", "reasons": imp_reasons})

    stats_summary = _build_suite_statistics(
        rows,
        score_base_key="baseline_pass_at_1",
        score_cand_key="candidate_pass_at_1",
        pk_base_key="baseline_pass_pow_k",
        pk_cand_key="candidate_pass_pow_k",
        target_fn=lambda r: f"{r['eval']}/{r['config']}",
        tol=tol,
    )

    return {
        "kind": "skill-benchmark-comparison",
        "config": target_cfg,
        "baseline_meta": base.get("metadata", {}),
        "candidate_meta": cand.get("metadata", {}),
        "shared_evals": shared,
        "rows": rows,
        "statistics": stats_summary,
        "regressions": regressions,
        "improvements": improvements,
        "has_regressions": len(regressions) > 0,
    }


def _compare_global_prompt(base: dict, cand: dict, arm: str | None, tol: float) -> dict:
    b_scens = {s["id"]: s for s in base.get("scenarios", [])}
    c_scens = {s["id"]: s for s in cand.get("scenarios", [])}
    shared = sorted(b_scens.keys() & c_scens.keys())

    regressions: list[dict] = []
    improvements: list[dict] = []
    rows: list[dict] = []

    for sid in shared:
        b_arms = b_scens[sid].get("arms", {})
        c_arms = c_scens[sid].get("arms", {})
        arms = [arm] if arm else sorted(b_arms.keys() & c_arms.keys())
        for a in arms:
            if a not in b_arms or a not in c_arms:
                continue
            ba, ca = b_arms[a], c_arms[a]
            b_n = (ba.get("counts") or {}).get("completed")
            c_n = (ca.get("counts") or {}).get("completed")
            b_s = ba.get("strict_pass_count")
            c_s = ca.get("strict_pass_count")
            b_p1_ci, b_pk_ci = _extract_wilson(ba.get("pass_at_1"), b_n, b_s)
            c_p1_ci, c_pk_ci = _extract_wilson(ca.get("pass_at_1"), c_n, c_s)
            mb, mc, mp = _row_mcnemar(b_s, b_n, c_s, c_n, ba.get("pass_at_1"), ca.get("pass_at_1"), tol)

            d_p1 = _diff_num(ca.get("pass_at_1"), ba.get("pass_at_1"))
            d_pk = _diff_num(ca.get("pass_pow_k"), ba.get("pass_pow_k"))
            d_eff = _diff_num(ca.get("effective_cost_tokens"), ba.get("effective_cost_tokens"), 2)
            d_tok = _diff_num(ca.get("total_tokens"), ba.get("total_tokens"), 0)
            d_model_ms = _diff_num(ca.get("model_duration_ms"), ba.get("model_duration_ms"), 0)

            b_cost = ba.get("effective_cost_tokens") if ba.get("effective_cost_tokens") is not None else ba.get("total_tokens")
            c_cost = ca.get("effective_cost_tokens") if ca.get("effective_cost_tokens") is not None else ca.get("total_tokens")
            row_pareto = pareto_dominance(ca.get("pass_at_1"), c_cost, ba.get("pass_at_1"), b_cost, score_tol=tol)

            rows.append({
                "scenario_id": sid,
                "slice": c_scens[sid].get("slice"),
                "arm": a,
                "baseline_pass_at_1": ba.get("pass_at_1"),
                "candidate_pass_at_1": ca.get("pass_at_1"),
                "baseline_pass_at_1_wilson_95": b_p1_ci,
                "candidate_pass_at_1_wilson_95": c_p1_ci,
                "delta_pass_at_1": d_p1,
                "baseline_pass_pow_k": ba.get("pass_pow_k"),
                "candidate_pass_pow_k": ca.get("pass_pow_k"),
                "baseline_pass_pow_k_wilson_95": b_pk_ci,
                "candidate_pass_pow_k_wilson_95": c_pk_ci,
                "delta_pass_pow_k": d_pk,
                "delta_effective_cost_tokens": d_eff,
                "delta_total_tokens": d_tok,
                "delta_model_duration_ms": d_model_ms,
                "mcnemar_b": mb,
                "mcnemar_c": mc,
                "exact_mcnemar_p": mp,
                "pareto": row_pareto,
                "_base_n": b_n, "_base_s": b_s or 0,
                "_cand_n": c_n, "_cand_s": c_s or 0,
                "_base_cost": b_cost, "_cand_cost": c_cost,
            })

            reg_reasons, imp_reasons = [], []
            if d_p1 is not None and d_p1 < -tol:
                reg_reasons.append(f"pass@1 {ba['pass_at_1']} -> {ca['pass_at_1']} ({d_p1:+.4f})")
            elif d_p1 is not None and d_p1 > tol:
                imp_reasons.append(f"pass@1 {ba['pass_at_1']} -> {ca['pass_at_1']} ({d_p1:+.4f})")
            if d_pk is not None and d_pk < -tol:
                reg_reasons.append(f"pass^k {ba['pass_pow_k']} -> {ca['pass_pow_k']} ({d_pk:+.4f})")
            if reg_reasons:
                regressions.append({"target": f"{sid}/{a}", "reasons": reg_reasons})
            elif imp_reasons:
                improvements.append({"target": f"{sid}/{a}", "reasons": imp_reasons})

    stats_summary = _build_suite_statistics(
        rows,
        score_base_key="baseline_pass_at_1",
        score_cand_key="candidate_pass_at_1",
        pk_base_key="baseline_pass_pow_k",
        pk_cand_key="candidate_pass_pow_k",
        target_fn=lambda r: f"{r['scenario_id']}/{r['arm']}",
        tol=tol,
    )

    return {
        "kind": "global-prompt-comparison",
        "baseline_meta": base.get("metadata", {}),
        "candidate_meta": cand.get("metadata", {}),
        "shared_scenarios": shared,
        "rows": rows,
        "statistics": stats_summary,
        "regressions": regressions,
        "improvements": improvements,
        "has_regressions": len(regressions) > 0,
    }


def compare_reports(
    baseline_path: Path,
    candidate_path: Path,
    *,
    arm_or_config: str | None = None,
    tolerance: float = 1e-4,
) -> dict:
    base = _load(baseline_path)
    cand = _load(candidate_path)
    if base.get("kind") == "workbench-report" and cand.get("kind") == "workbench-report":
        return _compare_workbenches(base, cand, arm_or_config, tolerance)
    if base.get("kind") == "global-prompt-report" and cand.get("kind") == "global-prompt-report":
        return _compare_global_prompt(base, cand, arm_or_config, tolerance)
    if "evals" in base and "evals" in cand:
        return _compare_skill_benchmarks(base, cand, arm_or_config, tolerance)
    raise ValueError(
        "unsupported or mismatched report formats: expected two workbench-report.json, "
        "two global-prompt-report.json, or two benchmark.json files"
    )


def _fmt_ci(ci: list[float] | None) -> str:
    if not ci or len(ci) != 2:
        return "-"
    return f"[{ci[0]:.3f}, {ci[1]:.3f}]"


def _fmt_bca(bca: dict | None) -> str:
    if not bca:
        return "-"
    return f"{bca['mean_diff']:+.4f} [{bca['ci_low']:+.4f}, {bca['ci_high']:+.4f}]"


def render_comparison_markdown(diff: dict) -> str:
    verdict = "REGRESSION DETECTED" if diff["has_regressions"] else "NO REGRESSIONS"
    lines = [
        f"# Evaluation Regression Comparison — {verdict}",
        "",
        f"- **Kind**: `{diff['kind']}`",
        f"- **Baseline**: `{diff['baseline_meta'].get('agent')}` / `{diff['baseline_meta'].get('model')}` ({diff['baseline_meta'].get('timestamp')})",
        f"- **Candidate**: `{diff['candidate_meta'].get('agent')}` / `{diff['candidate_meta'].get('model')}` ({diff['candidate_meta'].get('timestamp')})",
        "",
    ]

    st = diff.get("statistics")
    if st:
        dp = st["discordant_pairs"]
        lines += [
            "## Statistical Summary",
            "",
            f"- **Paired units (`n`)**: `{st['n_paired']}`",
            f"- **pass@1**: `{st['baseline_pass_at_1']}` (Wilson 95% {_fmt_ci(st['baseline_pass_at_1_wilson_95'])}) → "
            f"`{st['candidate_pass_at_1']}` (Wilson 95% {_fmt_ci(st['candidate_pass_at_1_wilson_95'])})",
            f"- **pass^k**: `{st['baseline_pass_pow_k']}` (Wilson 95% {_fmt_ci(st['baseline_pass_pow_k_wilson_95'])}) → "
            f"`{st['candidate_pass_pow_k']}` (Wilson 95% {_fmt_ci(st['candidate_pass_pow_k_wilson_95'])})",
            f"- **Exact McNemar**: `p = {st['exact_mcnemar_p']}` (candidate_only={dp['candidate_only']}, baseline_only={dp['baseline_only']})",
            f"- **Paired Bootstrap BCa 95% CI (Δpass@1)**: `{_fmt_bca(st['paired_bootstrap_bca_pass_at_1'])}`",
            f"- **Paired Bootstrap BCa 95% CI (Δpass^k)**: `{_fmt_bca(st['paired_bootstrap_bca_pass_pow_k'])}`",
            f"- **Efficiency Delta**: Δeffective_cost_tokens=`{st['delta_effective_cost_tokens']}`, "
            f"Δtotal_tokens=`{st['delta_total_tokens']}`, Δmodel_duration_ms=`{st['delta_model_duration_ms']}`",
            f"- **Pareto Dominance**: `{st['pareto_dominance']}`",
        ]
        if st.get("responsive_summary"):
            rsum = st["responsive_summary"]
            lines.append(
                f"- **Responsive Units (`r/n`)**: `{rsum['responsive_count']}/{rsum['total_paired']}` "
                f"(floor_tied={rsum['floor_tied_count']}, ceiling_tied={rsum['ceiling_tied_count']}), "
                f"pooled Δ=`{rsum['pooled_delta']}`, responsive-only Δ=`{rsum['responsive_delta']}`"
            )
        if st.get("wilcoxon_warning"):
            lines.append(f"- **Small-Sample Warning**: {st['wilcoxon_warning']}")
        lines.append("")

    if diff["regressions"]:
        lines += ["## Regressions", ""]
        for item in diff["regressions"]:
            lines.append(f"- **`{item['target']}`**: {'; '.join(item['reasons'])}")
        lines.append("")
    if diff["improvements"]:
        lines += ["## Improvements", ""]
        for item in diff["improvements"]:
            lines.append(f"- **`{item['target']}`**: {'; '.join(item['reasons'])}")
        lines.append("")

    if diff["kind"] == "workbench-comparison":
        lines += [
            "## Task-by-Task Delta",
            "",
            "| Task / Arm | pass@1 (base → cand) | Δpass@1 | Δpass^k | Δeff_cost | McNemar p | Holm p | Pareto |",
            "|---|---|---|---|---|---|---|---|",
        ]
        for r in diff["rows"]:
            lines.append(
                f"| `{r['task_id']}/{r['arm']}` | {r['baseline_pass_at_1']} → {r['candidate_pass_at_1']} | "
                f"{r['delta_pass_at_1']} | {r['delta_pass_pow_k']} | {r['delta_effective_cost_tokens']} | "
                f"{r.get('exact_mcnemar_p')} | {r.get('holm_p')} | {r.get('pareto') or '-'} |"
            )
    elif diff["kind"] == "global-prompt-comparison":
        lines += [
            "## Scenario-by-Scenario Delta",
            "",
            "| Scenario / Arm | pass@1 (base → cand) | Δpass@1 | Δpass^k | Δeff_cost | McNemar p | Holm p | Pareto |",
            "|---|---|---|---|---|---|---|---|",
        ]
        for r in diff["rows"]:
            lines.append(
                f"| `{r['scenario_id']}/{r['arm']}` | {r['baseline_pass_at_1']} → {r['candidate_pass_at_1']} | "
                f"{r['delta_pass_at_1']} | {r['delta_pass_pow_k']} | {r['delta_effective_cost_tokens']} | "
                f"{r.get('exact_mcnemar_p')} | {r.get('holm_p')} | {r.get('pareto') or '-'} |"
            )
    else:
        lines += [
            "## Eval-by-Eval Delta",
            "",
            "| Eval | pass_rate (base → cand) | Δpass_rate | Δpass^k | Δeff_cost | McNemar p | Holm p | Pareto |",
            "|---|---|---|---|---|---|---|---|",
        ]
        for r in diff["rows"]:
            lines.append(
                f"| `{r['eval']}` | {r['baseline_pass_rate']} → {r['candidate_pass_rate']} | "
                f"{r['delta_pass_rate']} | {r['delta_pass_pow_k']} | {r['delta_effective_cost_tokens']} | "
                f"{r.get('exact_mcnemar_p')} | {r.get('holm_p')} | {r.get('pareto') or '-'} |"
            )
    lines.append("")
    return "\n".join(lines)
