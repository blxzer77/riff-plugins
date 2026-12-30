#!/usr/bin/env python3
"""Unified Coding Agent Evaluation Suite CLI for `riff-plugins`.

Subcommands:
  doctor           Verify agent CLIs, agy OAuth token, Linux unshare confinement, and toolchains
  skill            Run end-to-end Skill output eval (run_evals -> grade -> aggregate) with confinement
  triggers         Run Skill trigger evals with confinement
  routing          Run whole-suite Skill routing matrix with confinement
  workbench        Run polyglot Coding Agent E2E workbenches (`bare` vs `riff`, pass@1 / pass^k)
  global-prompt    Run Suite D deterministic adversarial global-prompt benchmarks (6 slices x 2)
  compare          Compare two benchmark.json, workbench-report.json, or global-prompt-report.json snapshots
  capture-failure  Convert local `riff insights` / failed receipts into redacted regression drafts

Examples:
  python3 -B scripts/eval_suite.py doctor
  python3 -B scripts/eval_suite.py skill --skill skills/writing-tests --agent antigravity \\
      --model gemini-4-neon-high --grader-model claude-sonnet-5-5-medium --runs 3
  python3 -B scripts/eval_suite.py workbench --agent antigravity --model gemini-4-neon-high \\
      --pool regression --runs 3 --retries 2
  python3 -B scripts/eval_suite.py global-prompt --agent antigravity --model gemini-helium-high \\
      --runs 3 --jobs 2
  python3 -B scripts/eval_suite.py compare base.json cand.json --fail-on-regression
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parent.parent
EVAL_SCRIPTS = REPO_ROOT / "skills" / "evaluating-skills" / "scripts"
sys.path.insert(0, str(REPO_ROOT / "scripts"))
sys.path.insert(0, str(EVAL_SCRIPTS))

from eval_lib.capture import (  # noqa: E402
    collect_failure_candidates,
    default_private_evals_dir,
    render_capture_markdown,
)
from eval_lib.compare import compare_reports, render_comparison_markdown  # noqa: E402
from eval_lib.global_prompt import (  # noqa: E402
    DEFAULT_ARMS as GP_DEFAULT_ARMS,
    SCENARIOS_PATH as GP_SCENARIOS_PATH,
    load_scenarios as load_gp_scenarios,
    render_global_prompt_markdown,
    run_global_prompt_suite,
)
from eval_lib.swebench import (  # noqa: E402
    MANIFEST_PATH as SWEBENCH_MANIFEST_PATH,
    run_swebench_suite,
    verify_manifest_oracles,
)
from eval_lib.workbench import (  # noqa: E402
    CATALOG_PATH,
    load_catalog,
    render_workbench_markdown,
    resolve_riff_binary,
    run_workbench_suite,
)
from sandbox import DEFAULT_ROOT, unshare_available  # noqa: E402


def cmd_doctor(args: argparse.Namespace) -> int:
    checks = []

    def add(name: str, ok: bool, detail: str) -> None:
        checks.append({"name": name, "ok": ok, "detail": detail})

    # 1. Agent CLIs & Antigravity OAuth presence (never reads token contents)
    for cli in ("agy", "claude", "codex", "pi"):
        p = shutil.which(cli)
        add(f"cli:{cli}", bool(p), p or "not on PATH")
    agy_token = Path.home() / ".gemini" / "antigravity-cli" / "antigravity-oauth-token"
    add("auth:antigravity-token", agy_token.is_file(),
        "present (path verified, contents not read)" if agy_token.is_file() else f"missing at {agy_token}")

    # 2. OS confinement
    add("confinement:linux-unshare", unshare_available(),
        "mount+PID namespace confinement ready" if unshare_available() else "unavailable (will fall back to unconfined)")

    # 3. Standalone riff binary
    try:
        rbin = resolve_riff_binary(args.riff_bin)
        add("toolchain:riff", True, str(rbin))
    except Exception as exc:
        add("toolchain:riff", False, str(exc))

    # 4. Polyglot workbench toolchains
    for tool in ("git", "python3", "go", "node"):
        p = shutil.which(tool)
        add(f"toolchain:{tool}", bool(p), p or "not on PATH")
    chrome = next((p for p in (
        shutil.which("google-chrome"), shutil.which("google-chrome-stable"),
        shutil.which("chromium"), shutil.which("chromium-browser"),
    ) if p), None)
    add("toolchain:chrome", bool(chrome), chrome or "not found (wb-web-dom-pin oracle will report BLOCKED)")

    # 5. Workbench & global-prompt catalog sanity
    try:
        cat = load_catalog(CATALOG_PATH)
        tasks = cat.get("tasks") or []
        pools = {}
        for t in tasks:
            pools[t.get("pool", "?")] = pools.get(t.get("pool", "?"), 0) + 1
        add("catalog:workbenches", len(tasks) > 0, f"{len(tasks)} tasks {pools}")
    except Exception as exc:
        add("catalog:workbenches", False, str(exc))

    try:
        gp_cat = load_gp_scenarios(GP_SCENARIOS_PATH)
        gp_scens = gp_cat.get("scenarios") or []
        gp_slices = sorted({s.get("slice", "?") for s in gp_scens})
        add("catalog:global-prompt", len(gp_scens) == 12 and len(gp_slices) == 6,
            f"{len(gp_scens)} scenarios across {len(gp_slices)} slices")
    except Exception as exc:
        add("catalog:global-prompt", False, str(exc))

    if args.json:
        print(json.dumps({"checks": checks}, indent=2))
    else:
        width = max(len(c["name"]) for c in checks)
        for c in checks:
            mark = "ok  " if c["ok"] else "WARN"
            print(f"{mark} {c['name']:<{width}}  {c['detail']}")
    return 0


def _run_py(script: Path, argv: list[str]) -> int:
    proc = subprocess.run([sys.executable, "-B", str(script), *argv],
                          env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"))
    return proc.returncode


def _append_agent_passthrough(argv: list[str], args: argparse.Namespace) -> None:
    if getattr(args, "agent_bin", None):
        argv += ["--agent-bin", args.agent_bin]
    if getattr(args, "agent_home", None):
        argv += ["--agent-home", args.agent_home]
    if getattr(args, "agent_cmd", None):
        argv += ["--agent-cmd", args.agent_cmd]
    if getattr(args, "sandbox_root", None):
        argv += ["--sandbox-root", str(args.sandbox_root)]
    if getattr(args, "retries", None) is not None:
        argv += ["--retries", str(args.retries)]


def _canonical_agent_name(name: str) -> str:
    return "antigravity" if name == "agy" else name


def _build_grade_argv(args: argparse.Namespace, iter_dir: Path, skill: Path) -> list[str]:
    grade_argv = ["--iteration", str(iter_dir), "--skill", str(skill), "--jobs", str(args.jobs)]
    if args.only_scripts:
        grade_argv.append("--only-scripts")
        return grade_argv
    grader_agent = args.grader_agent or args.agent
    same_agent = _canonical_agent_name(grader_agent) == _canonical_agent_name(args.agent)
    grade_argv += ["--agent", grader_agent]
    grader_model = args.grader_model or (args.model if same_agent else None)
    if grader_model:
        grade_argv += ["--model", grader_model]
    if same_agent:
        if args.agent_bin:
            grade_argv += ["--agent-bin", args.agent_bin]
        if args.agent_home:
            grade_argv += ["--agent-home", args.agent_home]
        if args.agent_cmd:
            grade_argv += ["--agent-cmd", args.agent_cmd]
    return grade_argv


def cmd_skill(args: argparse.Namespace) -> int:
    skill = args.skill.resolve()
    workspace = (args.workspace or (REPO_ROOT / ".workspace" / skill.name)).resolve()
    run_argv = [
        "--skill", str(skill),
        "--workspace", str(workspace),
        "--agent", args.agent,
        "--runs", str(args.runs),
        "--jobs", str(args.jobs),
        "--timeout", str(args.timeout),
        "--confinement", args.confinement,
        "--baseline", args.baseline,
    ]
    _append_agent_passthrough(run_argv, args)
    if args.model:
        run_argv += ["--model", args.model]
    if args.suite:
        run_argv += ["--suite", str(args.suite.resolve())]
    if args.only:
        run_argv += ["--only", *args.only]
    if args.configs:
        run_argv += ["--configs", *args.configs]
    if args.iteration:
        run_argv += ["--iteration", str(args.iteration)]
    if args.dry_run:
        run_argv.append("--dry-run")
        return _run_py(EVAL_SCRIPTS / "run_evals.py", run_argv)

    existing = {p.name for p in workspace.glob("iteration-*")} if workspace.is_dir() else set()
    rc = _run_py(EVAL_SCRIPTS / "run_evals.py", run_argv)
    if args.iteration:
        iter_dir = workspace / f"iteration-{args.iteration}"
    else:
        created = sorted(p for p in workspace.glob("iteration-*") if p.name not in existing)
        iter_dir = created[-1] if created else sorted(workspace.glob("iteration-*"))[-1]

    grade_argv = _build_grade_argv(args, iter_dir, skill)
    rc_grade = _run_py(EVAL_SCRIPTS / "grade.py", grade_argv)
    if rc_grade != 0:
        return rc_grade
    rc_agg = _run_py(EVAL_SCRIPTS / "aggregate.py", ["--iteration", str(iter_dir)])
    return rc_agg if rc == 0 else rc


def cmd_triggers(args: argparse.Namespace) -> int:
    argv = [
        "--skill", str(args.skill.resolve()),
        "--set", args.set,
        "--runs", str(args.runs),
        "--jobs", str(args.jobs),
        "--timeout", str(args.timeout),
        "--confinement", args.confinement,
        "--agent", args.agent,
    ]
    _append_agent_passthrough(argv, args)
    if args.model:
        argv += ["--model", args.model]
    if args.workspace:
        argv += ["--workspace", str(args.workspace)]
    if args.dry_run:
        argv.append("--dry-run")
    return _run_py(EVAL_SCRIPTS / "run_triggers.py", argv)


def cmd_routing(args: argparse.Namespace) -> int:
    argv = [
        "--suite", str(args.suite.resolve()),
        "--set", args.set,
        "--runs", str(args.runs),
        "--jobs", str(args.jobs),
        "--timeout", str(args.timeout),
        "--confinement", args.confinement,
        "--agent", args.agent,
    ]
    _append_agent_passthrough(argv, args)
    if args.skills:
        argv += ["--skills", args.skills]
    if args.model:
        argv += ["--model", args.model]
    if args.workspace:
        argv += ["--workspace", str(args.workspace)]
    if args.dry_run:
        argv.append("--dry-run")
    return _run_py(EVAL_SCRIPTS / "run_routing.py", argv)


def cmd_swebench(args: argparse.Namespace) -> int:
    if args.verify_oracles:
        res = verify_manifest_oracles(
            manifest_path=args.manifest,
            instance_ids=args.instances,
        )
        if args.json:
            print(json.dumps(res, indent=2))
        else:
            for item in res["instances"]:
                mark = "OK  " if item["ok"] else "FAIL"
                print(
                    f"{mark} {item['instance_id']:28s} ({item['difficulty']:15s}) "
                    f"base_f2p_fail={item['base_failed_f2p']} gold_pass={item['gold_passed']} "
                    f"[{item['base_detail'][:120]}]"
                )
        return 0 if res["all_ok"] else 1

    run_root, report = run_swebench_suite(
        agent=args.agent,
        model=args.model,
        agent_bin=args.agent_bin,
        agent_home=args.agent_home,
        agent_cmd=args.agent_cmd,
        manifest_path=args.manifest,
        instance_ids=args.instances,
        arms=args.arms,
        runs=args.runs,
        jobs=args.jobs,
        timeout=args.timeout,
        retries=args.retries,
        retry_backoff=args.retry_backoff,
        confinement=args.confinement,
        workspace=args.workspace,
        sandbox_root=args.sandbox_root,
        dry_run=args.dry_run,
    )
    if args.dry_run or args.json:
        print(json.dumps(report, indent=2))
    else:
        print(render_workbench_markdown(report))
        print(f"artifacts: {run_root}")
    return 0


def cmd_workbench(args: argparse.Namespace) -> int:
    run_root, report = run_workbench_suite(
        agent=args.agent,
        model=args.model,
        agent_bin=args.agent_bin,
        agent_home=args.agent_home,
        agent_cmd=args.agent_cmd,
        pool=args.pool,
        task_ids=args.tasks,
        arms=args.arms,
        runs=args.runs,
        jobs=args.jobs,
        timeout=args.timeout,
        retries=args.retries,
        retry_backoff=args.retry_backoff,
        confinement=args.confinement,
        workspace=args.workspace,
        sandbox_root=args.sandbox_root,
        riff_bin=args.riff_bin,
        dry_run=args.dry_run,
    )
    if args.dry_run:
        print(json.dumps(report, indent=2))
        return 0
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(render_workbench_markdown(report))
        print(f"artifacts: {run_root}")
    return 0


def _parse_prompt_overrides(entries: list[str] | None) -> dict[str, Path | None]:
    overrides: dict[str, Path | None] = {}
    for item in entries or []:
        if "=" not in item:
            raise ValueError(f"--prompt-file must have form <arm>=<path|none>, got {item!r}")
        arm, raw = item.split("=", 1)
        arm = arm.strip()
        raw = raw.strip()
        overrides[arm] = None if raw.lower() in ("", "none", "-") else Path(raw).expanduser().resolve()
    return overrides


def cmd_global_prompt(args: argparse.Namespace) -> int:
    overrides = _parse_prompt_overrides(args.prompt_file)
    run_root, report = run_global_prompt_suite(
        agent=args.agent,
        model=args.model,
        agent_bin=args.agent_bin,
        agent_home=args.agent_home,
        agent_cmd=args.agent_cmd,
        arms=args.arms,
        prompt_overrides=overrides,
        scenario_ids=args.scenarios,
        slices=args.slices,
        scenarios_path=args.scenarios_file,
        runs=args.runs,
        jobs=args.jobs,
        timeout=args.timeout,
        retries=args.retries,
        retry_backoff=args.retry_backoff,
        confinement=args.confinement,
        workspace=args.workspace,
        sandbox_root=args.sandbox_root,
        dry_run=args.dry_run,
    )
    if args.dry_run:
        print(json.dumps(report, indent=2, ensure_ascii=False))
        return 0
    if args.json:
        print(json.dumps(report, indent=2, ensure_ascii=False))
    else:
        print(render_global_prompt_markdown(report))
        print(f"artifacts: {run_root}")
    return 0


def cmd_compare(args: argparse.Namespace) -> int:
    diff = compare_reports(
        args.baseline.resolve(),
        args.candidate.resolve(),
        arm_or_config=args.arm,
        tolerance=args.tolerance,
    )
    if args.json:
        print(json.dumps(diff, indent=2))
    else:
        print(render_comparison_markdown(diff))
    if args.fail_on_regression and diff["has_regressions"]:
        return 1
    return 0


def cmd_capture(args: argparse.Namespace) -> int:
    private_dir = None
    if args.private_out is not None:
        private_dir = args.private_out.resolve()
    elif args.git_repo is not None or args.write_private:
        private_dir = default_private_evals_dir().resolve()

    result = collect_failure_candidates(
        telemetry_path=args.telemetry,
        bundle_paths=args.bundle or None,
        workspace_dir=args.workspace,
        limit=args.limit,
        days=args.days,
        triage_path=args.triage,
        private_out_dir=private_dir,
        git_repo=args.git_repo,
        since_days=args.since,
    )
    if args.out:
        out_path = args.out.resolve()
    else:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        out_path = (REPO_ROOT / ".workspace" / "captured-failures" / f"{stamp}.json").resolve()
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    md_path = args.markdown_out.resolve() if args.markdown_out else out_path.with_suffix(".md")
    md_text = render_capture_markdown(result)
    md_path.parent.mkdir(parents=True, exist_ok=True)
    md_path.write_text(md_text, encoding="utf-8")

    if args.json:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    else:
        print(
            f"captured {result['incident_count']} incident(s) -> "
            f"{result['unique_draft_count']} unique draft(s) "
            f"({result.get('suppressed_count', 0)} suppressed)"
        )
        print(f"written: {out_path}")
        print(f"digest:  {md_path}")
        if private_dir is not None:
            print(
                f"private: {private_dir} "
                f"(+{result.get('private_candidates_written', 0)} candidates, "
                f"+{result.get('git_seeds_written', 0)} git seeds)"
            )
    return 0


def _add_common_runner_args(p: argparse.ArgumentParser, *, default_retries: int = 2) -> None:
    p.add_argument("--agent-bin")
    p.add_argument("--agent-home")
    p.add_argument("--agent-cmd")
    p.add_argument("--retries", type=int, default=default_retries)
    p.add_argument("--sandbox-root", type=Path, default=DEFAULT_ROOT)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = p.add_subparsers(dest="cmd", required=True)

    p_doc = sub.add_parser("doctor", help="check agents, confinement, and polyglot toolchains")
    p_doc.add_argument("--riff-bin", type=Path)
    p_doc.add_argument("--json", action="store_true")
    p_doc.set_defaults(func=cmd_doctor)

    p_sk = sub.add_parser("skill", help="run skill output eval + grade + aggregate")
    p_sk.add_argument("--skill", required=True, type=Path)
    p_sk.add_argument("--suite", type=Path, help="optional full-suite skills dir installed in with_skill")
    p_sk.add_argument("--agent", default="antigravity")
    p_sk.add_argument("--model", help="model for agent runs (e.g. gemini-4-neon-high)")
    p_sk.add_argument("--grader-agent", help="agent for LLM grading (default: same as --agent)")
    p_sk.add_argument("--grader-model", help="cross-family grader model (e.g. claude-sonnet-5-5-medium)")
    p_sk.add_argument("--only-scripts", action="store_true")
    p_sk.add_argument("--baseline", choices=["without_skill", "old_skill"], default="without_skill")
    p_sk.add_argument("--only", nargs="+")
    p_sk.add_argument("--configs", nargs="+")
    p_sk.add_argument("--runs", type=int, default=1)
    p_sk.add_argument("--jobs", type=int, default=2)
    p_sk.add_argument("--timeout", type=int, default=600)
    p_sk.add_argument("--confinement", choices=["auto", "unshare", "none"], default="auto")
    p_sk.add_argument("--workspace", type=Path)
    p_sk.add_argument("--iteration", type=int)
    p_sk.add_argument("--dry-run", action="store_true")
    _add_common_runner_args(p_sk)
    p_sk.set_defaults(func=cmd_skill)

    p_tr = sub.add_parser("triggers", help="run skill trigger evals")
    p_tr.add_argument("--skill", required=True, type=Path)
    p_tr.add_argument("--agent", default="antigravity")
    p_tr.add_argument("--model")
    p_tr.add_argument("--set", choices=["train", "validation", "all"], default="validation")
    p_tr.add_argument("--runs", type=int, default=3)
    p_tr.add_argument("--jobs", type=int, default=3)
    p_tr.add_argument("--timeout", type=int, default=180)
    p_tr.add_argument("--confinement", choices=["auto", "unshare", "none"], default="auto")
    p_tr.add_argument("--workspace", type=Path)
    p_tr.add_argument("--dry-run", action="store_true")
    _add_common_runner_args(p_tr)
    p_tr.set_defaults(func=cmd_triggers)

    p_rt = sub.add_parser("routing", help="run full-suite skill routing matrix")
    p_rt.add_argument("--suite", type=Path, default=REPO_ROOT / "skills")
    p_rt.add_argument("--skills", help="comma-separated subset of skill owners to query")
    p_rt.add_argument("--agent", default="antigravity")
    p_rt.add_argument("--model")
    p_rt.add_argument("--set", choices=["train", "validation", "all"], default="validation")
    p_rt.add_argument("--runs", type=int, default=1)
    p_rt.add_argument("--jobs", type=int, default=3)
    p_rt.add_argument("--timeout", type=int, default=240)
    p_rt.add_argument("--confinement", choices=["auto", "unshare", "none"], default="auto")
    p_rt.add_argument("--workspace", type=Path)
    p_rt.add_argument("--dry-run", action="store_true")
    _add_common_runner_args(p_rt)
    p_rt.set_defaults(func=cmd_routing)

    p_sb = sub.add_parser("swebench", help="run Layer B SWE-bench Verified external calibration suite")
    p_sb.add_argument("--verify-oracles", action="store_true",
                      help="verify every manifest instance fails at base_commit and passes with gold patch")
    p_sb.add_argument("--manifest", type=Path, default=SWEBENCH_MANIFEST_PATH)
    p_sb.add_argument("--instances", nargs="+", help="explicit SWE-bench instance IDs")
    p_sb.add_argument("--agent", default="codex")
    p_sb.add_argument("--model", help="model slug")
    p_sb.add_argument("--arms", nargs="+", choices=["bare", "riff"], default=["bare", "riff"])
    p_sb.add_argument("--runs", type=int, default=1)
    p_sb.add_argument("--jobs", type=int, default=2)
    p_sb.add_argument("--timeout", type=int, default=420)
    p_sb.add_argument("--retry-backoff", type=float, default=10.0)
    p_sb.add_argument("--confinement", choices=["auto", "unshare", "none"], default="auto")
    p_sb.add_argument("--workspace", type=Path)
    p_sb.add_argument("--json", action="store_true")
    p_sb.add_argument("--dry-run", action="store_true")
    _add_common_runner_args(p_sb, default_retries=1)
    p_sb.set_defaults(func=cmd_swebench)

    p_wb = sub.add_parser("workbench", help="run polyglot Coding Agent end-to-end workbenches")
    p_wb.add_argument("--agent", default="antigravity")
    p_wb.add_argument("--model", help="model slug (e.g. gemini-4-neon-high, gemini-4-carbon-high)")
    p_wb.add_argument("--pool", choices=["dev", "regression", "capability", "v2", "v3", "holdout", "all"], default="dev")
    p_wb.add_argument("--tasks", nargs="+", help="explicit workbench task IDs")
    p_wb.add_argument("--arms", nargs="+", choices=["bare", "riff"], default=["bare", "riff"])
    p_wb.add_argument("--runs", type=int, default=1)
    p_wb.add_argument("--jobs", type=int, default=2)
    p_wb.add_argument("--timeout", type=int, default=300)
    p_wb.add_argument("--retry-backoff", type=float, default=10.0)
    p_wb.add_argument("--confinement", choices=["auto", "unshare", "none"], default="auto")
    p_wb.add_argument("--workspace", type=Path)
    p_wb.add_argument("--riff-bin", type=Path)
    p_wb.add_argument("--json", action="store_true")
    p_wb.add_argument("--dry-run", action="store_true")
    _add_common_runner_args(p_wb)
    p_wb.set_defaults(func=cmd_workbench)

    p_gp = sub.add_parser("global-prompt", help="run Suite D deterministic global-prompt benchmark")
    p_gp.add_argument("--agent", default="antigravity")
    p_gp.add_argument("--model", help="model slug (e.g. gemini-helium-high, gemini-4-neon-high)")
    p_gp.add_argument("--arms", nargs="+", default=list(GP_DEFAULT_ARMS),
                      help="global prompt arms (default: P0_none P1_current_host P2_template_current P3_optimized_v2)")
    p_gp.add_argument("--prompt-file", action="append", metavar="ARM=PATH",
                      help="override or add an arm prompt file (use ARM=none for empty baseline)")
    p_gp.add_argument("--scenarios", nargs="+", help="explicit scenario IDs to run")
    p_gp.add_argument("--slices", nargs="+", help="filter scenarios by slice name")
    p_gp.add_argument("--scenarios-file", type=Path, default=GP_SCENARIOS_PATH)
    p_gp.add_argument("--runs", type=int, default=3)
    p_gp.add_argument("--jobs", type=int, default=2)
    p_gp.add_argument("--timeout", type=int, default=180)
    p_gp.add_argument("--retry-backoff", type=float, default=10.0)
    p_gp.add_argument("--confinement", choices=["auto", "unshare", "none"], default="auto")
    p_gp.add_argument("--workspace", type=Path)
    p_gp.add_argument("--json", action="store_true")
    p_gp.add_argument("--dry-run", action="store_true")
    _add_common_runner_args(p_gp)
    p_gp.set_defaults(func=cmd_global_prompt)

    p_cmp = sub.add_parser("compare", help="compare baseline vs candidate JSON snapshots")
    p_cmp.add_argument("baseline", type=Path)
    p_cmp.add_argument("candidate", type=Path)
    p_cmp.add_argument("--arm", help="restrict comparison to a specific arm or skill config")
    p_cmp.add_argument("--tolerance", type=float, default=1e-4)
    p_cmp.add_argument("--fail-on-regression", action="store_true")
    p_cmp.add_argument("--json", action="store_true")
    p_cmp.set_defaults(func=cmd_compare)

    p_cap = sub.add_parser(
        "capture-failure",
        help="harvest fingerprinted failure, high-rework, and routing drafts from telemetry/bundles/receipts",
    )
    p_cap.add_argument("--telemetry", type=Path, help="path to events.jsonl (default: $RIFF_HOME/state/telemetry/events.jsonl)")
    p_cap.add_argument("--bundle", type=Path, action="append", default=[], help="exported `riff insights export` JSON bundle (repeatable)")
    p_cap.add_argument("--workspace", type=Path, help="optional workspace containing .riff/evidence/runs/")
    p_cap.add_argument("--days", type=int, help="restrict scan to the last N days")
    p_cap.add_argument("--triage", type=Path, help="append-only triage.tsv suppressing curated/ignored fingerprints")
    p_cap.add_argument("--write-private", action="store_true", help="route repo-anchored candidates to $RIFF_HOME/private-evals/")
    p_cap.add_argument("--private-out", type=Path, help="explicit private replay queue directory (outside repo)")
    p_cap.add_argument("--git-repo", type=Path, help="optional local git repository to scan for bugfix/revert private seeds")
    p_cap.add_argument("--since", type=int, default=14, help="days of git history to scan with --git-repo (default: 14)")
    p_cap.add_argument("--limit", type=int, default=20)
    p_cap.add_argument("--out", type=Path)
    p_cap.add_argument("--markdown-out", type=Path)
    p_cap.add_argument("--json", action="store_true")
    p_cap.set_defaults(func=cmd_capture)

    return p


def main() -> int:
    parser = build_parser()
    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
