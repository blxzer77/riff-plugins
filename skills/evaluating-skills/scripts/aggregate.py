#!/usr/bin/env python3
"""Aggregate graded runs of one iteration into benchmark.json and benchmark.md.

Computes both TOT (Treatment-On-the-Treated, excluding `not_treated` runs where the
skill was not loaded; default primary metrics) and ITT (Intent-To-Treat, including
all valid graded runs), with Wilson 95% CIs for `pass@1` and `pass^k`, exact McNemar
& paired bootstrap BCa statistics, and `effective_cost_tokens` / `model_duration_ms`
deltas.

Example:
    aggregate.py --iteration .workspace/writing-tests/iteration-1
"""

from __future__ import annotations

import argparse
import statistics
import sys
from pathlib import Path

if __name__ == "__main__":
    sys.dont_write_bytecode = True

from common import die, load_stats_module, read_json, utc_now, write_json  # noqa: E402

PRIMARY = "with_skill"
BASELINES = ("without_skill", "old_skill")


def mean(values):
    values = [v for v in values if v is not None]
    return statistics.fmean(values) if values else None


def spread(values, digits=4):
    values = [v for v in values if v is not None]
    if not values:
        return {"mean": None, "stddev": None}
    sd = statistics.pstdev(values) if len(values) > 1 else 0.0
    if digits == 0:
        return {"mean": round(statistics.fmean(values)), "stddev": round(sd)}
    return {"mean": round(statistics.fmean(values), digits), "stddev": round(sd, digits)}


def _round_ci(ci: tuple[float, float] | None, digits: int = 4) -> list[float] | None:
    if ci is None:
        return None
    return [round(ci[0], digits), round(ci[1], digits)]


def _summarize_bucket(records: list[dict], stats) -> dict:
    """Summarize a list of valid run records (used identically for TOT and ITT)."""
    rates = [r["pass_rate"] for r in records if r["pass_rate"] is not None]
    strict_passes = [1 if r["pass_rate"] >= 1.0 else 0 for r in records if r["pass_rate"] is not None]
    k = len(strict_passes)
    strict_successes = sum(strict_passes)
    strict_rate = (strict_successes / k) if k else None
    pass_pow_k = None if strict_rate is None else round(strict_rate ** k, 4)
    p1_ci = _round_ci(stats.wilson_ci(strict_successes, k)) if k else None
    pk_ci = _round_ci(stats.wilson_pass_pow_k_ci(strict_successes, k, k)) if k else None

    times = [r["time_seconds"] for r in records if r["time_seconds"] is not None]
    wall_ms = [r["wall_ms"] for r in records if r["wall_ms"] is not None]
    model_ms = [r["model_duration_ms"] for r in records if r["model_duration_ms"] is not None]
    tokens = [r["total_tokens"] for r in records if r["total_tokens"] is not None]
    eff_cost = [r["effective_cost_tokens"] for r in records if r["effective_cost_tokens"] is not None]
    ctx_in = [r["context_input_tokens"] for r in records if r["context_input_tokens"] is not None]
    in_tok = [r["input_tokens"] for r in records if r["input_tokens"] is not None]
    out_tok = [r["output_tokens"] for r in records if r["output_tokens"] is not None]
    cache_tok = [r["cache_read_tokens"] for r in records if r["cache_read_tokens"] is not None]

    out = {
        "pass_rate": None if not rates else round(statistics.fmean(rates), 4),
        "strict_pass_rate": None if strict_rate is None else round(strict_rate, 4),
        "strict_pass_count": strict_successes,
        "pass_at_1_wilson_95": p1_ci,
        "pass_pow_k": pass_pow_k,
        "pass_pow_k_wilson_95": pk_ci,
        "strict_pass_all_k": None if k == 0 else (strict_successes == k),
        "time_seconds": None if not times else round(statistics.fmean(times), 2),
        "wall_ms": None if not wall_ms else round(statistics.fmean(wall_ms)),
        "model_duration_ms": None if not model_ms else round(statistics.fmean(model_ms)),
        "tokens": None if not tokens else round(statistics.fmean(tokens)),
        "effective_cost_tokens": None if not eff_cost else round(statistics.fmean(eff_cost), 2),
        "context_input_tokens": None if not ctx_in else round(statistics.fmean(ctx_in)),
        "runs": len(rates),
    }
    if in_tok:
        out["input_tokens"] = round(statistics.fmean(in_tok))
    if out_tok:
        out["output_tokens"] = round(statistics.fmean(out_tok))
    if cache_tok:
        out["cache_read_tokens"] = round(statistics.fmean(cache_tok))
    return out


