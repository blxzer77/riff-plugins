#!/usr/bin/env python3
"""Measure how often a skill's description makes the agent load the skill.

Each query runs `--runs` times in a fresh sandbox where only this skill is
installed. The sandbox is empty unless the query names a `fixture` directory under
the repository's `evals/<skill-name>/` directory; use one when the request only
makes sense with something to act on, such as a staged change to review. A run
counts as triggered when the agent loads the skill (see references/agents.md).
Streaming adapters stop as soon as that is known.

Example:
    run_triggers.py --skill skills/writing-tests --agent pi --set train
    run_triggers.py --skill skills/writing-tests --agent pi --set validation \\
                    --description-file candidate.txt
"""

from __future__ import annotations

import argparse
import shutil
import statistics
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

if __name__ == "__main__":
    sys.dont_write_bytecode = True

from agents import add_agent_args, adapter_from_args, execute  # noqa: E402
from common import (HarnessError, die, evals_dir, load_stats_module, read_frontmatter,  # noqa: E402
                    read_json, replace_description, write_json)
from sandbox import DEFAULT_ROOT, resolve_confinement, sandbox

# The spec allows 1024 characters, but some clients cut descriptions in their skill
# list at about this length.
SHORT_DESCRIPTION = 300


def _mean_opt(values: list[int | float | None], digits: int = 2) -> float | int | None:
    clean = [v for v in values if v is not None]
    if not clean:
        return None
    avg = statistics.fmean(clean)
    return round(avg) if digits == 0 else round(avg, digits)


def run_query(query: str, skill_dir: Path, name: str, adapter, model, timeout, root,
              fixture: Path | None = None, retries: int = 0, backoff: float = 0,
              confinement: str = "none"):
    """One routing decision. A run that ends in an agent error (rate limit, dropped
    connection) before deciding is retried with backoff; timeouts are not retried,
    because a query that runs too long would only run too long again."""
    for attempt in range(max(0, retries) + 1):
        if attempt:
            time.sleep(backoff * attempt)
        triggered, failed, proc, result = _run_once(query, skill_dir, name, adapter, model,
                                                    timeout, root, fixture, confinement)
        if not failed or proc.timed_out:
            break
    return triggered, failed, proc, result, attempt


