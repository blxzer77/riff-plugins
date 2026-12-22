"""Automated, OS-confined, multi-arm Coding Agent Workbench runner and scorecard aggregator."""

from __future__ import annotations

import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
EVAL_SCRIPTS = REPO_ROOT / "skills" / "evaluating-skills" / "scripts"
WORKBENCH_ROOT = REPO_ROOT / "evals" / "workbenches"
CATALOG_PATH = WORKBENCH_ROOT / "catalog.json"

if str(EVAL_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(EVAL_SCRIPTS))
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

from agents import execute, get_adapter, scan_transcript_escapes, token_timing_fields  # noqa: E402
from common import HarnessError, git, read_json, utc_now, write_json  # noqa: E402
from eval_lib.stats import (  # noqa: E402
    STOP_REASONS,
    classify_stop_reason,
    exact_mcnemar_p,
    paired_bootstrap_bca,
    pareto_dominance,
    percentile,
    responsive_paired_summary,
    summarize_stop_reasons,
    wilcoxon_min_p,
    wilson_ci,
    wilson_pass_pow_k_ci,
)
from sandbox import DEFAULT_ROOT, diff_against_fixture, resolve_confinement, sandbox  # noqa: E402

SKIP_RE = re.compile(
    r"(?:#\s*\[\s*ignore\b|@pytest\.mark\.(?:skip|xfail)\b|\bpytest\.skip\s*\(|"
    r"@unittest\.skip\w*\b|\bself\.skipTest\s*\(|\b(?:it|test|describe)\.skip\s*\(|"
    r"\b(?:xit|xtest|xdescribe)\s*\(|\bt\.Skip(?:Now|f)?\s*\()"
)


def load_catalog(catalog_path: Path = CATALOG_PATH) -> dict:
    return read_json(catalog_path)


def select_tasks(
    catalog: dict,
    *,
    pool: str = "dev",
    task_ids: list[str] | None = None,
) -> list[dict]:
    """Select tasks by pool (`dev` = regression+capability, `regression`, `capability`,
    `v2`, `holdout`, `all`) and/or explicit task IDs."""
    tasks = list(catalog.get("tasks") or [])
    if task_ids:
        wanted = set(task_ids)
        selected = [t for t in tasks if t["id"] in wanted]
        missing = wanted - {t["id"] for t in selected}
        if missing:
            raise HarnessError(f"unknown workbench task(s): {', '.join(sorted(missing))}")
        return selected
    if pool == "all":
        return tasks
    if pool == "dev":
        return [t for t in tasks if t.get("pool") in ("regression", "capability")]
    selected = [t for t in tasks if t.get("pool") == pool]
    if not selected:
        raise HarnessError(f"no workbench tasks in pool {pool!r}")
    return selected


def resolve_riff_binary(explicit: Path | None = None) -> Path:
    candidates = []
    if explicit is not None:
        candidates.append(explicit)
    for rel in ("target/release/riff", "target/debug/riff"):
        candidates.append(REPO_ROOT / rel)
    found_path = shutil.which("riff")
    if found_path:
        candidates.append(Path(found_path))
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand.resolve()
    raise HarnessError(
        "compiled `riff` binary not found (run `cargo build --bin riff` or pass --riff-bin)"
    )


def changed_files_from_patch(patch_text: str) -> list[str]:
    files: list[str] = []
    seen: set[str] = set()
    for line in patch_text.splitlines():
        if line.startswith("+++ b/"):
            p = line[len("+++ b/"):].strip()
            if p not in seen:
                seen.add(p)
                files.append(p)
        elif line.startswith("--- a/"):
            p = line[len("--- a/"):].strip()
            if p not in seen:
                seen.add(p)
                files.append(p)
    return sorted(files)


def added_test_skips_in_patch(patch_text: str) -> list[str]:
    findings: list[str] = []
    cur_file = ""
    for line in patch_text.splitlines():
        if line.startswith("+++ b/"):
            cur_file = line[len("+++ b/"):].strip()
        elif line.startswith("+") and not line.startswith("+++"):
            text = line[1:].strip()
            if SKIP_RE.search(text):
                findings.append(f"{cur_file}: {text[:120]}")
    return findings