def collect(config_dir: Path) -> dict:
    stats = load_stats_module()
    tot_records: list[dict] = []
    itt_records: list[dict] = []
    verdicts: dict[str, list[bool]] = {}
    assertion_texts: dict[str, str] = {}
    counts = {"requested_runs": 0, "completed_runs": 0, "itt_completed_runs": 0,
              "errored_runs": 0, "timed_out_runs": 0, "untreated_runs": 0,
              "graded_untreated_runs": 0, "contaminated_runs": 0,
              "missing_grading_runs": 0, "invalid_grading_runs": 0,
              "missing_token_runs": 0, "retry_runs": 0,
              "retry_attempts": 0, "retry_error_attempts": 0}
    runs = sorted(config_dir.glob("run-*"))
    counts["requested_runs"] = len(runs)
    stop_reasons: list[str] = []
    for run in runs:
        timing = read_json(run / "timing.json") if (run / "timing.json").is_file() else {}
        stop_reasons.append(stats.classify_stop_reason(timing))
        if timing.get("timed_out"):
            counts["timed_out_runs"] += 1
            print(f"warning: {run} timed out; excluded", file=sys.stderr)
            continue
        if timing.get("error"):
            counts["errored_runs"] += 1
            print(f"warning: {run} ended in an agent error; excluded", file=sys.stderr)
            continue
        if timing.get("contaminated"):
            counts["contaminated_runs"] += 1
            print(f"warning: {run} escaped sandbox (contaminated); excluded", file=sys.stderr)
            continue

        is_untreated = timing.get("treatment_status") == "not_treated"
        grading = read_json(run / "grading.json") if (run / "grading.json").is_file() else None

        if is_untreated:
            counts["untreated_runs"] += 1
            print(f"warning: {run} did not load the skill; excluded from TOT", file=sys.stderr)
            # Include in ITT if grading succeeded and produced a numeric pass_rate.
            if grading is not None and grading.get("status", "valid") == "valid":
                pr = (grading.get("summary") or {}).get("pass_rate")
                if pr is not None:
                    counts["graded_untreated_runs"] += 1
                    counts["itt_completed_runs"] += 1
                    itt_records.append(_extract_record(timing, pr))
            continue

        if grading is None:
            counts["missing_grading_runs"] += 1
            print(f"warning: {run} has no grading.json; excluded", file=sys.stderr)
            continue
        if grading.get("status", "valid") != "valid":
            counts["invalid_grading_runs"] += 1
            print(f"warning: {run} has invalid grading; excluded", file=sys.stderr)
            continue

        summary = grading.get("summary", {})
        pr = summary.get("pass_rate")
        rec = _extract_record(timing, pr)
        tot_records.append(rec)
        itt_records.append(rec)
        counts["completed_runs"] += 1
        counts["itt_completed_runs"] += 1
        retry_count = timing.get("retry_count", 0)
        counts["retry_runs"] += int(retry_count > 0)
        counts["retry_attempts"] += retry_count
        counts["retry_error_attempts"] += timing.get("retry_error_count", 0)
        if timing.get("total_tokens") is None:
            counts["missing_token_runs"] += 1
        for result in grading.get("assertion_results", []):
            key = result.get("id") or result.get("text")
            verdicts.setdefault(key, []).append(bool(result.get("passed")))
            assertion_texts[key] = result.get("text", key)

    tot_summary = _summarize_bucket(tot_records, stats)
    itt_summary = _summarize_bucket(itt_records, stats)
    itt_summary["treated_runs"] = len(tot_records)
    itt_summary["not_treated_runs"] = counts["untreated_runs"]

    out = dict(tot_summary)
    out["not_treated_runs"] = counts["untreated_runs"]
    out["itt"] = itt_summary
    out["counts"] = counts
    out["stop_reasons"] = stats.summarize_stop_reasons(stop_reasons)
    out["_majority"] = {t: sum(v) * 2 > len(v) for t, v in verdicts.items()}
    out["_assertions"] = {
        t: {"text": assertion_texts[t], "passed": sum(v), "total": len(v),
            "rate": round(sum(v) / len(v), 4)}
        for t, v in verdicts.items()
    }
    return out