def _run_once(query, skill_dir, name, adapter, model, timeout, root, fixture,
              confinement: str = "none"):
    with sandbox(root, fixture) as workdir:
        extra = adapter.install(skill_dir, workdir)
        argv, stdin_text = adapter.command(query, workdir, model, extra)

        def stop_when_known(line: str) -> bool:
            return name in adapter.detect_line(line)

        proc = execute(argv, stdin_text, workdir, timeout, adapter.run_env(workdir),
                       on_line=stop_when_known if adapter.streams_events else None,
                       confinement=confinement)
        result = adapter.parse(proc.stdout, workdir)
        adapter.uninstall(workdir)
    # Routing is judged by the agent's own skill-invocation signal when it has one.
    # In an empty sandbox the installed skill is the only file in sight, so agents
    # open it while exploring; counting that read would score every query as a hit.
    loaded = result.invoked_skill if adapter.native_invocation else result.read_skill
    triggered = name in loaded
    # A run that errored before the agent decided anything is no evidence either way.
    # A run that ended because the agent asked the user a question did decide: it
    # chose to ask without loading the skill, so it counts as a run, not an error.
    failed = not triggered and not proc.stopped_early and not result.asked_user and (
        proc.timed_out or proc.exit_code != 0 or result.error is not None)
    return triggered, failed, proc, result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--skill", required=True, type=Path, help="skill directory")
    parser.add_argument("--queries", type=Path,
                        help="default: evals/<skill-name>/trigger-queries.json")
    parser.add_argument("--set", choices=["train", "validation", "all"], default="train")
    parser.add_argument("--description-file", type=Path,
                        help="test this description instead of the one in SKILL.md")
    parser.add_argument("--runs", type=int, default=3, help="runs per query")
    parser.add_argument("--threshold", type=float, default=0.5)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=180, help="seconds per run")
    parser.add_argument("--retries", type=int, default=2,
                        help="re-run a run that ended in an agent error (rate limit, API failure)")
    parser.add_argument("--retry-backoff", type=float, default=30,
                        help="seconds to wait before a retry, multiplied by the attempt number")
    parser.add_argument("--workspace", type=Path, help="default: .workspace/<skill-name>")
    parser.add_argument("--sandbox-root", type=Path, default=DEFAULT_ROOT)
    parser.add_argument("--confinement", choices=["none", "auto", "unshare"], default="none",
                        help="OS namespace confinement (`unshare` masks /root, /tmp, /home)")
    parser.add_argument("--dry-run", action="store_true", help="print the plan and exit")
    add_agent_args(parser)
    args = parser.parse_args()

    skill_dir = args.skill.resolve()
    try:
        meta = read_frontmatter(skill_dir)
        adapter = adapter_from_args(args)
        active_confinement = resolve_confinement(args.confinement) if not args.dry_run else args.confinement
    except HarnessError as exc:
        die(str(exc))
    name = meta.get("name") or skill_dir.name
    eval_root = evals_dir(skill_dir)
    queries_path = args.queries or eval_root / "trigger-queries.json"
    if not queries_path.is_file():
        die(f"missing {queries_path}")
    queries = read_json(queries_path)
    if args.set != "all":
        missing = [q for q in queries if q.get("set") not in ("train", "validation")]
        if missing:
            die(f"{len(missing)} queries have no 'set'; run split_queries.py first")
        queries = [q for q in queries if q["set"] == args.set]
    if not queries:
        die(f"no queries in set '{args.set}'")
    fixture_root = eval_root if args.queries is None else queries_path.resolve().parent
    for q in queries:
        rel = q.get("fixture")
        if rel is not None:
            path = (fixture_root / rel).resolve()
            if fixture_root not in path.parents or not path.is_dir():
                die(f"query fixture must be a directory inside the eval directory: {rel!r}")
            q["_fixture"] = path

    description = meta.get("description", "")
    if args.description_file:
        description = args.description_file.read_text(encoding="utf-8").strip()
        if not description or len(description) > 1024:
            die(f"candidate description must be 1-1024 characters (got {len(description)})")
    if len(description) > SHORT_DESCRIPTION:
        print(f"warning: the description is {len(description)} characters; some clients "
              f"cut descriptions longer than about {SHORT_DESCRIPTION}", file=sys.stderr)

    if args.dry_run:
        argv, stdin_text = adapter.command("<query>", Path("<sandbox>/work"), args.model,
                                           ["<skill-args>"])
        print(f"{len(queries)} queries x {args.runs} runs, set={args.set}, agent={adapter.name}")
        print(f"argv: {argv}{'  (query on stdin)' if stdin_text is not None else ''}")
        print(f"description ({len(description)} chars): {description}")
        return 0

    with tempfile.TemporaryDirectory(prefix="riff-trigger-skill-") as tmp:
        tested = Path(tmp) / skill_dir.name
        shutil.copytree(skill_dir, tested, ignore=shutil.ignore_patterns("evals", "__pycache__"))
        if args.description_file:
            replace_description(tested / "SKILL.md", description)

        counts = {i: {
            "triggers": 0, "runs": 0, "stopped_early": 0, "errors": 0,
            "wall_ms": [], "model_duration_ms": [],
            "context_input_tokens": [], "effective_cost_tokens": [],
            "uncached_input_tokens": [], "cache_read_tokens": [],
            "cache_write_tokens": [], "output_tokens": [],
            "thinking_tokens": [], "total_tokens": [],
        } for i in range(len(queries))}
        infra_errors = retried_runs = 0
        with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
            futures = {pool.submit(run_query, q["query"], tested, name, adapter, args.model,
                                   args.timeout, args.sandbox_root, q.get("_fixture"),
                                   args.retries, args.retry_backoff, active_confinement): i
                       for i, q in enumerate(queries) for _ in range(args.runs)}
            for future in as_completed(futures):
                i = futures[future]
                try:
                    triggered, failed, proc, result, retries = future.result()
                except HarnessError as exc:
                    infra_errors += 1
                    print(f"error: {exc}", file=sys.stderr)
                    continue
                retried_runs += int(retries > 0)
                if failed:
                    infra_errors += 1
                    counts[i]["errors"] += 1
                    detail = result.error or proc.stderr.strip()[-300:]
                    print(f"error: query {i} exit={proc.exit_code} timed_out={proc.timed_out}: "
                          f"{detail[:300]}", file=sys.stderr)
                    continue
                counts[i]["runs"] += 1
                counts[i]["triggers"] += int(triggered)
                counts[i]["stopped_early"] += int(proc.stopped_early)
                counts[i]["wall_ms"].append(proc.duration_ms)
                counts[i]["model_duration_ms"].append(result.model_duration_ms)
                counts[i]["context_input_tokens"].append(result.context_input_tokens)
                counts[i]["effective_cost_tokens"].append(result.effective_cost_tokens)
                counts[i]["uncached_input_tokens"].append(result.uncached_input_tokens)
                counts[i]["cache_read_tokens"].append(result.cache_read_tokens)
                counts[i]["cache_write_tokens"].append(result.cache_write_tokens)
                counts[i]["output_tokens"].append(result.output_tokens)
                counts[i]["thinking_tokens"].append(result.thinking_tokens)
                counts[i]["total_tokens"].append(result.tokens)

    if all(c["runs"] == 0 for c in counts.values()):
        die("every run failed; no results written", code=2)

    stats = load_stats_module()
    results = []
    for i, q in enumerate(queries):
        c = counts[i]
        runs, triggers = c["runs"], c["triggers"]
        rate = triggers / runs if runs else None
        if rate is None:
            passed = None
        elif q["should_trigger"]:
            passed = rate >= args.threshold
        else:
            passed = rate < args.threshold
        entry = {"query": q["query"], "should_trigger": q["should_trigger"],
                 "set": q.get("set"), "triggers": triggers, "runs": runs,
                 "errors": c["errors"],
                 "stopped_early_runs": c["stopped_early"],
                 "trigger_rate": None if rate is None else round(rate, 2),
                 "passed": passed,
                 "wall_ms": _mean_opt(c["wall_ms"], 0),
                 "model_duration_ms": _mean_opt(c["model_duration_ms"], 0),
                 "context_input_tokens": _mean_opt(c["context_input_tokens"], 0),
                 "effective_cost_tokens": _mean_opt(c["effective_cost_tokens"], 2)}
        for extra_k in ("uncached_input_tokens", "cache_read_tokens", "cache_write_tokens",
                        "output_tokens", "thinking_tokens", "total_tokens"):
            val = _mean_opt(c[extra_k], 0)
            if val is not None:
                entry[extra_k] = val
        results.append(entry)
    fn = sum(1 for r in results if r["should_trigger"] and r["passed"] is False)
    fp = sum(1 for r in results if not r["should_trigger"] and r["passed"] is False)
    passed = sum(1 for r in results if r["passed"])
    all_wall = [v for c in counts.values() for v in c["wall_ms"]]
    all_model_ms = [v for c in counts.values() for v in c["model_duration_ms"]]
    all_ctx = [v for c in counts.values() for v in c["context_input_tokens"]]
    all_eff = [v for c in counts.values() for v in c["effective_cost_tokens"]]
    pos_runs = sum(r["runs"] for r in results if r["should_trigger"])
    pos_hits = sum(r["triggers"] for r in results if r["should_trigger"])
    neg_runs = sum(r["runs"] for r in results if not r["should_trigger"])
    neg_hits = sum(r["triggers"] for r in results if not r["should_trigger"])
    summary = {"total": len(results), "passed": passed, "failed": fn + fp,
               "false_negatives": fn, "false_positives": fp,
               "infra_errors": infra_errors, "retried_runs": retried_runs,
               "stopped_early_runs": sum(r["stopped_early_runs"] for r in results),
               "positive_runs": pos_runs, "positive_triggers": pos_hits,
               "negative_runs": neg_runs, "negative_triggers": neg_hits,
               "recall": round(pos_hits / pos_runs, 4) if pos_runs else None,
               "recall_wilson_95": [round(x, 4) for x in stats.wilson_ci(pos_hits, pos_runs)] if pos_runs else None,
               "false_positive_rate": round(neg_hits / neg_runs, 4) if neg_runs else None,
               "false_positive_wilson_95": [round(x, 4) for x in stats.wilson_ci(neg_hits, neg_runs)] if neg_runs else None,
               "mean_wall_ms": _mean_opt(all_wall, 0),
               "mean_model_duration_ms": _mean_opt(all_model_ms, 0),
               "mean_context_input_tokens": _mean_opt(all_ctx, 0),
               "mean_effective_cost_tokens": _mean_opt(all_eff, 2)}
    errored = sum(1 for r in results if r["passed"] is None)
    if errored:
        summary["errored"] = errored
    report = {"skill_name": name, "description": description, "agent": adapter.name,
              "model": args.model, "set": args.set, "runs_per_query": args.runs,
              "threshold": args.threshold, "results": results, "summary": summary}
    workspace = (args.workspace or Path(".workspace") / name).resolve()
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    out = workspace / "triggers" / f"{stamp}-{args.set}.json"
    write_json(out, report)

    for r in results:
        mark = {True: "PASS", False: "FAIL", None: "ERR "}[r["passed"]]
        want = "trigger" if r["should_trigger"] else "no-trigger"
        print(f"{mark}  {want:10} {r['triggers']}/{r['runs']}  {r['query'][:90]}")
    s = report["summary"]
    print(f"passed {s['passed']}/{s['total']}  false_negatives={s['false_negatives']}  "
          f"false_positives={s['false_positives']}"
          + (f"  errored={s['errored']}" if errored else "") + f"\nresults: {out}")
    return 2 if infra_errors else 0


if __name__ == "__main__":
    sys.exit(main())