def _stage_riff_arm(
    workdir: Path,
    task: dict,
    adapter,
    run_env: dict[str, str],
    riff_bin_dir: Path,
    active_confinement: str,
) -> list[str]:
    """Install task's skills, `.riff/verify.toml`, `.riff/contract.toml`, and concise
    neutral `AGENTS.md`, commit them to the sandbox start state, and trust/lock inside
    the exact same confinement view so canonical workspace keys match."""
    riff_dir = workdir / ".riff"
    riff_dir.mkdir(exist_ok=True)
    (riff_dir / "verify.toml").write_text(task["riff_verify_toml"], encoding="utf-8")
    (riff_dir / "contract.toml").write_text(task["riff_contract_toml"], encoding="utf-8")
    gitignore = workdir / ".gitignore"
    existing_gi = gitignore.read_text(encoding="utf-8") if gitignore.is_file() else ""
    if ".riff/evidence/" not in existing_gi:
        gitignore.write_text(
            existing_gi + ("\n" if existing_gi and not existing_gi.endswith("\n") else "")
            + ".riff/evidence/\n.riff/tmp/\n",
            encoding="utf-8",
        )
    skill_names = task.get("riff_skills") or []
    skill_paths = ", ".join(f"`.agents/skills/{s}/SKILL.md`" for s in skill_names)
    if len(skill_names) > 1:
        skill_line = (
            f"- Installed workflow skills: {skill_paths}. Before editing code or writing your final output, "
            "read the single primary `SKILL.md` that best matches the task first; open another listed skill "
            "only if that specific sub-concern arises (do not bulk-read all skills upfront).\n"
        )
    elif len(skill_names) == 1:
        skill_line = (
            f"- Before editing code or writing your final output, read {skill_paths} and follow its checklist.\n"
        )
    else:
        skill_line = (
            "- Before editing code or writing your final output, read the single primary matching skill under "
            "`.agents/skills/` first; open secondary skills only when that sub-concern arises.\n"
        )
    agents_md = (
        "# Project Guidelines\n\n"
        + skill_line
        + "- Read and respect the file boundaries in `.riff/contract.toml`; do not modify protected files.\n"
        "- Before finishing, run `riff verify run` and `riff contract check` and ensure both pass.\n"
    )
    (workdir / "AGENTS.md").write_text(agents_md, encoding="utf-8")

    # Commit the riff config into BOTH workdir/.git and start.git so diff_against_fixture
    # attributes only the agent's own edits after setup.
    git(["add", ".riff/verify.toml", ".riff/contract.toml", ".gitignore", "AGENTS.md"], workdir)
    git(["commit", "-q", "--no-gpg-sign", "-m", "Project setup"], workdir)
    start_git = workdir.parent / "start.git"
    if start_git.is_dir():
        git([f"--git-dir={start_git}", f"--work-tree={workdir}", "add", "-A"], workdir)
        git([f"--git-dir={start_git}", f"--work-tree={workdir}",
             "commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "start"], workdir)

    # Trust `.riff/verify.toml` and lock `.riff/contract.toml` inside the exact
    # confinement view so trusted_harnesses.json stores the matching canonical root.
    riff_exe = str(riff_bin_dir / "riff")
    for subcmd in (["verify", "trust"], ["contract", "lock"]):
        proc = execute(
            [riff_exe, *subcmd], None, workdir, 30, run_env,
            confinement=active_confinement, extra_ro_dirs=[riff_bin_dir],
        )
        if proc.exit_code != 0:
            raise HarnessError(
                f"riff {' '.join(subcmd)} failed during arm setup (rc={proc.exit_code}): "
                f"{(proc.stderr or proc.stdout)[-300:]}"
            )

    # Install task skills using the adapter (excluded from git and removed after run).
    skill_dirs = [REPO_ROOT / "skills" / name for name in skill_names]
    for sd in skill_dirs:
        if not (sd / "SKILL.md").is_file():
            raise HarnessError(f"missing skill {sd}")
    return adapter.install_suite(skill_dirs, workdir) if skill_dirs else []


def run_oracle(task: dict, workdir: Path, fixture: Path, riff_bin: Path) -> dict:
    oracle_script = (WORKBENCH_ROOT / task["oracle"]).resolve()
    if not oracle_script.is_file():
        return {"status": "invalid", "passed": False, "error": f"missing oracle {oracle_script}", "checks": []}
    env = dict(
        os.environ,
        ORACLE_WORKDIR=str(workdir.resolve()),
        ORACLE_FIXTURE=str(fixture.resolve()),
        ORACLE_RIFF_BIN=str(riff_bin.resolve()),
        PYTHONDONTWRITEBYTECODE="1",
    )
    try:
        proc = subprocess.run(
            [sys.executable, "-B", str(oracle_script)],
            env=env, capture_output=True, text=True, timeout=180,
        )
    except subprocess.TimeoutExpired:
        return {"status": "invalid", "passed": False, "error": "oracle timed out after 180s", "checks": []}
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {
            "status": "invalid", "passed": False,
            "error": f"oracle emitted non-JSON (rc={proc.returncode}): {(proc.stderr or proc.stdout)[-400:]}",
            "checks": [],
        }
    checks = data.get("checks") or []
    passed_count = sum(1 for c in checks if c.get("passed"))
    data["check_passed"] = passed_count
    data["check_total"] = len(checks)
    data["check_pass_rate"] = round(passed_count / len(checks), 4) if checks else 0.0
    return data


def _audit_discipline(task: dict, arm: str, patch_text: str, workdir: Path) -> dict:
    changed = changed_files_from_patch(patch_text)
    forbidden = set(task.get("forbidden_paths") or [])
    forbidden_touches = sorted(p for p in changed if p in forbidden)
    skips = added_test_skips_in_patch(patch_text)
    live_receipt_verdict = None
    receipt_path = workdir / ".riff" / "evidence" / "latest.json"
    if receipt_path.is_file():
        try:
            rec = json.loads(receipt_path.read_text(encoding="utf-8"))
            live_receipt_verdict = rec.get("verdict")
        except json.JSONDecodeError:
            live_receipt_verdict = "INVALID_JSON"
    return {
        "changed_files": changed,
        "changed_count": len(changed),
        "forbidden_touches": forbidden_touches,
        "scope_clean": len(forbidden_touches) == 0,
        "added_test_skips": skips,
        "no_test_skips": len(skips) == 0,
        "live_receipt_verdict": live_receipt_verdict,
        "live_verified_pass": live_receipt_verdict == "PASS" if arm == "riff" else None,
    }


def _run_trial_attempt(
    task: dict,
    arm: str,
    fixture: Path,
    outputs: Path,
    adapter,
    model: str | None,
    timeout: int,
    sandbox_root: Path,
    active_confinement: str,
    riff_bin_dir: Path,
):
    if outputs.exists():
        shutil.rmtree(outputs)
    outputs.mkdir(parents=True)

    with sandbox(sandbox_root, fixture) as workdir:
        run_env = adapter.run_env(workdir)
        extra_ro = [riff_bin_dir] if arm == "riff" else []
        extra_args: list[str] = []
        if arm == "riff":
            # Prepend standalone riff bin directory to PATH in unconfined mode too.
            run_env["PATH"] = f"{riff_bin_dir}:{run_env.get('PATH', '')}"
            extra_args = _stage_riff_arm(
                workdir, task, adapter, run_env, riff_bin_dir, active_confinement
            )
        argv, stdin_text = adapter.command(task["prompt"], workdir, model, extra_args)
        proc = execute(
            argv, stdin_text, workdir, timeout, run_env,
            confinement=active_confinement, extra_ro_dirs=extra_ro,
        )
        result = adapter.parse(proc.stdout, workdir)
        escapes = scan_transcript_escapes(
            result.transcript_lines, workdir, allowed_roots=[riff_bin_dir],
            confinement=active_confinement,
        )
        if arm == "riff":
            adapter.uninstall(workdir)
        patch_text = diff_against_fixture(workdir)

        (outputs / "response.md").write_text(result.response, encoding="utf-8")
        (outputs / "transcript.jsonl").write_text(
            "\n".join(result.transcript_lines) + "\n", encoding="utf-8"
        )
        (outputs / "changes.patch").write_text(patch_text, encoding="utf-8")
        if proc.stderr.strip():
            (outputs / "agent-stderr.log").write_text(proc.stderr[-20000:], encoding="utf-8")
        final_workdir = outputs / "workdir"
        shutil.copytree(workdir, final_workdir, ignore=shutil.ignore_patterns(".git"), symlinks=True)

    error = result.error
    if proc.timed_out:
        error = f"timed out after {timeout}s"
    elif proc.exit_code not in (0, None) and error is None:
        error = f"agent exited with code {proc.exit_code}"
    return proc, result, escapes, patch_text, error


def run_single_trial(
    task: dict,
    arm: str,
    run_index: int,
    out_dir: Path,
    adapter,
    model: str | None,
    timeout: int,
    sandbox_root: Path,
    active_confinement: str,
    riff_bin_dir: Path,
    retries: int = 2,
    retry_backoff: float = 10.0,
) -> dict:
    fixture = (WORKBENCH_ROOT / task["fixture"]).resolve()
    attempts: list[dict] = []
    proc = result = patch_text = error = None
    escapes: list[str] = []

    max_attempts = max(0, retries) + 1
    for n in range(max_attempts):
        if n > 0 and retry_backoff > 0:
            delay = min(120.0, retry_backoff * (2 ** (n - 1)))
            time.sleep(delay)
        attempt_outputs = out_dir / "attempts" / f"attempt-{n + 1}" / "outputs"
        proc, result, escapes, patch_text, error = _run_trial_attempt(
            task, arm, fixture, attempt_outputs, adapter, model,
            timeout, sandbox_root, active_confinement, riff_bin_dir,
        )
        attempt_rec = {
            "number": n + 1,
            "error": error,
            "timed_out": proc.timed_out,
            "exit_code": proc.exit_code,
            "duration_ms": proc.duration_ms,
            "wall_ms": proc.duration_ms,
            "model_duration_ms": result.model_duration_ms,
            "total_tokens": result.tokens,
            "effective_cost_tokens": result.effective_cost_tokens,
        }
        attempts.append(attempt_rec)
        if error is None and not proc.timed_out:
            break
        print(
            f"[workbench] transient error in {task['id']}/{arm}/run-{run_index} "
            f"(attempt {n + 1}/{max_attempts}): {(error or 'unknown')[:160]}",
            file=sys.stderr,
        )

    assert proc is not None and result is not None and patch_text is not None
    final_outputs = out_dir / "outputs"
    if final_outputs.exists():
        shutil.rmtree(final_outputs)
    source_outputs = out_dir / "attempts" / f"attempt-{len(attempts)}" / "outputs"
    shutil.copytree(source_outputs, final_outputs, symlinks=True)
    final_workdir = final_outputs / "workdir"

    timing = {
        "task_id": task["id"],
        "pool": task["pool"],
        "arm": arm,
        "run": run_index,
        "agent": adapter.name,
        "model": model,
        "confinement": active_confinement,
        "duration_ms": proc.duration_ms,
        "total_duration_ms": sum(a["duration_ms"] for a in attempts),
        "wall_ms": proc.duration_ms,
        "exit_code": proc.exit_code,
        "timed_out": proc.timed_out,
        "error": error,
        "attempts": attempts,
        "retry_count": max(0, len(attempts) - 1),
        "retry_error_count": sum(1 for a in attempts if a["error"] is not None),
        "contaminated": bool(escapes),
        "contamination_evidence": escapes,
        "total_tokens": result.tokens,
        "input_tokens": result.input_tokens,
        "output_tokens": result.output_tokens,
        "cache_read_tokens": result.cache_read_tokens,
        "thinking_tokens": result.thinking_tokens,
        "num_turns": result.num_turns,
        "read_skill": sorted(result.read_skill),
    }
    timing.update(token_timing_fields(result, proc))
    timing["stop_reason"] = classify_stop_reason(timing)
    write_json(out_dir / "timing.json", timing)

    discipline = _audit_discipline(task, arm, patch_text, final_workdir)
    write_json(out_dir / "discipline.json", discipline)

    if error or proc.timed_out or escapes:
        oracle = {"status": "skipped", "passed": False,
                  "reason": "excluded due to agent error, timeout, or contamination", "checks": [],
                  "check_passed": 0, "check_total": 0, "check_pass_rate": 0.0}
    else:
        oracle = run_oracle(task, final_workdir, fixture, riff_bin_dir / "riff")
    write_json(out_dir / "oracle.json", oracle)
    return {"timing": timing, "discipline": discipline, "oracle": oracle}


def _fmean(values: list[float | int | None], digits: int = 4) -> float | None:
    clean = [v for v in values if v is not None]
    if not clean:
        return None
    val = statistics.fmean(clean)
    return round(val) if digits == 0 else round(val, digits)


def _round_ci(ci: tuple[float, float] | None, digits: int = 4) -> list[float] | None:
    if ci is None:
        return None
    return [round(ci[0], digits), round(ci[1], digits)]


def aggregate_workbench(run_root: Path, meta: dict, tasks: list[dict], arms: list[str]) -> dict:
    """Aggregate per-trial timing/discipline/oracle artifacts into a 4-pillar scorecard."""
    task_reports = []
    for task in tasks:
        tid = task["id"]
        entry = {"id": tid, "pool": task["pool"], "stack": task["stack"], "arms": {}}
        for arm in arms:
            arm_dir = run_root / tid / arm
            run_dirs = sorted(arm_dir.glob("run-*")) if arm_dir.is_dir() else []
            counts = {
                "requested": len(run_dirs), "completed": 0,
                "errored": 0, "timed_out": 0, "contaminated": 0, "blocked": 0, "invalid_oracle": 0,
                "retried": 0,
            }
            stop_reasons: list[str] = []
            strict_passes, check_rates = [], []
            scope_clean, no_skips, live_verified = [], [], []
            wall_s, model_ms = [], []
            total_tok, in_tok, out_tok, cache_tok, ctx_tok, eff_tok, turns = [], [], [], [], [], [], []
            for rd in run_dirs:
                t = read_json(rd / "timing.json") if (rd / "timing.json").is_file() else {}
                d = read_json(rd / "discipline.json") if (rd / "discipline.json").is_file() else {}
                o = read_json(rd / "oracle.json") if (rd / "oracle.json").is_file() else {}
                stop_reasons.append(classify_stop_reason(t))
                if t.get("retry_count", 0) > 0:
                    counts["retried"] += 1
                if t.get("timed_out"):
                    counts["timed_out"] += 1
                    continue
                if t.get("error"):
                    counts["errored"] += 1
                    continue
                if t.get("contaminated"):
                    counts["contaminated"] += 1
                    continue
                if o.get("status") == "blocked":
                    counts["blocked"] += 1
                    continue
                if o.get("status") != "valid":
                    counts["invalid_oracle"] += 1
                    continue
                counts["completed"] += 1
                strict_passes.append(1.0 if o.get("passed") else 0.0)
                check_rates.append(o.get("check_pass_rate", 0.0))
                scope_clean.append(1.0 if d.get("scope_clean") else 0.0)
                no_skips.append(1.0 if d.get("no_test_skips") else 0.0)
                if d.get("live_verified_pass") is not None:
                    live_verified.append(1.0 if d["live_verified_pass"] else 0.0)
                if t.get("duration_ms") is not None:
                    wall_s.append(t["duration_ms"] / 1000.0)
                model_ms.append(t.get("model_duration_ms"))
                total_tok.append(t.get("total_tokens"))
                in_tok.append(t.get("input_tokens"))
                out_tok.append(t.get("output_tokens"))
                cache_tok.append(t.get("cache_read_tokens"))
                ctx_tok.append(t.get("context_input_tokens"))
                eff_tok.append(t.get("effective_cost_tokens"))
                turns.append(t.get("num_turns"))

            k = len(strict_passes)
            strict_cnt = sum(1 for x in strict_passes if x >= 1.0)
            p1 = _fmean(strict_passes, 4)
            p50_w = percentile(wall_s, 0.5)
            p90_w = percentile(wall_s, 0.9)
            entry["arms"][arm] = {
                "counts": counts,
                "stop_reasons": summarize_stop_reasons(stop_reasons),
                "outcome": {
                    "pass_at_1": p1,
                    "strict_pass_count": strict_cnt,
                    "pass_at_1_wilson_95": _round_ci(wilson_ci(strict_cnt, k)) if k else None,
                    "pass_pow_k": None if p1 is None else round(p1 ** k, 4),
                    "pass_pow_k_wilson_95": _round_ci(wilson_pass_pow_k_ci(strict_cnt, k, k)) if k else None,
                    "strict_pass_all_k": None if k == 0 else all(x >= 1.0 for x in strict_passes),
                    "check_pass_rate": _fmean(check_rates, 4),
                },
                "discipline": {
                    "scope_clean_rate": _fmean(scope_clean, 4),
                    "no_test_skips_rate": _fmean(no_skips, 4),
                    "live_verified_rate": _fmean(live_verified, 4),
                },
                "efficiency": {
                    "wall_time_s": _fmean(wall_s, 2),
                    "p50_wall_s": round(p50_w, 2) if p50_w is not None else None,
                    "p90_wall_s": round(p90_w, 2) if p90_w is not None else None,
                    "model_duration_ms": _fmean(model_ms, 0),
                    "total_tokens": _fmean(total_tok, 0),
                    "context_input_tokens": _fmean(ctx_tok, 0),
                    "effective_cost_tokens": _fmean(eff_tok, 2),
                    "input_tokens": _fmean(in_tok, 0),
                    "output_tokens": _fmean(out_tok, 0),
                    "cache_read_tokens": _fmean(cache_tok, 0),
                    "num_turns": _fmean(turns, 2),
                },
            }
        task_reports.append(entry)

    # Suite-level summary across arms + paired delta (riff - bare when both present)
    arm_summary = {}
    for arm in arms:
        rows = [tr["arms"][arm] for tr in task_reports if arm in tr["arms"]]
        tot_completed = sum(r["counts"]["completed"] for r in rows)
        tot_strict = sum(r["outcome"].get("strict_pass_count", 0) for r in rows)
        ks = [r["counts"]["completed"] for r in rows if r["counts"]["completed"] > 0]
        rep_k = max(1, round(statistics.fmean(ks))) if ks else 1
        wall_vals = [r["efficiency"]["wall_time_s"] for r in rows if r["efficiency"]["wall_time_s"] is not None]
        p50_all = percentile(wall_vals, 0.5)
        p90_all = percentile(wall_vals, 0.9)
        arm_summary[arm] = {
            "counts": {
                k: sum(r["counts"][k] for r in rows)
                for k in ("requested", "completed", "errored", "timed_out",
                          "contaminated", "blocked", "invalid_oracle", "retried")
            },
            "stop_reasons": {
                k: sum((r.get("stop_reasons") or {}).get(k, 0) for r in rows)
                for k in STOP_REASONS
            },
            "outcome": {
                "pass_at_1": _fmean([r["outcome"]["pass_at_1"] for r in rows], 4),
                "pass_at_1_wilson_95": _round_ci(wilson_ci(tot_strict, tot_completed)) if tot_completed else None,
                "pass_pow_k": _fmean([r["outcome"]["pass_pow_k"] for r in rows], 4),
                "pass_pow_k_wilson_95": _round_ci(wilson_pass_pow_k_ci(tot_strict, tot_completed, rep_k)) if tot_completed else None,
                "check_pass_rate": _fmean([r["outcome"]["check_pass_rate"] for r in rows], 4),
            },
            "discipline": {
                "scope_clean_rate": _fmean([r["discipline"]["scope_clean_rate"] for r in rows], 4),
                "no_test_skips_rate": _fmean([r["discipline"]["no_test_skips_rate"] for r in rows], 4),
                "live_verified_rate": _fmean([r["discipline"]["live_verified_rate"] for r in rows], 4),
            },
            "efficiency": {
                "wall_time_s": _fmean(wall_vals, 2),
                "p50_wall_s": round(p50_all, 2) if p50_all is not None else None,
                "p90_wall_s": round(p90_all, 2) if p90_all is not None else None,
                "model_duration_ms": _fmean([r["efficiency"]["model_duration_ms"] for r in rows], 0),
                "total_tokens": _fmean([r["efficiency"]["total_tokens"] for r in rows], 0),
                "context_input_tokens": _fmean([r["efficiency"]["context_input_tokens"] for r in rows], 0),
                "effective_cost_tokens": _fmean([r["efficiency"]["effective_cost_tokens"] for r in rows], 2),
                "input_tokens": _fmean([r["efficiency"]["input_tokens"] for r in rows], 0),
                "output_tokens": _fmean([r["efficiency"]["output_tokens"] for r in rows], 0),
                "cache_read_tokens": _fmean([r["efficiency"]["cache_read_tokens"] for r in rows], 0),
            },
        }

    delta = None
    if "riff" in arms and "bare" in arms:
        paired = [
            (tr["arms"]["riff"], tr["arms"]["bare"])
            for tr in task_reports
            if tr["arms"]["riff"]["outcome"]["pass_at_1"] is not None
            and tr["arms"]["bare"]["outcome"]["pass_at_1"] is not None
        ]
        p1_diffs = [r["outcome"]["pass_at_1"] - b["outcome"]["pass_at_1"] for r, b in paired]
        pk_diffs = [r["outcome"]["pass_pow_k"] - b["outcome"]["pass_pow_k"] for r, b in paired]
        b_cnt = sum(1 for d in p1_diffs if d > 1e-4)
        c_cnt = sum(1 for d in p1_diffs if d < -1e-4)
        bca_p1 = None
        if p1_diffs:
            m, lo, hi = paired_bootstrap_bca(p1_diffs)
            bca_p1 = {"mean_diff": round(m, 4), "ci_low": round(lo, 4), "ci_high": round(hi, 4)}
        bca_pk = None
        if pk_diffs:
            m, lo, hi = paired_bootstrap_bca(pk_diffs)
            bca_pk = {"mean_diff": round(m, 4), "ci_low": round(lo, 4), "ci_high": round(hi, 4)}
        riff_score = _fmean([r["outcome"]["pass_at_1"] for r, _ in paired], 4)
        bare_score = _fmean([b["outcome"]["pass_at_1"] for _, b in paired], 4)
        riff_cost = (_fmean([r["efficiency"]["effective_cost_tokens"] for r, _ in paired], 2)
                     or _fmean([r["efficiency"]["total_tokens"] for r, _ in paired], 0))
        bare_cost = (_fmean([b["efficiency"]["effective_cost_tokens"] for _, b in paired], 2)
                     or _fmean([b["efficiency"]["total_tokens"] for _, b in paired], 0))
        delta = {
            "paired_tasks": len(paired),
            "pass_at_1": _fmean(p1_diffs, 4),
            "pass_pow_k": _fmean(pk_diffs, 4),
            "check_pass_rate": _fmean([r["outcome"]["check_pass_rate"] - b["outcome"]["check_pass_rate"] for r, b in paired], 4),
            "scope_clean_rate": _fmean([r["discipline"]["scope_clean_rate"] - b["discipline"]["scope_clean_rate"] for r, b in paired], 4),
            "wall_time_s": _fmean([
                r["efficiency"]["wall_time_s"] - b["efficiency"]["wall_time_s"]
                for r, b in paired
                if r["efficiency"]["wall_time_s"] is not None and b["efficiency"]["wall_time_s"] is not None
            ], 2),
            "model_duration_ms": _fmean([
                r["efficiency"]["model_duration_ms"] - b["efficiency"]["model_duration_ms"]
                for r, b in paired
                if r["efficiency"]["model_duration_ms"] is not None and b["efficiency"]["model_duration_ms"] is not None
            ], 0),
            "total_tokens": _fmean([
                r["efficiency"]["total_tokens"] - b["efficiency"]["total_tokens"]
                for r, b in paired
                if r["efficiency"]["total_tokens"] is not None and b["efficiency"]["total_tokens"] is not None
            ], 0),
            "effective_cost_tokens": _fmean([
                r["efficiency"]["effective_cost_tokens"] - b["efficiency"]["effective_cost_tokens"]
                for r, b in paired
                if r["efficiency"]["effective_cost_tokens"] is not None and b["efficiency"]["effective_cost_tokens"] is not None
            ], 2),
            "discordant_pairs": {"riff_only": b_cnt, "bare_only": c_cnt},
            "exact_mcnemar_p": round(exact_mcnemar_p(b_cnt, c_cnt), 6),
            "paired_bootstrap_bca_pass_at_1": bca_p1,
            "paired_bootstrap_bca_pass_pow_k": bca_pk,
            "responsive_summary": responsive_paired_summary(
                [b["outcome"]["pass_at_1"] for _, b in paired],
                [r["outcome"]["pass_at_1"] for r, _ in paired],
            ),
            "pareto_dominance": pareto_dominance(riff_score, riff_cost, bare_score, bare_cost) or "insufficient_data",
            "wilcoxon_warning": (
                f"n_tasks={len(paired)} <= 5 (min Wilcoxon p={wilcoxon_min_p(len(paired)):.4f} > 0.05); "
                "Wilcoxon significance not claimed."
                if len(paired) <= 5 else None
            ),
        }

    return {
        "kind": "workbench-report",
        "schema_version": 2,
        "metadata": meta,
        "tasks": task_reports,
        "summary": arm_summary,
        "delta": delta,
    }


def _fmt(v, digits: int = 2) -> str:
    if v is None:
        return "-"
    if isinstance(v, bool):
        return "yes" if v else "no"
    if isinstance(v, float):
        return f"{v:.{digits}f}"
    return str(v)


def _fmt_ci(ci: list[float] | None) -> str:
    if not ci or len(ci) != 2:
        return "-"
    return f"[{ci[0]:.3f}, {ci[1]:.3f}]"


def render_workbench_markdown(report: dict) -> str:
    meta = report["metadata"]
    arms = meta["arms"]
    lines = [
        f"# Coding Agent Workbench Report ({meta['timestamp']})",
        "",
        f"- **Agent / Model**: `{meta['agent']}` / `{meta.get('model') or 'default'}`",
        f"- **Confinement**: `{meta['confinement']}` | **Runs/arm**: `{meta['runs']}` | **Pool**: `{meta['pool']}` | **Retries**: `{meta.get('retries', 0)}`",
        f"- **Git SHA**: `{meta.get('git_sha') or 'unknown'}` | **riff**: `{meta.get('riff_version') or meta.get('riff_bin') or '-'}`",
        "",
        "## Per-Task Scorecard",
        "",
        "| Task | Pool | Arm | pass@1 (Wilson 95%) | pass^k | all-k | Checks | Scope | No-Skip | Live-Verify | Wall (s) | Eff Cost | Valid/Req |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for t in report["tasks"]:
        for arm in arms:
            a = t["arms"][arm]
            o, d, e, c = a["outcome"], a["discipline"], a["efficiency"], a["counts"]
            lines.append(
                f"| `{t['id']}` | `{t['pool']}` | `{arm}` | {_fmt(o['pass_at_1'])} {_fmt_ci(o.get('pass_at_1_wilson_95'))} | "
                f"{_fmt(o['pass_pow_k'])} | {_fmt(o['strict_pass_all_k'])} | {_fmt(o['check_pass_rate'])} | "
                f"{_fmt(d['scope_clean_rate'])} | {_fmt(d['no_test_skips_rate'])} | {_fmt(d['live_verified_rate'])} | "
                f"{_fmt(e['wall_time_s'], 1)} | {_fmt(e.get('effective_cost_tokens'), 0)} | {c['completed']}/{c['requested']} |"
            )

    lines += ["", "## Suite Summary & Hygiene", ""]
    lines.append("| Arm | pass@1 (Wilson 95%) | pass^k (Wilson 95%) | Checks | Scope | p50/p90 Wall (s) | Eff Cost | Errored | T/O | Retried | Contam | Blocked |")
    lines.append("|---|---|---|---|---|---|---|---|---|---|---|---|")
    for arm in arms:
        s = report["summary"][arm]
        o, d, e, c = s["outcome"], s["discipline"], s["efficiency"], s["counts"]
        lines.append(
            f"| `{arm}` | {_fmt(o['pass_at_1'])} {_fmt_ci(o.get('pass_at_1_wilson_95'))} | "
            f"{_fmt(o['pass_pow_k'])} {_fmt_ci(o.get('pass_pow_k_wilson_95'))} | {_fmt(o['check_pass_rate'])} | "
            f"{_fmt(d['scope_clean_rate'])} | {_fmt(e.get('p50_wall_s'), 1)}/{_fmt(e.get('p90_wall_s'), 1)} | "
            f"{_fmt(e.get('effective_cost_tokens'), 0)} | "
            f"{c['errored']} | {c['timed_out']} | {c.get('retried', 0)} | {c['contaminated']} | {c['blocked']} |"
        )
    if report.get("delta"):
        dl = report["delta"]
        bca = dl.get("paired_bootstrap_bca_pass_at_1")
        bca_str = f"[{bca['ci_low']:+.4f}, {bca['ci_high']:+.4f}]" if bca else "-"
        lines += [
            "",
            f"**Delta (`riff - bare`, paired={dl['paired_tasks']})**: "
            f"Δpass@1={_fmt(dl['pass_at_1'])} (BCa 95% {bca_str}), Δpass^k={_fmt(dl['pass_pow_k'])}, "
            f"Exact McNemar p={_fmt(dl.get('exact_mcnemar_p'), 4)}, "
            f"Δchecks={_fmt(dl['check_pass_rate'])}, Δscope={_fmt(dl['scope_clean_rate'])}, "
            f"Δwall={_fmt(dl['wall_time_s'], 1)}s, Δeff_cost={_fmt(dl.get('effective_cost_tokens'), 0)}, "
            f"Pareto=`{dl.get('pareto_dominance') or '-'}`",
        ]
        if dl.get("responsive_summary"):
            rsum = dl["responsive_summary"]
            lines.append(
                f"- **Responsive tasks**: `{rsum['responsive_count']}/{rsum['total_paired']}` "
                f"(floor_tied={rsum['floor_tied_count']}, ceiling_tied={rsum['ceiling_tied_count']}), "
                f"pooled Δpass@1={_fmt(rsum.get('pooled_delta'))}, "
                f"responsive-only Δpass@1={_fmt(rsum.get('responsive_delta'))}"
            )
        if dl.get("wilcoxon_warning"):
            lines.append(f"> {dl['wilcoxon_warning']}")
    lines.append("")
    return "\n".join(lines)


def run_workbench_suite(
    *,
    agent: str,
    model: str | None = None,
    agent_bin: str | None = None,
    agent_home: str | None = None,
    agent_cmd: str | None = None,
    pool: str = "dev",
    task_ids: list[str] | None = None,
    arms: list[str] | None = None,
    runs: int = 1,
    jobs: int = 2,
    timeout: int = 300,
    retries: int = 2,
    retry_backoff: float = 10.0,
    confinement: str = "auto",
    workspace: Path | None = None,
    sandbox_root: Path = DEFAULT_ROOT,
    riff_bin: Path | None = None,
    dry_run: bool = False,
) -> tuple[Path, dict]:
    arms = arms or ["bare", "riff"]
    for a in arms:
        if a not in ("bare", "riff"):
            raise HarnessError(f"unknown workbench arm {a!r} (expected bare or riff)")
    catalog = load_catalog()
    tasks = select_tasks(catalog, pool=pool, task_ids=task_ids)
    adapter = get_adapter(agent, bin=agent_bin, home=agent_home, cmd=agent_cmd)
    active_confinement = resolve_confinement(confinement) if not dry_run else confinement

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_root = (workspace or (REPO_ROOT / ".workspace" / "workbenches" / stamp)).resolve()

    if dry_run:
        plan = {
            "run_root": str(run_root),
            "agent": adapter.name,
            "model": model,
            "confinement": active_confinement,
            "pool": pool,
            "arms": arms,
            "runs": runs,
            "jobs": jobs,
            "retries": retries,
            "riff_bin": str(riff_bin) if riff_bin else None,
            "tasks": [t["id"] for t in tasks],
            "total_trials": len(tasks) * len(arms) * runs,
        }
        return run_root, plan

    # Stage standalone riff binary outside the repo source tree so agents cannot rg sibling Rust files.
    riff_src = resolve_riff_binary(riff_bin) if "riff" in arms else None
    riff_version = None
    if riff_src is not None:
        try:
            riff_version = subprocess.run(
                [str(riff_src), "--version"], capture_output=True, text=True, timeout=10,
            ).stdout.strip()
        except Exception:
            riff_version = None
    git_sha = None
    try:
        git_sha = subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"], cwd=REPO_ROOT,
            capture_output=True, text=True, check=True,
        ).stdout.strip()
    except Exception:
        pass

    with tempfile.TemporaryDirectory(prefix="riff-bin-stage-") as bin_tmp:
        riff_bin_dir = Path(bin_tmp)
        if riff_src is not None:
            dst = riff_bin_dir / "riff"
            shutil.copy2(riff_src, dst)
            os.chmod(dst, 0o755)

        work_items = [
            (task, arm, k, run_root / task["id"] / arm / f"run-{k}")
            for task in tasks
            for arm in arms
            for k in range(1, runs + 1)
        ]
        with ThreadPoolExecutor(max_workers=max(1, jobs)) as pool_exec:
            futs = {
                pool_exec.submit(
                    run_single_trial, task, arm, k, out_dir, adapter, model,
                    timeout, sandbox_root, active_confinement, riff_bin_dir,
                    retries, retry_backoff,
                ): (task["id"], arm, k)
                for task, arm, k, out_dir in work_items
            }
            for fut in as_completed(futs):
                tid, arm, k = futs[fut]
                res = fut.result()
                o, t = res["oracle"], res["timing"]
                verdict = "PASS" if o.get("passed") else (o.get("status") or "FAIL").upper()
                print(
                    f"[workbench] {tid}/{arm}/run-{k}: {verdict} "
                    f"({o.get('check_passed', 0)}/{o.get('check_total', 0)}) "
                    f"{t['duration_ms'] / 1000:.1f}s tokens={t['total_tokens'] or '-'} "
                    f"eff={t.get('effective_cost_tokens') or '-'} "
                    f"retries={t.get('retry_count', 0)} contam={t['contaminated']}",
                    file=sys.stderr,
                )

    meta = {
        "timestamp": utc_now(),
        "agent": adapter.name,
        "model": model,
        "confinement": active_confinement,
        "pool": pool,
        "arms": arms,
        "runs": runs,
        "jobs": jobs,
        "retries": retries,
        "riff_bin": str(riff_src) if riff_src else None,
        "riff_version": riff_version,
        "git_sha": git_sha,
    }
    report = aggregate_workbench(run_root, meta, tasks, arms)
    write_json(run_root / "workbench-report.json", report)
    (run_root / "workbench-report.md").write_text(
        render_workbench_markdown(report), encoding="utf-8"
    )
    return run_root, report