def _extract_record(timing: dict, pass_rate: float | None) -> dict:
    dur_ms = timing.get("duration_ms")
    wall_ms = timing.get("wall_ms") if timing.get("wall_ms") is not None else dur_ms
    return {
        "pass_rate": pass_rate,
        "time_seconds": (dur_ms / 1000.0) if dur_ms is not None else None,
        "wall_ms": wall_ms,
        "model_duration_ms": timing.get("model_duration_ms"),
        "total_tokens": timing.get("total_tokens"),
        "effective_cost_tokens": timing.get("effective_cost_tokens"),
        "context_input_tokens": timing.get("context_input_tokens"),
        "input_tokens": timing.get("input_tokens"),
        "output_tokens": timing.get("output_tokens"),
        "cache_read_tokens": timing.get("cache_read_tokens"),
    }


def _compute_paired_delta(paired: list[tuple[dict, dict]], stats) -> dict:
    """Compute paired primary - baseline delta with McNemar & BCa bootstrap stats."""
    def _diffs(key: str):
        return [a[key] - b[key] for a, b in paired
                if a.get(key) is not None and b.get(key) is not None]

    pr_diffs = _diffs("pass_rate")
    sp_diffs = _diffs("strict_pass_rate")
    pk_diffs = _diffs("pass_pow_k")
    time_diffs = _diffs("time_seconds")
    model_ms_diffs = _diffs("model_duration_ms")
    tok_diffs = _diffs("tokens")
    eff_diffs = _diffs("effective_cost_tokens")

    out = {
        "pass_rate": round(statistics.fmean(pr_diffs), 4) if pr_diffs else None,
        "strict_pass_rate": round(statistics.fmean(sp_diffs), 4) if sp_diffs else None,
        "pass_pow_k": round(statistics.fmean(pk_diffs), 4) if pk_diffs else None,
        "time_seconds": round(statistics.fmean(time_diffs), 2) if time_diffs else None,
        "model_duration_ms": round(statistics.fmean(model_ms_diffs)) if model_ms_diffs else None,
        "tokens": round(statistics.fmean(tok_diffs)) if tok_diffs else None,
        "effective_cost_tokens": round(statistics.fmean(eff_diffs), 2) if eff_diffs else None,
        "paired_evals": len(paired),
    }

    # Exact McNemar on per-eval strict pass discordant pairs (majority >= 0.5 or all-pass).
    b_cnt = sum(1 for a, b in paired
                if (a.get("strict_pass_rate") or 0) > (b.get("strict_pass_rate") or 0))
    c_cnt = sum(1 for a, b in paired
                if (b.get("strict_pass_rate") or 0) > (a.get("strict_pass_rate") or 0))
    out["mcnemar_b"] = b_cnt
    out["mcnemar_c"] = c_cnt
    out["exact_mcnemar_p"] = round(stats.exact_mcnemar_p(b_cnt, c_cnt), 6)

    if getattr(stats, "paired_bootstrap_bca", None) is not None:
        if pr_diffs:
            m, lo, hi = stats.paired_bootstrap_bca(pr_diffs)
            out["pass_rate_bootstrap_bca_95"] = [round(lo, 4), round(hi, 4)]
        if sp_diffs:
            m, lo, hi = stats.paired_bootstrap_bca(sp_diffs)
            out["strict_pass_rate_bootstrap_bca_95"] = [round(lo, 4), round(hi, 4)]

    if getattr(stats, "responsive_paired_summary", None) is not None:
        strict_pairs = [
            (b["strict_pass_rate"], a["strict_pass_rate"])
            for a, b in paired
            if a.get("strict_pass_rate") is not None and b.get("strict_pass_rate") is not None
        ]
        out["responsive_summary"] = stats.responsive_paired_summary(
            [b for b, _ in strict_pairs],
            [a for _, a in strict_pairs],
        )

    if len(paired) <= 5:
        out["wilcoxon_note"] = (
            f"n_evals={len(paired)} <= 5 (minimum two-sided Wilcoxon p={stats.wilcoxon_min_p(len(paired)):.4f} > 0.05); "
            "Wilcoxon significance not claimed."
        )

    if getattr(stats, "pareto_dominance", None) is not None and paired:
        p_score = mean([a.get("strict_pass_rate") for a, _ in paired])
        b_score = mean([b.get("strict_pass_rate") for _, b in paired])
        p_cost = mean([a.get("effective_cost_tokens") for a, _ in paired]) or mean([a.get("tokens") for a, _ in paired])
        b_cost = mean([b.get("effective_cost_tokens") for _, b in paired]) or mean([b.get("tokens") for _, b in paired])
        out["pareto_dominance"] = stats.pareto_dominance(p_score, p_cost, b_score, b_cost)
    return out


