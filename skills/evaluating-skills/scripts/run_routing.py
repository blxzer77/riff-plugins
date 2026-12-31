#!/usr/bin/env python3
"""Measure routing across a suite: install every skill at once and record which
skills the agent loads for each skill's trigger queries.

run_triggers.py installs one skill, so it shows whether a description is found but
not whether a neighboring skill takes the query instead. This script installs every
skill under --suite together, runs each skill's trigger queries (with their
fixtures), and reports per query which skills were loaded, per-skill Precision /
Recall / F1 with Wilson 95% CIs, Macro-F1, negative false-trigger and cross-skill
contamination rates, token/latency breakdowns, and an un-truncated Markdown
confusion matrix.

Example:
    run_routing.py --suite skills --agent antigravity --set validation --runs 1
    run_routing.py --suite skills --agent antigravity --skills writing-tests,reviewing-code
"""

from __future__ import annotations

import argparse
import shutil
import statistics
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

if __name__ == "__main__":
    sys.dont_write_bytecode = True

from agents import add_agent_args, adapter_from_args, execute  # noqa: E402
from common import (HarnessError, die, evals_dir, load_stats_module,  # noqa: E402
                    read_frontmatter, read_json, write_json)
from sandbox import DEFAULT_ROOT, resolve_confinement, sandbox  # noqa: E402

NONE = "(none)"


def _mean_opt(values: list[int | float | None], digits: int = 2) -> float | int | None:
    clean = [v for v in values if v is not None]
    if not clean:
        return None
    avg = statistics.fmean(clean)
    return round(avg) if digits == 0 else round(avg, digits)


def route_once(query, skills, adapter, model, timeout, root, fixture, confinement: str = "none"):
    """One run with every skill installed: (skills loaded, failed, process, result)."""
    with sandbox(root, fixture) as workdir:
        extra = adapter.install_suite(skills, workdir)
        argv, stdin_text = adapter.command(query, workdir, model, extra)
        proc = execute(argv, stdin_text, workdir, timeout, adapter.run_env(workdir),
                       confinement=confinement)
        result = adapter.parse(proc.stdout, workdir)
        adapter.uninstall(workdir)
    loaded = set(result.invoked_skill if adapter.native_invocation else result.read_skill)
    failed = not loaded and not proc.stopped_early and not result.asked_user and (
        proc.timed_out or proc.exit_code != 0 or result.error is not None)
    return loaded, failed, proc, result


def route(query, skills, adapter, model, timeout, root, fixture, retries, backoff,
          confinement: str = "none"):
    for attempt in range(max(0, retries) + 1):
        if attempt:
            time.sleep(backoff * attempt)
        loaded, failed, proc, result = route_once(query, skills, adapter, model, timeout,
                                                  root, fixture, confinement)
        if not failed or proc.timed_out:
            break
    return loaded, failed, proc, result, attempt


def load_queries(
    skill_dirs: list[Path],
    names: dict[Path, str],
    wanted_set: str,
    wanted_skills: set[str] | None = None,
) -> list[dict]:
    queries = []
    for skill_dir in skill_dirs:
        owner = names[skill_dir]
        if wanted_skills is not None and owner not in wanted_skills:
            continue
        eval_root = evals_dir(skill_dir)
        path = eval_root / "trigger-queries.json"
        if not path.is_file():
            print(f"warning: {owner} has no {path}; its queries are skipped",
                  file=sys.stderr)
            continue
        for q in read_json(path):
            if wanted_set != "all" and q.get("set") != wanted_set:
                continue
            fixture = None
            if q.get("fixture") is not None:
                fixture = (eval_root / q["fixture"]).resolve()
                if eval_root.resolve() not in fixture.parents or not fixture.is_dir():
                    die(f"{owner}: query fixture must be a directory inside "
                        f"the eval directory: {q['fixture']!r}")
            queries.append({"owner": owner, "query": q["query"],
                            "should_trigger": bool(q["should_trigger"]), "set": q.get("set"),
                            "fixture": fixture})
    return queries


def matrix_markdown(rows: list[str], columns: list[str], cells: dict) -> str:
    """Render an un-truncated Markdown confusion matrix."""
    header = "| owner \\ loaded | " + " | ".join(columns) + " |"
    sep = "|---|" + "---:|" * len(columns)
    lines = [header, sep]
    for row in rows:
        vals = " | ".join(str(cells.get((row, c), 0)) for c in columns)
        lines.append(f"| `{row}` | {vals} |")
    return "\n".join(lines)


