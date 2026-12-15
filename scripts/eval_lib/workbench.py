"""Automated, OS-confined, multi-arm Coding Agent Workbench runner and scorecard aggregator."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import statistics
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
EVAL_SCRIPTS = REPO_ROOT / "skills" / "evaluating-skills" / "scripts"
WORKBENCH_ROOT = REPO_ROOT / "evals" / "workbenches"
CATALOG_PATH = WORKBENCH_ROOT / "catalog.json"

if str(EVAL_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(EVAL_SCRIPTS))

from agents import execute, get_adapter, scan_transcript_escapes  # noqa: E402
from common import HarnessError, git, read_json, utc_now, write_json  # noqa: E402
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
    `holdout`, `all`) and/or explicit task IDs."""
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
    agents_md = (
        "# Project Guidelines\n\n"
        "- Follow the project workflows under `.agents/skills/` when making multi-file, "
        "schema, concurrency, or verification changes"
        + (f" ({', '.join(f'`{s}`' for s in skill_names)})." if skill_names else ".")
        + "\n"
        "- Respect the file boundaries in `.riff/contract.toml` and do not modify protected files.\n"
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
) -> dict:
    fixture = (WORKBENCH_ROOT / task["fixture"]).resolve()
    outputs = out_dir / "outputs"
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
            result.transcript_lines, workdir, allowed_roots=[riff_bin_dir]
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

    timing = {
        "task_id": task["id"],
        "pool": task["pool"],
        "arm": arm,
        "run": run_index,
        "agent": adapter.name,
        "model": model,
        "confinement": active_confinement,
        "duration_ms": proc.duration_ms,
        "exit_code": proc.exit_code,
        "timed_out": proc.timed_out,
        "error": error,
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
            }
            strict_passes, check_rates = [], []
            scope_clean, no_skips, live_verified = [], [], []
            wall_s, total_tok, in_tok, out_tok, cache_tok, turns = [], [], [], [], [], []
            for rd in run_dirs:
                t = read_json(rd / "timing.json") if (rd / "timing.json").is_file() else {}
                d = read_json(rd / "discipline.json") if (rd / "discipline.json").is_file() else {}
                o = read_json(rd / "oracle.json") if (rd / "oracle.json").is_file() else {}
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
                total_tok.append(t.get("total_tokens"))
                in_tok.append(t.get("input_tokens"))
                out_tok.append(t.get("output_tokens"))
                cache_tok.append(t.get("cache_read_tokens"))
                turns.append(t.get("num_turns"))

            k = len(strict_passes)
            p1 = _fmean(strict_passes, 4)
            entry["arms"][arm] = {
                "counts": counts,
                "outcome": {
                    "pass_at_1": p1,
                    "pass_pow_k": None if p1 is None else round(p1 ** k, 4),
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
                    "total_tokens": _fmean(total_tok, 0),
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
        arm_summary[arm] = {
            "counts": {
                k: sum(r["counts"][k] for r in rows)
                for k in ("requested", "completed", "errored", "timed_out",
                          "contaminated", "blocked", "invalid_oracle")
            },
            "outcome": {
                "pass_at_1": _fmean([r["outcome"]["pass_at_1"] for r in rows], 4),
                "pass_pow_k": _fmean([r["outcome"]["pass_pow_k"] for r in rows], 4),
                "check_pass_rate": _fmean([r["outcome"]["check_pass_rate"] for r in rows], 4),
            },
            "discipline": {
                "scope_clean_rate": _fmean([r["discipline"]["scope_clean_rate"] for r in rows], 4),
                "no_test_skips_rate": _fmean([r["discipline"]["no_test_skips_rate"] for r in rows], 4),
                "live_verified_rate": _fmean([r["discipline"]["live_verified_rate"] for r in rows], 4),
            },
            "efficiency": {
                "wall_time_s": _fmean([r["efficiency"]["wall_time_s"] for r in rows], 2),
                "total_tokens": _fmean([r["efficiency"]["total_tokens"] for r in rows], 0),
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
        delta = {
            "paired_tasks": len(paired),
            "pass_at_1": _fmean([r["outcome"]["pass_at_1"] - b["outcome"]["pass_at_1"] for r, b in paired], 4),
            "pass_pow_k": _fmean([r["outcome"]["pass_pow_k"] - b["outcome"]["pass_pow_k"] for r, b in paired], 4),
            "check_pass_rate": _fmean([r["outcome"]["check_pass_rate"] - b["outcome"]["check_pass_rate"] for r, b in paired], 4),
            "scope_clean_rate": _fmean([r["discipline"]["scope_clean_rate"] - b["discipline"]["scope_clean_rate"] for r, b in paired], 4),
            "wall_time_s": _fmean([
                r["efficiency"]["wall_time_s"] - b["efficiency"]["wall_time_s"]
                for r, b in paired
                if r["efficiency"]["wall_time_s"] is not None and b["efficiency"]["wall_time_s"] is not None
            ], 2),
            "total_tokens": _fmean([
                r["efficiency"]["total_tokens"] - b["efficiency"]["total_tokens"]
                for r, b in paired
                if r["efficiency"]["total_tokens"] is not None and b["efficiency"]["total_tokens"] is not None
            ], 0),
        }

    return {
        "kind": "workbench-report",
        "schema_version": 1,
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


def render_workbench_markdown(report: dict) -> str:
    meta = report["metadata"]
    arms = meta["arms"]
    lines = [
        f"# Coding Agent Workbench Report ({meta['timestamp']})",
        "",
        f"- **Agent / Model**: `{meta['agent']}` / `{meta.get('model') or 'default'}`",
        f"- **Confinement**: `{meta['confinement']}` | **Runs/arm**: `{meta['runs']}` | **Pool**: `{meta['pool']}`",
        f"- **Git SHA**: `{meta.get('git_sha') or 'unknown'}`",
        "",
        "## Per-Task Scorecard",
        "",
        "| Task | Pool | Arm | pass@1 | pass^k | all-k | Checks | Scope | No-Skip | Live-Verify | Wall (s) | Tokens | Valid/Req |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for t in report["tasks"]:
        for arm in arms:
            a = t["arms"][arm]
            o, d, e, c = a["outcome"], a["discipline"], a["efficiency"], a["counts"]
            lines.append(
                f"| `{t['id']}` | `{t['pool']}` | `{arm}` | {_fmt(o['pass_at_1'])} | "
                f"{_fmt(o['pass_pow_k'])} | {_fmt(o['strict_pass_all_k'])} | {_fmt(o['check_pass_rate'])} | "
                f"{_fmt(d['scope_clean_rate'])} | {_fmt(d['no_test_skips_rate'])} | {_fmt(d['live_verified_rate'])} | "
                f"{_fmt(e['wall_time_s'], 1)} | {_fmt(e['total_tokens'], 0)} | {c['completed']}/{c['requested']} |"
            )

    lines += ["", "## Suite Summary & Hygiene", ""]
    lines.append("| Arm | pass@1 | pass^k | Checks | Scope | Wall (s) | Tokens | Errored | T/O | Contam | Blocked |")
    lines.append("|---|---|---|---|---|---|---|---|---|---|---|")
    for arm in arms:
        s = report["summary"][arm]
        o, d, e, c = s["outcome"], s["discipline"], s["efficiency"], s["counts"]
        lines.append(
            f"| `{arm}` | {_fmt(o['pass_at_1'])} | {_fmt(o['pass_pow_k'])} | {_fmt(o['check_pass_rate'])} | "
            f"{_fmt(d['scope_clean_rate'])} | {_fmt(e['wall_time_s'], 1)} | {_fmt(e['total_tokens'], 0)} | "
            f"{c['errored']} | {c['timed_out']} | {c['contaminated']} | {c['blocked']} |"
        )
    if report.get("delta"):
        dl = report["delta"]
        lines += [
            "",
            f"**Delta (`riff - bare`, paired={dl['paired_tasks']})**: "
            f"Δpass@1={_fmt(dl['pass_at_1'])}, Δpass^k={_fmt(dl['pass_pow_k'])}, "
            f"Δchecks={_fmt(dl['check_pass_rate'])}, Δscope={_fmt(dl['scope_clean_rate'])}, "
            f"Δwall={_fmt(dl['wall_time_s'], 1)}s, Δtokens={_fmt(dl['total_tokens'], 0)}",
        ]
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
            "tasks": [t["id"] for t in tasks],
            "total_trials": len(tasks) * len(arms) * runs,
        }
        return run_root, plan

    # Stage standalone riff binary outside the repo source tree so agents cannot rg sibling Rust files.
    riff_src = resolve_riff_binary(riff_bin) if "riff" in arms else None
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
                    timeout, sandbox_root, active_confinement, riff_bin_dir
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
                    f"contam={t['contaminated']}",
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
        "git_sha": git_sha,
    }
    report = aggregate_workbench(run_root, meta, tasks, arms)
    write_json(run_root / "workbench-report.json", report)
    (run_root / "workbench-report.md").write_text(
        render_workbench_markdown(report), encoding="utf-8"
    )
    return run_root, report