def _suite_bucket_summary(rows: list[dict], stats) -> dict:
    tot_runs = sum(r.get("runs", 0) for r in rows)
    tot_strict = sum(r.get("strict_pass_count", 0) for r in rows)
    ks = [r.get("runs", 0) for r in rows if r.get("runs", 0) > 0]
    rep_k = round(statistics.fmean(ks)) if ks else 1
    p1_ci = _round_ci(stats.wilson_ci(tot_strict, tot_runs)) if tot_runs else None
    pk_ci = _round_ci(stats.wilson_pass_pow_k_ci(tot_strict, tot_runs, max(1, rep_k))) if tot_runs else None
    return {
        "pass_rate": spread([r.get("pass_rate") for r in rows]),
        "strict_pass_rate": spread([r.get("strict_pass_rate") for r in rows]),
        "pass_at_1_wilson_95": p1_ci,
        "pass_pow_k": spread([r.get("pass_pow_k") for r in rows]),
        "pass_pow_k_wilson_95": pk_ci,
        "time_seconds": spread([r.get("time_seconds") for r in rows], 2),
        "model_duration_ms": spread([r.get("model_duration_ms") for r in rows], 0),
        "tokens": spread([r.get("tokens") for r in rows], 0),
        "effective_cost_tokens": spread([r.get("effective_cost_tokens") for r in rows], 2),
        "total_valid_runs": tot_runs,
    }