def matrix_text(rows: list[str], columns: list[str], cells: dict) -> str:
    """Render clean un-truncated confusion matrix (alias of Markdown table)."""
    return matrix_markdown(rows, columns, cells)


def _fmt_opt(val, digits: int = 4) -> str:
    if val is None:
        return "-"
    if isinstance(val, float):
        return f"{val:.{digits}f}"
    return str(val)


def _fmt_ci(ci: list[float] | None) -> str:
    if not ci or len(ci) != 2:
        return "-"
    return f"[{ci[0]:.3f}, {ci[1]:.3f}]"


def render_routing_markdown(report: dict, cells: dict) -> str:
    s = report["summary"]
    owners = report["skills"]
    evaluated_owners = sorted(report["per_skill"].keys())
    lines = [
        f"# Suite Routing Report ({report['set']})",
        "",
        f"- **Agent / Model**: `{report['agent']}` / `{report.get('model') or 'default'}`",
        f"- **Skills installed**: {len(owners)} | **Evaluated owners**: {len(evaluated_owners)} | **Runs/query**: {report['runs_per_query']}",
        f"- **Owner Recall**: `{_fmt_opt(s.get('owner_recall'))}` (95% Wilson {_fmt_ci(s.get('owner_recall_wilson_95'))}) "
        f"({s['owner_loaded_runs']}/{s['positive_runs']})",
        f"- **Macro Precision / Recall / F1**: `{_fmt_opt(s.get('macro_precision'))}` / "
        f"`{_fmt_opt(s.get('macro_recall'))}` / `{_fmt_opt(s.get('macro_f1'))}`",
        f"- **Positive-Only Macro Precision / F1** (excl. neighbor-negative cross-loads): "
        f"`{_fmt_opt(s.get('positive_only_macro_precision'))}` / `{_fmt_opt(s.get('positive_only_macro_f1'))}`",
        f"- **Negative False-Trigger Rate (owner)**: `{_fmt_opt(s.get('negative_false_trigger_rate'))}` "
        f"(95% Wilson {_fmt_ci(s.get('negative_false_trigger_wilson_95'))}) "
        f"({s['negative_owner_loaded_runs']}/{s['negative_runs']})",
        f"- **Negative Any-Skill Trigger Rate**: `{_fmt_opt(s.get('negative_any_skill_rate'))}` "
        f"({s['negative_any_skill_loaded_runs']}/{s['negative_runs']})",
        f"- **Cross-Skill Contamination Rate**: `{_fmt_opt(s.get('cross_skill_contamination_rate'))}` "
        f"({s['cross_skill_contamination_runs']}/{s['positive_runs']} runs; extra loads={s['taken_by_another_runs']})",
        f"- **Efficiency (mean/run)**: context_input=`{_fmt_opt(s.get('mean_context_input_tokens'), 0)}`, "
        f"effective_cost=`{_fmt_opt(s.get('mean_effective_cost_tokens'), 2)}`, "
        f"wall=`{_fmt_opt(s.get('mean_wall_ms'), 0)}ms`, model=`{_fmt_opt(s.get('mean_model_duration_ms'), 0)}ms`",
        "",
        "## Per-Skill Metrics",
        "",
        "| Skill | Pos | TP | FP | Precision (95% CI) | Recall (95% CI) | F1 | Pos-Only Prec | Pos-Only F1 | Neg-FP Rate | Contam Rate |",
        "|---|---:|---:|---:|---|---|---:|---:|---:|---:|---:|",
    ]
    for skill in evaluated_owners:
        ps = report["per_skill"][skill]
        lines.append(
            f"| `{skill}` | {ps['positive_runs']} | {ps['tp']} | {ps['fp']} | "
            f"{_fmt_opt(ps['precision'])} {_fmt_ci(ps.get('precision_wilson_95'))} | "
            f"{_fmt_opt(ps['recall'])} {_fmt_ci(ps.get('recall_wilson_95'))} | "
            f"{_fmt_opt(ps['f1'])} | {_fmt_opt(ps.get('positive_only_precision'))} | "
            f"{_fmt_opt(ps.get('positive_only_f1'))} | {_fmt_opt(ps.get('negative_false_trigger_rate'))} | "
            f"{_fmt_opt(ps.get('cross_skill_contamination_rate'))} |"
        )
    lines += [
        "",
        "## Positive-Query Confusion Matrix (owner \\ loaded)",
        "",
        matrix_markdown(evaluated_owners or owners, owners + [NONE], cells),
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--suite", required=True, type=Path,
                        help="directory whose subdirectories are the skills to install together")
    parser.add_argument("--set", choices=["train", "validation", "all"], default="validation")
    parser.add_argument("--skills",
                        help="comma-separated subset of skill names whose queries to run "
                             "(all skills in --suite are still installed together)")
    parser.add_argument("--runs", type=int, default=1, help="runs per query")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=300, help="seconds per run")
    parser.add_argument("--retries", type=int, default=2,
                        help="re-run a run that ended in an agent error (rate limit, API failure)")
    parser.add_argument("--retry-backoff", type=float, default=30,
                        help="seconds to wait before a retry, multiplied by the attempt number")
    parser.add_argument("--workspace", type=Path, help="default: .workspace/_suite")
    parser.add_argument("--sandbox-root", type=Path, default=DEFAULT_ROOT)
    parser.add_argument("--confinement", choices=["none", "auto", "unshare"], default="none",
                        help="OS namespace confinement (`unshare` masks /root, /tmp, /home)")
    parser.add_argument("--dry-run", action="store_true", help="print the plan and exit")
    add_agent_args(parser)
    args = parser.parse_args()

    skill_dirs = sorted(p.resolve() for p in args.suite.iterdir() if (p / "SKILL.md").is_file())
    if len(skill_dirs) < 2:
        die(f"need at least two skills under {args.suite}")
    try:
        names = {d: read_frontmatter(d).get("name") or d.name for d in skill_dirs}
        adapter = adapter_from_args(args)
        active_confinement = resolve_confinement(args.confinement) if not args.dry_run else args.confinement
    except HarnessError as exc:
        die(str(exc))
    duplicates = sorted(n for n, k in Counter(names.values()).items() if k > 1)
    if duplicates:
        die(f"several skills share the name {', '.join(duplicates)}; names must be unique")

    wanted_skills: set[str] | None = None
    if args.skills:
        wanted_skills = {s.strip() for s in args.skills.split(",") if s.strip()}
        known = set(names.values())
        unknown = sorted(wanted_skills - known)
        if unknown:
            die(f"unknown skill(s) in --skills: {', '.join(unknown)}")

    queries = load_queries(skill_dirs, names, args.set, wanted_skills)
    if not queries:
        die(f"no trigger queries in set '{args.set}'")
    if args.dry_run:
        print(f"{len(skill_dirs)} skills installed together: {', '.join(names.values())}")
        if wanted_skills:
            print(f"filtered query owners: {', '.join(sorted(wanted_skills))}")
        print(f"{len(queries)} queries x {args.runs} runs = {len(queries) * args.runs} agent runs, "
              f"set={args.set}, agent={adapter.name}")
        return 0

    per_query = [{
        "loaded": Counter(),
        "run_loaded_sets": [],
        "runs": 0,
        "errors": 0,
        "wall_ms": [],
        "model_duration_ms": [],
        "context_input_tokens": [],
        "effective_cost_tokens": [],
        "uncached_input_tokens": [],
        "cache_read_tokens": [],
        "cache_write_tokens": [],
        "output_tokens": [],
        "thinking_tokens": [],
        "total_tokens": [],
    } for _ in queries]
    infra_errors = retried_runs = 0
    with tempfile.TemporaryDirectory(prefix="riff-routing-skills-") as tmp:
        installed = []
        for skill_dir in skill_dirs:
            copy = Path(tmp) / skill_dir.name
            shutil.copytree(skill_dir, copy, ignore=shutil.ignore_patterns("evals", "__pycache__"))
            installed.append(copy)
        with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
            futures = {pool.submit(route, q["query"], installed, adapter, args.model, args.timeout,
                                   args.sandbox_root, q["fixture"], args.retries,
                                   args.retry_backoff, active_confinement): i
                       for i, q in enumerate(queries) for _ in range(args.runs)}
            for done, future in enumerate(as_completed(futures), 1):
                i = futures[future]
                try:
                    loaded, failed, proc, result, retries = future.result()
                except HarnessError as exc:
                    infra_errors += 1
                    print(f"error: {exc}", file=sys.stderr)
                    continue
                retried_runs += int(retries > 0)
                if failed:
                    infra_errors += 1
                    per_query[i]["errors"] += 1
                    detail = result.error or proc.stderr.strip()[-200:]
                    print(f"error: {queries[i]['owner']} query: exit={proc.exit_code} "
                          f"timed_out={proc.timed_out}: {detail[:200]}", file=sys.stderr)
                    continue
                pq = per_query[i]
                pq["runs"] += 1
                pq["loaded"].update(loaded or {NONE})
                pq["run_loaded_sets"].append(set(loaded))
                pq["wall_ms"].append(proc.duration_ms)
                pq["model_duration_ms"].append(result.model_duration_ms)
                pq["context_input_tokens"].append(result.context_input_tokens)
                pq["effective_cost_tokens"].append(result.effective_cost_tokens)
                pq["uncached_input_tokens"].append(result.uncached_input_tokens)
                pq["cache_read_tokens"].append(result.cache_read_tokens)
                pq["cache_write_tokens"].append(result.cache_write_tokens)
                pq["output_tokens"].append(result.output_tokens)
                pq["thinking_tokens"].append(result.thinking_tokens)
                pq["total_tokens"].append(result.tokens)
                if done % 10 == 0:
                    print(f"{done}/{len(futures)} runs done", file=sys.stderr)

    stats = load_stats_module()
    results, cells = [], Counter()
    for q, pq in zip(queries, per_query):
        loaded = dict(sorted(pq["loaded"].items()))
        entry = {
            "owner": q["owner"], "query": q["query"],
            "should_trigger": q["should_trigger"], "set": q["set"],
            "runs": pq["runs"], "errors": pq["errors"], "loaded": loaded,
            "wall_ms": _mean_opt(pq["wall_ms"], 0),
            "model_duration_ms": _mean_opt(pq["model_duration_ms"], 0),
            "context_input_tokens": _mean_opt(pq["context_input_tokens"], 0),
            "effective_cost_tokens": _mean_opt(pq["effective_cost_tokens"], 2),
        }
        for extra_k in ("uncached_input_tokens", "cache_read_tokens", "cache_write_tokens",
                        "output_tokens", "thinking_tokens", "total_tokens"):
            val = _mean_opt(pq[extra_k], 0)
            if val is not None:
                entry[extra_k] = val
        results.append(entry)
        if q["should_trigger"]:
            for skill, n in loaded.items():
                cells[(q["owner"], skill)] += n

    owners = sorted(set(names.values()))
    evaluated_owners = sorted(wanted_skills) if wanted_skills else owners

    # Compute full per-skill Precision, Recall, F1, Wilson 95% CI, negative false-trigger & contamination.
    per_skill: dict[str, dict] = {}
    for skill in evaluated_owners:
        pos_runs = tp = stolen_runs = neg_runs = neg_owner_fp = neg_any_fp = cross_fp = pos_only_cross_fp = 0
        for q, pq in zip(queries, per_query):
            if pq["runs"] == 0:
                continue
            for run_set in pq["run_loaded_sets"]:
                if q["owner"] == skill and q["should_trigger"]:
                    pos_runs += 1
                    if skill in run_set:
                        tp += 1
                    if any(s != skill for s in run_set):
                        stolen_runs += 1
                elif q["owner"] == skill and not q["should_trigger"]:
                    neg_runs += 1
                    if skill in run_set:
                        neg_owner_fp += 1
                    if run_set:
                        neg_any_fp += 1
                else:
                    # Query owned by another skill: loading `skill` is a cross-skill FP onto `skill`.
                    if skill in run_set:
                        cross_fp += 1
                        if q["should_trigger"]:
                            pos_only_cross_fp += 1
        fn = pos_runs - tp
        fp = neg_owner_fp + cross_fp
        prec = round(tp / (tp + fp), 4) if (tp + fp) > 0 else None
        rec = round(tp / pos_runs, 4) if pos_runs > 0 else None
        if prec is not None and rec is not None:
            f1 = round((2 * prec * rec / (prec + rec)), 4) if (prec + rec) > 0 else 0.0
        else:
            f1 = None
        pos_only_fp = neg_owner_fp + pos_only_cross_fp
        pos_only_prec = round(tp / (tp + pos_only_fp), 4) if (tp + pos_only_fp) > 0 else None
        if pos_only_prec is not None and rec is not None:
            pos_only_f1 = (
                round((2 * pos_only_prec * rec / (pos_only_prec + rec)), 4)
                if (pos_only_prec + rec) > 0
                else 0.0
            )
        else:
            pos_only_f1 = None
        per_skill[skill] = {
            "positive_runs": pos_runs,
            "tp": tp,
            "fn": fn,
            "fp": fp,
            "cross_skill_fp": cross_fp,
            "positive_only_cross_skill_fp": pos_only_cross_fp,
            "negative_runs": neg_runs,
            "negative_owner_fp": neg_owner_fp,
            "negative_any_fp": neg_any_fp,
            "precision": prec,
            "precision_wilson_95": [round(x, 4) for x in stats.wilson_ci(tp, tp + fp)] if (tp + fp) > 0 else None,
            "positive_only_precision": pos_only_prec,
            "recall": rec,
            "recall_wilson_95": [round(x, 4) for x in stats.wilson_ci(tp, pos_runs)] if pos_runs > 0 else None,
            "f1": f1,
            "positive_only_f1": pos_only_f1,
            "negative_false_trigger_rate": round(neg_owner_fp / neg_runs, 4) if neg_runs > 0 else None,
            "negative_false_trigger_wilson_95": [round(x, 4) for x in stats.wilson_ci(neg_owner_fp, neg_runs)] if neg_runs > 0 else None,
            "negative_any_skill_rate": round(neg_any_fp / neg_runs, 4) if neg_runs > 0 else None,
            "cross_skill_contamination_runs": stolen_runs,
            "cross_skill_contamination_rate": round(stolen_runs / pos_runs, 4) if pos_runs > 0 else None,
        }

    positives = [r for r in results if r["should_trigger"] and r["runs"]]
    negatives = [r for r in results if not r["should_trigger"] and r["runs"]]
    owner_loaded_runs = sum(r["loaded"].get(r["owner"], 0) for r in positives)
    positive_runs = sum(r["runs"] for r in positives)
    taken_by_another_runs = sum(
        sum(n for s, n in r["loaded"].items() if s not in (r["owner"], NONE)) for r in positives)
    negative_owner_loaded_runs = sum(r["loaded"].get(r["owner"], 0) for r in negatives)
    negative_runs = sum(r["runs"] for r in negatives)

    # Decision-level contamination & negative-any-skill counts (per run, not inflated by multi-loads)
    cross_skill_contam_runs = sum(
        1 for q, pq in zip(queries, per_query) if q["should_trigger"]
        for run_set in pq["run_loaded_sets"] if any(s != q["owner"] for s in run_set)
    )
    negative_any_skill_runs = sum(
        1 for q, pq in zip(queries, per_query) if not q["should_trigger"]
        for run_set in pq["run_loaded_sets"] if run_set
    )

    prec_vals = [ps["precision"] for ps in per_skill.values() if ps["precision"] is not None]
    rec_vals = [ps["recall"] for ps in per_skill.values() if ps["recall"] is not None]
    f1_vals = [ps["f1"] for ps in per_skill.values() if ps["f1"] is not None]
    pos_only_prec_vals = [
        ps["positive_only_precision"] for ps in per_skill.values()
        if ps["positive_only_precision"] is not None
    ]
    pos_only_f1_vals = [
        ps["positive_only_f1"] for ps in per_skill.values()
        if ps["positive_only_f1"] is not None
    ]

    all_wall = [v for pq in per_query for v in pq["wall_ms"]]
    all_model_ms = [v for pq in per_query for v in pq["model_duration_ms"]]
    all_ctx = [v for pq in per_query for v in pq["context_input_tokens"]]
    all_eff = [v for pq in per_query for v in pq["effective_cost_tokens"]]

    summary = {
        "queries": len(results),
        "infra_errors": infra_errors,
        "retried_runs": retried_runs,
        "owner_loaded_runs": owner_loaded_runs,
        "positive_runs": positive_runs,
        "taken_by_another_runs": taken_by_another_runs,
        "negative_owner_loaded_runs": negative_owner_loaded_runs,
        "negative_runs": negative_runs,
        "owner_recall": round(owner_loaded_runs / positive_runs, 4) if positive_runs else None,
        "owner_recall_wilson_95": [round(x, 4) for x in stats.wilson_ci(owner_loaded_runs, positive_runs)] if positive_runs else None,
        "macro_precision": round(statistics.fmean(prec_vals), 4) if prec_vals else None,
        "macro_recall": round(statistics.fmean(rec_vals), 4) if rec_vals else None,
        "macro_f1": round(statistics.fmean(f1_vals), 4) if f1_vals else None,
        "positive_only_macro_precision": round(statistics.fmean(pos_only_prec_vals), 4) if pos_only_prec_vals else None,
        "positive_only_macro_f1": round(statistics.fmean(pos_only_f1_vals), 4) if pos_only_f1_vals else None,
        "negative_false_trigger_rate": round(negative_owner_loaded_runs / negative_runs, 4) if negative_runs else None,
        "negative_false_trigger_wilson_95": [round(x, 4) for x in stats.wilson_ci(negative_owner_loaded_runs, negative_runs)] if negative_runs else None,
        "negative_any_skill_loaded_runs": negative_any_skill_runs,
        "negative_any_skill_rate": round(negative_any_skill_runs / negative_runs, 4) if negative_runs else None,
        "negative_any_skill_wilson_95": [round(x, 4) for x in stats.wilson_ci(negative_any_skill_runs, negative_runs)] if negative_runs else None,
        "cross_skill_contamination_runs": cross_skill_contam_runs,
        "cross_skill_contamination_rate": round(cross_skill_contam_runs / positive_runs, 4) if positive_runs else None,
        "cross_skill_contamination_wilson_95": [round(x, 4) for x in stats.wilson_ci(cross_skill_contam_runs, positive_runs)] if positive_runs else None,
        "mean_wall_ms": _mean_opt(all_wall, 0),
        "mean_model_duration_ms": _mean_opt(all_model_ms, 0),
        "mean_context_input_tokens": _mean_opt(all_ctx, 0),
        "mean_effective_cost_tokens": _mean_opt(all_eff, 2),
    }

    confusion_matrix = {
        row: {col: cells.get((row, col), 0) for col in owners + [NONE] if cells.get((row, col), 0) > 0}
        for row in evaluated_owners
    }
    report = {
        "skills": owners,
        "evaluated_skills": evaluated_owners,
        "agent": adapter.name,
        "model": args.model,
        "set": args.set,
        "runs_per_query": args.runs,
        "results": results,
        "per_skill": per_skill,
        "matrix": {f"{o} -> {s}": n for (o, s), n in sorted(cells.items())},
        "confusion_matrix": confusion_matrix,
        "summary": summary,
    }
    workspace = (args.workspace or Path(".workspace") / "_suite").resolve()
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    out = workspace / "routing" / f"{stamp}-{args.set}.json"
    out_md = workspace / "routing" / f"{stamp}-{args.set}.md"
    write_json(out, report)
    md_text = render_routing_markdown(report, cells)
    out_md.write_text(md_text, encoding="utf-8")

    print("Positive queries: runs in which each skill was loaded")
    print(matrix_markdown(evaluated_owners, owners + [NONE], cells))
    print(f"\nowner loaded in {summary['owner_loaded_runs']}/{summary['positive_runs']} positive runs "
          f"(macro-F1={_fmt_opt(summary['macro_f1'])}); "
          f"another skill loaded {summary['taken_by_another_runs']} times "
          f"(contamination={summary['cross_skill_contamination_runs']}/{summary['positive_runs']}); "
          f"owner loaded in {summary['negative_owner_loaded_runs']}/{summary['negative_runs']} "
          f"negative runs (any skill={summary['negative_any_skill_loaded_runs']}/{summary['negative_runs']})")
    for r in results:
        others = {s: n for s, n in r["loaded"].items() if s not in (r["owner"], NONE)}
        if r["should_trigger"] and others or not r["should_trigger"] and r["loaded"].get(r["owner"]):
            print(f"  {r['owner']:24} {'+' if r['should_trigger'] else '-'} {r['loaded']}  "
                  f"{r['query'][:70]}")
    print(f"results: {out}\nmarkdown: {out_md}")
    return 2 if infra_errors else 0


if __name__ == "__main__":
    sys.exit(main())
