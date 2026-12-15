"""Structured baseline vs. candidate regression comparator for skill benchmarks and workbench reports."""

from __future__ import annotations

from pathlib import Path
import json


def _load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def _diff_num(cand, base, digits: int = 4):
    if cand is None or base is None:
        return None
    val = cand - base
    return round(val) if digits == 0 else round(val, digits)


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

            d_p1 = _diff_num(co.get("pass_at_1"), bo.get("pass_at_1"))
            d_pk = _diff_num(co.get("pass_pow_k"), bo.get("pass_pow_k"))
            d_chk = _diff_num(co.get("check_pass_rate"), bo.get("check_pass_rate"))
            d_scope = _diff_num(cd.get("scope_clean_rate"), bd.get("scope_clean_rate"))
            d_wall = _diff_num(ce.get("wall_time_s"), be.get("wall_time_s"), 2)
            d_tok = _diff_num(ce.get("total_tokens"), be.get("total_tokens"), 0)

            row = {
                "task_id": tid,
                "arm": a,
                "baseline_pass_at_1": bo.get("pass_at_1"),
                "candidate_pass_at_1": co.get("pass_at_1"),
                "delta_pass_at_1": d_p1,
                "baseline_pass_pow_k": bo.get("pass_pow_k"),
                "candidate_pass_pow_k": co.get("pass_pow_k"),
                "delta_pass_pow_k": d_pk,
                "delta_check_pass_rate": d_chk,
                "delta_scope_clean_rate": d_scope,
                "delta_wall_time_s": d_wall,
                "delta_total_tokens": d_tok,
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

    return {
        "kind": "workbench-comparison",
        "baseline_meta": base.get("metadata", {}),
        "candidate_meta": cand.get("metadata", {}),
        "shared_tasks": shared_ids,
        "rows": rows,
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
        d_pr = _diff_num(c_data.get("pass_rate"), b_data.get("pass_rate"))
        d_pk = _diff_num(c_data.get("pass_pow_k"), b_data.get("pass_pow_k"))
        d_time = _diff_num(c_data.get("time_seconds"), b_data.get("time_seconds"), 2)
        d_tok = _diff_num(c_data.get("tokens"), b_data.get("tokens"), 0)

        rows.append({
            "eval": name,
            "config": target_cfg,
            "baseline_pass_rate": b_data.get("pass_rate"),
            "candidate_pass_rate": c_data.get("pass_rate"),
            "delta_pass_rate": d_pr,
            "delta_pass_pow_k": d_pk,
            "delta_time_seconds": d_time,
            "delta_tokens": d_tok,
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

    return {
        "kind": "skill-benchmark-comparison",
        "config": target_cfg,
        "baseline_meta": base.get("metadata", {}),
        "candidate_meta": cand.get("metadata", {}),
        "shared_evals": shared,
        "rows": rows,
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
    if "evals" in base and "evals" in cand:
        return _compare_skill_benchmarks(base, cand, arm_or_config, tolerance)
    raise ValueError(
        "unsupported or mismatched report formats: expected two workbench-report.json or two benchmark.json files"
    )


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
            "| Task / Arm | pass@1 (base → cand) | Δpass@1 | Δpass^k | Δchecks | Δwall (s) | Δtokens |",
            "|---|---|---|---|---|---|---|",
        ]
        for r in diff["rows"]:
            lines.append(
                f"| `{r['task_id']}/{r['arm']}` | {r['baseline_pass_at_1']} → {r['candidate_pass_at_1']} | "
                f"{r['delta_pass_at_1']} | {r['delta_pass_pow_k']} | {r['delta_check_pass_rate']} | "
                f"{r['delta_wall_time_s']} | {r['delta_total_tokens']} |"
            )
    else:
        lines += [
            "## Eval-by-Eval Delta",
            "",
            "| Eval | pass_rate (base → cand) | Δpass_rate | Δpass^k | Δtime (s) | Δtokens |",
            "|---|---|---|---|---|---|",
        ]
        for r in diff["rows"]:
            lines.append(
                f"| `{r['eval']}` | {r['baseline_pass_rate']} → {r['candidate_pass_rate']} | "
                f"{r['delta_pass_rate']} | {r['delta_pass_pow_k']} | {r['delta_time_seconds']} | {r['delta_tokens']} |"
            )
    lines.append("")
    return "\n".join(lines)