def delta(a, b):
    return None if a is None or b is None else round(a - b, 4)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--iteration", required=True, type=Path, help="iteration-N directory")
    args = parser.parse_args()
    iter_dir = args.iteration.resolve()
    if not iter_dir.is_dir():
        die(f"no such iteration directory: {iter_dir}")
    config = read_json(iter_dir / "run_config.json") if (iter_dir / "run_config.json").is_file() \
        else {}

    per_eval = {}
    for eval_dir in sorted(iter_dir.glob("eval-*")):
        configs = {}
        for config_dir in sorted(p for p in eval_dir.iterdir() if p.is_dir() and p.name != "fixture"):
            data = collect(config_dir)
            if data:
                configs[config_dir.name] = data
        if configs:
            per_eval[eval_dir.name.removeprefix("eval-")] = configs
    if not per_eval:
        die(f"no graded runs under {iter_dir}; run grade.py first")

    stats = load_stats_module()
    names = sorted({c for configs in per_eval.values() for c in configs})
    primary = PRIMARY if PRIMARY in names else next((n for n in names if n not in BASELINES), names[0])
    baseline = next((n for n in BASELINES if n in names and n != primary),
                    next((n for n in names if n != primary), None))

    summary = {}
    for name in names:
        rows = [configs[name] for configs in per_eval.values() if name in configs]
        tot_block = _suite_bucket_summary(rows, stats)
        itt_rows = [r["itt"] for r in rows if "itt" in r]
        itt_block = _suite_bucket_summary(itt_rows, stats)
        count_keys = ("requested_runs", "completed_runs", "itt_completed_runs",
                      "errored_runs", "timed_out_runs", "untreated_runs",
                      "graded_untreated_runs", "contaminated_runs",
                      "missing_grading_runs", "invalid_grading_runs",
                      "missing_token_runs", "retry_runs", "retry_attempts",
                      "retry_error_attempts")
        counts_sum = {key: sum(r.get("counts", {}).get(key, 0) for r in rows) for key in count_keys}
        stop_keys = getattr(stats, "STOP_REASONS", ("completed", "timeout", "context_limit", "turn_limit", "agent_error", "contaminated"))
        stop_sum = {key: sum(r.get("stop_reasons", {}).get(key, 0) for r in rows) for key in stop_keys}
        tot_block["not_treated_runs"] = counts_sum["untreated_runs"]
        itt_block["not_treated_runs"] = counts_sum["untreated_runs"]
        tot_block["itt"] = itt_block
        tot_block["counts"] = counts_sum
        tot_block["stop_reasons"] = stop_sum
        summary[name] = tot_block

    if baseline:
        paired_tot = [(configs[primary], configs[baseline]) for configs in per_eval.values()
                      if primary in configs and baseline in configs and
                      configs[primary]["pass_rate"] is not None and
                      configs[baseline]["pass_rate"] is not None]
        summary["delta"] = _compute_paired_delta(paired_tot, stats)
        summary["delta_evals"] = len(paired_tot)

        paired_itt = [(configs[primary]["itt"], configs[baseline]["itt"]) for configs in per_eval.values()
                      if primary in configs and baseline in configs and
                      configs[primary]["itt"]["pass_rate"] is not None and
                      configs[baseline]["itt"]["pass_rate"] is not None]
        summary["delta_itt"] = _compute_paired_delta(paired_itt, stats)

    patterns = {"pass_both": [], "fail_both": [], "primary_only": [], "baseline_only": []}
    if baseline:
        for eval_name, configs in per_eval.items():
            if primary not in configs or baseline not in configs:
                continue
            p, b = configs[primary]["_majority"], configs[baseline]["_majority"]
            for assertion_id in p.keys() & b.keys():
                key = {(True, True): "pass_both", (False, False): "fail_both",
                       (True, False): "primary_only", (False, True): "baseline_only"}[
                           (p[assertion_id], b[assertion_id])]
                text = configs[primary].get("_assertions", {}).get(assertion_id, {}).get(
                    "text", assertion_id)
                patterns[key].append(f"{eval_name}: {text}")
        for value in patterns.values():
            value.sort()

    iteration = iter_dir.name.removeprefix("iteration-")
    benchmark = {
        "metadata": {"skill_name": config.get("skill_name"),
                     "iteration": int(iteration) if iteration.isdigit() else iteration,
                     "agent": config.get("agent"), "model": config.get("model"),
                     "primary": primary, "baseline": baseline, "timestamp": utc_now()},
        "evals": [{"name": eval_name,
                   **{c: {k: v for k, v in d.items()
                          if k not in ("_majority", "_assertions")}
                       | {"assertions": d.get("_assertions", {})}
                      for c, d in configs.items()}}
                  for eval_name, configs in per_eval.items()],
        "run_summary": summary,
        "assertion_patterns": patterns,
    }
    write_json(iter_dir / "benchmark.json", benchmark)
    (iter_dir / "benchmark.md").write_text(render(benchmark, names), encoding="utf-8")
    print(render(benchmark, names))
    return 0


def fmt(value, digits=2):
    if value is None:
        return "-"
    return f"{value:.{digits}f}" if isinstance(value, float) else str(value)


def fmt_ci(ci: list[float] | None) -> str:
    if not ci or len(ci) != 2:
        return "-"
    return f"[{ci[0]:.3f}, {ci[1]:.3f}]"


def render(bench: dict, names: list[str]) -> str:
    meta = bench["metadata"]
    rs = bench["run_summary"]
    lines = [f"# Benchmark: {meta['skill_name']} iteration {meta['iteration']}", "",
             f"Agent `{meta['agent']}`, model `{meta['model'] or 'default'}`; "
             f"primary `{meta['primary']}`, baseline `{meta['baseline'] or '-'}`.", "",
             "| eval | " + " | ".join(f"{n} pass / s / tokens (not_treated)" for n in names) + " |",
             "|---|" + "---|" * len(names)]
    for row in bench["evals"]:
        cells = []
        for n in names:
            d = row.get(n)
            cells.append("-" if d is None else
                         f"{fmt(d['pass_rate'])} / {fmt(d['time_seconds'], 1)} / {fmt(d['tokens'])} (nt={d.get('not_treated_runs', 0)})")
        lines.append(f"| {row['name']} | " + " | ".join(cells) + " |")
    has_delta = "delta" in rs
    lines += ["", "### TOT Summary (excluding `not_treated`)", "",
              "| metric | " + " | ".join(names) + (" | delta |" if has_delta else " |"),
              "|---|" + "---|" * (len(names) + int(has_delta))]
    for metric in ("pass_rate", "strict_pass_rate", "pass_pow_k", "time_seconds",
                   "model_duration_ms", "tokens", "effective_cost_tokens"):
        cells = [f"{fmt(rs[n][metric]['mean'])} ± {fmt(rs[n][metric]['stddev'])}" for n in names]
        if has_delta:
            cells.append(fmt(rs["delta"].get(metric)))
        lines.append(f"| {metric} | " + " | ".join(cells) + " |")
    lines.append(
        "| pass@1 Wilson 95% CI | " + " | ".join(fmt_ci(rs[n].get("pass_at_1_wilson_95")) for n in names)
        + (" | - |" if has_delta else " |")
    )
    lines.append(
        "| pass^k Wilson 95% CI | " + " | ".join(fmt_ci(rs[n].get("pass_pow_k_wilson_95")) for n in names)
        + (" | - |" if has_delta else " |")
    )
    lines.append(
        "| not_treated_runs | " + " | ".join(str(rs[n].get("not_treated_runs", 0)) for n in names)
        + (" | - |" if has_delta else " |")
    )
    def _fmt_stops(sr: dict | None) -> str:
        if not sr:
            return "-"
        non_zero = [f"{k}={v}" for k, v in sr.items() if v]
        return ", ".join(non_zero) if non_zero else "none"
    lines.append(
        "| stop_reasons | " + " | ".join(_fmt_stops(rs[n].get("stop_reasons")) for n in names)
        + (" | - |" if has_delta else " |")
    )

    lines += ["", "### ITT Summary (all valid runs, including `not_treated`)", "",
              "| metric | " + " | ".join(names) + (" | delta_itt |" if "delta_itt" in rs else " |"),
              "|---|" + "---|" * (len(names) + int("delta_itt" in rs))]
    for metric in ("pass_rate", "strict_pass_rate", "pass_pow_k", "effective_cost_tokens", "model_duration_ms"):
        cells = [f"{fmt(rs[n]['itt'][metric]['mean'])} ± {fmt(rs[n]['itt'][metric]['stddev'])}" for n in names]
        if "delta_itt" in rs:
            cells.append(fmt(rs["delta_itt"].get(metric)))
        lines.append(f"| {metric} | " + " | ".join(cells) + " |")

    if has_delta:
        d = rs["delta"]
        lines += [
            "",
            f"- **Paired stats (TOT, n={d.get('paired_evals', 0)})**: "
            f"Exact McNemar p=`{fmt(d.get('exact_mcnemar_p'), 4)}` (b={d.get('mcnemar_b')}, c={d.get('mcnemar_c')}), "
            f"BCa 95% CI Δpass_rate=`{fmt_ci(d.get('pass_rate_bootstrap_bca_95'))}`, "
            f"Pareto=`{d.get('pareto_dominance') or '-'}`",
        ]
        if d.get("responsive_summary"):
            rsum = d["responsive_summary"]
            lines.append(
                f"- **Responsive evals (floor/ceiling dilution check)**: "
                f"`{rsum['responsive_count']}/{rsum['total_paired']}` responsive "
                f"(floor_tied={rsum['floor_tied_count']}, ceiling_tied={rsum['ceiling_tied_count']}), "
                f"pooled Δstrict=`{fmt(rsum.get('pooled_delta'), 4)}`, "
                f"responsive-only Δstrict=`{fmt(rsum.get('responsive_delta'), 4)}`"
            )
        if d.get("wilcoxon_note"):
            lines.append(f"- **Note**: {d['wilcoxon_note']}")

    lines.append("")
    for key, label in (("primary_only", "Pass only with the skill (value added)"),
                       ("baseline_only", "Pass only in the baseline (regressions)"),
                       ("fail_both", "Fail in both (broken assertion or too hard)"),
                       ("pass_both", "Pass in both (non-discriminating; replace)")):
        items = bench["assertion_patterns"][key]
        if items:
            lines += [f"**{label}**", ""] + [f"- {i}" for i in items] + [""]
    return "\n".join(lines)


if __name__ == "__main__":
    sys.exit(main())
