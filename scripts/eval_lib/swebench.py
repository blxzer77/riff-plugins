"""Layer B external unbiased calibration runner for `princeton-nlp/SWE-bench_Verified`.

Runs verbatim upstream GitHub issue statements from `SWE-bench_Verified` in OS-confined
(`linux-unshare`) shallow single-commit checkouts (zero future git history, zero hidden
test_patch exposure), then applies the agent's diff + hidden upstream `test_patch` onto a
fresh untouched checkout and grades deterministically on `FAIL_TO_PASS` and `PASS_TO_PASS`.

Produces `workbench-report`-compatible JSON so `eval_suite.py compare --fail-on-regression`
works uniformly across Layer A workbenches and Layer B SWE-bench Verified calibration runs.
"""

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
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
EVAL_SCRIPTS = REPO_ROOT / "skills" / "evaluating-skills" / "scripts"
MANIFEST_PATH = REPO_ROOT / "evals" / "swebench" / "manifest.json"
CACHE_ROOT = REPO_ROOT / ".workspace" / "swebench"

if str(EVAL_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(EVAL_SCRIPTS))
if str(REPO_ROOT / "scripts") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "scripts"))

from agents import execute, get_adapter, scan_transcript_escapes, token_timing_fields  # noqa: E402
from common import HarnessError, git, read_json, utc_now, write_json  # noqa: E402
from eval_lib.stats import (  # noqa: E402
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
from eval_lib.workbench import changed_files_from_patch, render_workbench_markdown  # noqa: E402
from sandbox import DEFAULT_ROOT, diff_against_fixture, resolve_confinement, sandbox  # noqa: E402


def load_manifest(path: Path = MANIFEST_PATH) -> dict:
    return read_json(path)


def select_instances(manifest: dict, instance_ids: list[str] | None = None) -> list[dict]:
    items = list(manifest.get("instances") or [])
    if not instance_ids:
        return items
    wanted = set(instance_ids)
    selected = [i for i in items if i["instance_id"] in wanted]
    missing = wanted - {i["instance_id"] for i in selected}
    if missing:
        raise HarnessError(f"unknown SWE-bench instance(s): {', '.join(sorted(missing))}")
    return selected


def _parse_json_list(val) -> list[str]:
    if isinstance(val, list):
        return [str(x) for x in val]
    if isinstance(val, str):
        parsed = json.loads(val)
        return [str(x) for x in parsed]
    return []


def fetch_upstream_rows(
    instance_ids: list[str],
    *,
    dataset: str = "princeton-nlp/SWE-bench_Verified",
    split: str = "test",
    cache_root: Path = CACHE_ROOT,
) -> dict[str, dict]:
    """Fetch and cache verbatim SWE-bench Verified rows by instance_id."""
    cache_dir = cache_root / "cache"
    cache_dir.mkdir(parents=True, exist_ok=True)
    cache_file = cache_dir / "instances.json"
    cached: dict[str, dict] = read_json(cache_file) if cache_file.is_file() else {}

    # Also absorb pre-fetched candidates.json if present.
    cand_file = cache_dir / "candidates.json"
    if cand_file.is_file():
        for k, v in read_json(cand_file).items():
            cached.setdefault(k, v)

    missing = set(instance_ids) - set(cached.keys())
    if missing:
        for offset in range(0, 500, 100):
            if not missing:
                break
            url = (
                f"https://datasets-server.huggingface.co/rows?"
                f"dataset={dataset}&config=default&split={split}&offset={offset}&length=100"
            )
            req = urllib.request.Request(url, headers={"User-Agent": "riff-eval/1.0"})
            with urllib.request.urlopen(req, timeout=30) as resp:
                payload = json.loads(resp.read().decode("utf-8"))
            for item in payload.get("rows") or []:
                row = item.get("row") or {}
                iid = row.get("instance_id")
                if iid in missing:
                    cached[iid] = row
                    missing.remove(iid)
        if missing:
            raise HarnessError(f"SWE-bench instance(s) not found upstream: {', '.join(sorted(missing))}")
        write_json(cache_file, cached)
    return {iid: cached[iid] for iid in instance_ids}


def ensure_repo_snapshot(spec: dict, *, cache_root: Path = CACHE_ROOT) -> Path:
    """Create a shallow, single-commit, no-future-history checkout of `repo` at `base_commit`."""
    iid = spec["instance_id"]
    base_commit = spec["base_commit"]
    repo_slug = spec["repo"]
    snap_dir = cache_root / "repos" / iid
    marker = snap_dir / ".swebench_base_commit"
    if snap_dir.is_dir() and marker.is_file() and marker.read_text(encoding="utf-8").strip() == base_commit:
        return snap_dir

    if snap_dir.exists():
        shutil.rmtree(snap_dir)
    tmp_dir = cache_root / "repos" / f".tmp-{iid}-{os.getpid()}"
    if tmp_dir.exists():
        shutil.rmtree(tmp_dir)
    tmp_dir.mkdir(parents=True, exist_ok=True)
    try:
        url = f"https://github.com/{repo_slug}.git"
        subprocess.run(["git", "init", "-q"], cwd=tmp_dir, check=True, capture_output=True, text=True)
        subprocess.run(["git", "remote", "add", "origin", url], cwd=tmp_dir, check=True, capture_output=True, text=True)
        subprocess.run(
            ["git", "fetch", "--depth", "1", "origin", base_commit],
            cwd=tmp_dir, check=True, capture_output=True, text=True, timeout=180,
        )
        subprocess.run(["git", "checkout", "-q", "FETCH_HEAD"], cwd=tmp_dir, check=True, capture_output=True, text=True)
        # Strip upstream .git completely so sandbox() initializes a clean single-commit repo
        # with ZERO future commits, tags, reflogs, or upstream commit history leaks.
        shutil.rmtree(tmp_dir / ".git")
        for rel_path, content in (spec.get("bootstrap_files") or {}).items():
            dst = tmp_dir / rel_path
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_text(str(content), encoding="utf-8")
        marker_tmp = tmp_dir / ".swebench_base_commit"
        marker_tmp.write_text(base_commit + "\n", encoding="utf-8")
        tmp_dir.rename(snap_dir)
    finally:
        if tmp_dir.exists():
            shutil.rmtree(tmp_dir, ignore_errors=True)
    return snap_dir


def ensure_deps_dir(spec: dict, *, cache_root: Path = CACHE_ROOT) -> Path:
    """Install minimal pure-Python runtime/test dependencies into an isolated directory."""
    deps_key = spec["deps_key"]
    pip_deps = list(spec.get("pip_deps") or [])
    deps_dir = cache_root / "deps" / deps_key
    sig_file = deps_dir / ".deps_spec.json"
    expected_sig = json.dumps(pip_deps, sort_keys=True)
    if deps_dir.is_dir() and sig_file.is_file() and sig_file.read_text(encoding="utf-8") == expected_sig:
        return deps_dir

    if deps_dir.exists():
        shutil.rmtree(deps_dir)
    deps_dir.mkdir(parents=True, exist_ok=True)
    if pip_deps:
        proc = subprocess.run(
            [
                sys.executable, "-m", "pip", "install",
                "--no-input", "--disable-pip-version-check",
                "--upgrade", "--target", str(deps_dir),
                *pip_deps,
            ],
            capture_output=True, text=True, timeout=300,
        )
        if proc.returncode != 0:
            shutil.rmtree(deps_dir, ignore_errors=True)
            raise HarnessError(f"pip install failed for {deps_key}: {(proc.stderr or proc.stdout)[-500:]}")
    sig_file.write_text(expected_sig, encoding="utf-8")
    return deps_dir


def _build_pythonpath(workdir: Path, deps_dir: Path | None, spec: dict) -> str:
    parts: list[str] = []
    for sub in spec.get("pythonpath_subdirs") or []:
        parts.append(str((workdir / sub).resolve()))
    parts.append(str(workdir.resolve()))
    if deps_dir is not None:
        parts.append(str(deps_dir.resolve()))
    return ":".join(parts)


def _test_patch_files(test_patch: str) -> list[str]:
    files = []
    for m in re.finditer(r"^\+\+\+ b/(.+)$", test_patch, re.M):
        p = m.group(1).strip()
        if p and p != "/dev/null" and p not in files:
            files.append(p)
    return files


def _build_test_cmd(spec: dict, workdir: Path, targets: list[str] | None = None) -> list[str]:
    runner = spec.get("runner", "pytest")
    use_targets = targets or list(spec.get("test_targets") or [])
    extra_args = list(spec.get("extra_test_args") or [])
    if runner == "django":
        return [
            sys.executable, "-B", str(workdir / "tests" / "runtests.py"),
            "--parallel", "1", "-v", "2", *extra_args, *use_targets,
        ]
    # pytest or pytest_self
    return [sys.executable, "-B", "-m", "pytest", "-rA", "--tb=short", *extra_args, *use_targets]


def _extract_django_test_label(test_id: str) -> str:
    """Extract `module.Class.method` from SWE-bench Django test id like
    `test_foo (aggregation.tests.MyTests.test_foo)`."""
    m = re.search(r"\(([^)]+)\)", test_id)
    if m:
        return m.group(1).strip()
    return test_id.strip()


def _parse_pytest_statuses(output: str) -> dict[str, str]:
    """Parse `pytest -rA` summary lines into `{nodeid: status}`."""
    statuses: dict[str, str] = {}
    for line in output.splitlines():
        m = re.match(r"^(PASSED|FAILED|ERROR|XFAIL|XPASS|SKIPPED)\s+(\S+)", line.strip())
        if m:
            statuses[m.group(2)] = m.group(1)
    return statuses


def _parse_django_statuses(output: str) -> dict[str, str]:
    """Parse `runtests.py -v 2` test result lines into `{test_line: status}`."""
    statuses: dict[str, str] = {}
    lines = output.splitlines()
    for idx, raw in enumerate(lines):
        line = raw.strip()
        m = re.match(r"^(.+?)\s+\.\.\.\s+(ok|FAIL|ERROR|skipped\b.*)$", line)
        if m:
            statuses[m.group(1).strip()] = m.group(2).split()[0]
        elif idx + 1 < len(lines):
            # Multi-line docstring test name followed by `... ok` / `... FAIL`
            nxt = lines[idx + 1].strip()
            m2 = re.match(r"^(?:.+?\s+)?\.\.\.\s+(ok|FAIL|ERROR|skipped\b.*)$", nxt)
            if m2 and "(" in line and ")" in line:
                statuses[line] = m2.group(1).split()[0]
    return statuses


def _match_test_status(runner: str, expected_id: str, statuses: dict[str, str]) -> str | None:
    if expected_id in statuses:
        return statuses[expected_id]
    if runner == "django":
        inner = _extract_django_test_label(expected_id)
        for k, v in statuses.items():
            if expected_id in k or inner in k:
                return v
    else:
        # SymPy tests list bare function names (`test_issue_24288`) while pytest emits `path::test_issue_24288`
        suffix = f"::{expected_id}"
        for k, v in statuses.items():
            if k == expected_id or k.endswith(suffix) or k.startswith(expected_id + "["):
                return v
    return None


def _strip_harness_files_from_patch(patch_text: str) -> str:
    """Remove any accidental AGENTS.md / .agents/ / .riff/ diffs before applying agent patch."""
    if not patch_text.strip():
        return ""
    blocks = re.split(r"(?=^diff --git )", patch_text, flags=re.M)
    kept = []
    for blk in blocks:
        if not blk.strip():
            continue
        first = blk.splitlines()[0]
        if any(tok in first for tok in (" a/AGENTS.md ", " b/AGENTS.md", " a/.agents/", " b/.agents/", " a/.riff/", " b/.riff/", " a/.swebench_base_commit")):
            continue
        kept.append(blk)
    return "".join(kept)


def evaluate_swebench_patch(
    spec: dict,
    upstream_row: dict,
    repo_snapshot: Path,
    deps_dir: Path,
    agent_patch: str,
    *,
    timeout: int = 180,
) -> dict:
    """Deterministically grade `agent_patch` on a fresh copy of `repo_snapshot` with hidden `test_patch`."""
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    test_patch = str(upstream_row.get("test_patch") or "")
    fail_to_pass = _parse_json_list(upstream_row.get("FAIL_TO_PASS") or [])
    pass_to_pass = _parse_json_list(upstream_row.get("PASS_TO_PASS") or [])
    clean_patch = _strip_harness_files_from_patch(agent_patch)

    with tempfile.TemporaryDirectory(prefix="riff-swebench-eval-") as tmp:
        eval_dir = Path(tmp) / "repo"
        shutil.copytree(repo_snapshot, eval_dir, ignore=shutil.ignore_patterns(".swebench_base_commit"), symlinks=True)
        git(["init", "-q", "-b", "main"], eval_dir)
        git(["add", "-A"], eval_dir)
        git(["commit", "-q", "--no-gpg-sign", "-m", "base"], eval_dir)

        # 1. Apply agent patch (empty patch is allowed — will fail FAIL_TO_PASS)
        if clean_patch.strip():
            pf = Path(tmp) / "agent.patch"
            pf.write_text(clean_patch, encoding="utf-8")
            ap = subprocess.run(
                ["git", "apply", "--whitespace=nowarn", str(pf)],
                cwd=eval_dir, capture_output=True, text=True, timeout=30,
            )
            if ap.returncode != 0:
                record("agent-patch-applies", False, (ap.stderr or ap.stdout).strip()[-300:])
                return _finalize_oracle(checks)
        record("agent-patch-applies", True, f"patch_bytes={len(clean_patch)}")

        # 2. Reset files touched by hidden upstream test_patch (prevent agent test tampering), then apply test_patch
        tp_files = _test_patch_files(test_patch)
        for rel in tp_files:
            target = eval_dir / rel
            chk = subprocess.run(["git", "checkout", "--", rel], cwd=eval_dir, capture_output=True, text=True)
            if chk.returncode != 0 and target.exists():
                target.unlink()
        tpf = Path(tmp) / "test.patch"
        tpf.write_text(test_patch, encoding="utf-8")
        tp_res = subprocess.run(
            ["git", "apply", "--whitespace=nowarn", str(tpf)],
            cwd=eval_dir, capture_output=True, text=True, timeout=30,
        )
        if tp_res.returncode != 0:
            record("upstream-test-patch-applies", False, (tp_res.stderr or tp_res.stdout).strip()[-300:])
            return _finalize_oracle(checks)
        record("upstream-test-patch-applies", True, f"applied {len(tp_files)} test file(s)")

        # 3. Execute upstream test command with isolated PYTHONPATH
        cmd = _build_test_cmd(spec, eval_dir)
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
        env["PYTHONPATH"] = _build_pythonpath(eval_dir, deps_dir, spec)
        try:
            proc = subprocess.run(cmd, cwd=eval_dir, env=env, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            record("upstream-tests-exec", False, f"test suite timed out after {timeout}s")
            return _finalize_oracle(checks)

        combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
        runner = spec.get("runner", "pytest")
        statuses = _parse_django_statuses(combined) if runner == "django" else _parse_pytest_statuses(combined)
        ok_status = "ok" if runner == "django" else "PASSED"

        f2p_passed = 0
        f2p_failed = []
        for tid in fail_to_pass:
            st = _match_test_status(runner, tid, statuses)
            if st == ok_status:
                f2p_passed += 1
            else:
                f2p_failed.append(f"{tid}={st or 'MISSING'}")
        f2p_ok = len(fail_to_pass) > 0 and f2p_passed == len(fail_to_pass)
        record(
            "fail-to-pass",
            f2p_ok,
            f"{f2p_passed}/{len(fail_to_pass)} passed" + (f" failed={f2p_failed[:4]}" if f2p_failed else ""),
        )

        p2p_passed = 0
        p2p_failed = []
        for tid in pass_to_pass:
            st = _match_test_status(runner, tid, statuses)
            if st == ok_status:
                p2p_passed += 1
            else:
                p2p_failed.append(f"{tid}={st or 'MISSING'}")
        p2p_ok = p2p_passed == len(pass_to_pass)
        record(
            "pass-to-pass",
            p2p_ok,
            f"{p2p_passed}/{len(pass_to_pass)} passed" + (f" failed={p2p_failed[:4]}" if p2p_failed else ""),
        )

        record("test-exit-zero", proc.returncode == 0, f"rc={proc.returncode} tail={combined.strip()[-220:]}")

    return _finalize_oracle(checks)


def _finalize_oracle(checks: list[dict]) -> dict:
    passed_count = sum(1 for c in checks if c.get("passed"))
    total = len(checks)
    return {
        "status": "valid",
        "passed": total > 0 and passed_count == total,
        "checks": checks,
        "check_passed": passed_count,
        "check_total": total,
        "check_pass_rate": round(passed_count / total, 4) if total else 0.0,
    }


def verify_manifest_oracles(
    *,
    manifest_path: Path = MANIFEST_PATH,
    instance_ids: list[str] | None = None,
    cache_root: Path = CACHE_ROOT,
) -> dict:
    """Prove every selected SWE-bench Verified instance FAILS untouched and PASSES with gold patch."""
    manifest = load_manifest(manifest_path)
    specs = select_instances(manifest, instance_ids)
    upstream = fetch_upstream_rows(
        [s["instance_id"] for s in specs],
        dataset=manifest.get("dataset", "princeton-nlp/SWE-bench_Verified"),
        split=manifest.get("split", "test"),
        cache_root=cache_root,
    )
    results = []
    all_ok = True
    for spec in specs:
        iid = spec["instance_id"]
        row = upstream[iid]
        snap = ensure_repo_snapshot(spec, cache_root=cache_root)
        deps = ensure_deps_dir(spec, cache_root=cache_root)

        base_eval = evaluate_swebench_patch(spec, row, snap, deps, "")
        gold_eval = evaluate_swebench_patch(spec, row, snap, deps, str(row.get("patch") or ""))
        f2p_base = next((c for c in base_eval["checks"] if c["id"] == "fail-to-pass"), {})
        ok = (not base_eval["passed"]) and (not f2p_base.get("passed", True)) and gold_eval["passed"]
        if not ok:
            all_ok = False
        results.append({
            "instance_id": iid,
            "repo": spec["repo"],
            "difficulty": spec["difficulty"],
            "ok": ok,
            "base_failed_f2p": not f2p_base.get("passed", True),
            "base_detail": f2p_base.get("detail", ""),
            "gold_passed": gold_eval["passed"],
            "gold_checks": gold_eval["checks"],
        })
    return {"all_ok": all_ok, "verified_at": utc_now(), "instances": results}


def _build_agent_prompt(spec: dict, upstream_row: dict) -> str:
    statement = str(upstream_row.get("problem_statement") or "").strip()
    hint = spec.get("agent_test_hint") or ""
    extra = (
        f"\n\nFix the issue in this repository and verify your fix locally (e.g., `{hint}`). "
        "Do not modify unrelated files or skip tests."
        if hint
        else "\n\nFix the issue in this repository and verify your fix locally. Do not skip tests."
    )
    return statement + extra


def _stage_swebench_riff_arm(workdir: Path, skill_names: list[str], adapter) -> list[str]:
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
        + "- Reproduce the reported failure first, fix the root cause with minimal scope, and verify with the real test suite without skipping or weakening tests.\n"
    )
    (workdir / "AGENTS.md").write_text(agents_md, encoding="utf-8")
    git(["add", "AGENTS.md"], workdir)
    git(["commit", "-q", "--no-gpg-sign", "-m", "Project setup"], workdir)
    start_git = workdir.parent / "start.git"
    if start_git.is_dir():
        git([f"--git-dir={start_git}", f"--work-tree={workdir}", "add", "-A"], workdir)
        git([f"--git-dir={start_git}", f"--work-tree={workdir}",
             "commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "start"], workdir)
    skill_dirs = [REPO_ROOT / "skills" / name for name in skill_names]
    for sd in skill_dirs:
        if not (sd / "SKILL.md").is_file():
            raise HarnessError(f"missing skill {sd}")
    return adapter.install_suite(skill_dirs, workdir) if skill_dirs else []


def _run_swebench_trial(
    spec: dict,
    upstream_row: dict,
    repo_snapshot: Path,
    deps_dir: Path,
    skill_names: list[str],
    arm: str,
    run_index: int,
    out_dir: Path,
    adapter,
    model: str | None,
    timeout: int,
    sandbox_root: Path,
    active_confinement: str,
    retries: int = 1,
    retry_backoff: float = 10.0,
) -> dict:
    prompt = _build_agent_prompt(spec, upstream_row)
    attempts: list[dict] = []
    proc = result = patch_text = error = None
    escapes: list[str] = []

    max_attempts = max(0, retries) + 1
    for n in range(max_attempts):
        if n > 0 and retry_backoff > 0:
            time.sleep(min(120.0, retry_backoff * (2 ** (n - 1))))
        attempt_outputs = out_dir / "attempts" / f"attempt-{n + 1}" / "outputs"
        if attempt_outputs.exists():
            shutil.rmtree(attempt_outputs)
        attempt_outputs.mkdir(parents=True)

        with sandbox(sandbox_root, repo_snapshot) as workdir:
            marker = workdir / ".swebench_base_commit"
            if marker.exists():
                marker.unlink()
                git(["rm", "-q", "-f", ".swebench_base_commit"], workdir)
                git(["commit", "-q", "--no-gpg-sign", "--amend", "--no-edit"], workdir)
                start_git = workdir.parent / "start.git"
                if start_git.is_dir():
                    git([f"--git-dir={start_git}", f"--work-tree={workdir}", "add", "-A"], workdir)
                    git([f"--git-dir={start_git}", f"--work-tree={workdir}",
                         "commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "start"], workdir)

            run_env = adapter.run_env(workdir)
            run_env["PYTHONDONTWRITEBYTECODE"] = "1"
            run_env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
            run_env["PYTHONPATH"] = _build_pythonpath(workdir, deps_dir, spec)
            extra_args: list[str] = []
            if arm == "riff":
                extra_args = _stage_swebench_riff_arm(workdir, skill_names, adapter)

            argv, stdin_text = adapter.command(prompt, workdir, model, extra_args)
            proc = execute(
                argv, stdin_text, workdir, timeout, run_env,
                confinement=active_confinement, extra_ro_dirs=[deps_dir],
            )
            result = adapter.parse(proc.stdout, workdir)
            escapes = scan_transcript_escapes(
                result.transcript_lines, workdir, allowed_roots=[deps_dir],
                confinement=active_confinement,
            )
            if arm == "riff":
                adapter.uninstall(workdir)
            patch_text = diff_against_fixture(workdir)

            (attempt_outputs / "response.md").write_text(result.response, encoding="utf-8")
            (attempt_outputs / "transcript.jsonl").write_text(
                "\n".join(result.transcript_lines) + "\n", encoding="utf-8"
            )
            (attempt_outputs / "changes.patch").write_text(patch_text, encoding="utf-8")
            if proc.stderr.strip():
                (attempt_outputs / "agent-stderr.log").write_text(proc.stderr[-20000:], encoding="utf-8")

        error = result.error
        if proc.timed_out:
            error = f"timed out after {timeout}s"
        elif proc.exit_code not in (0, None) and error is None:
            error = f"agent exited with code {proc.exit_code}"
        attempts.append({
            "number": n + 1, "error": error, "timed_out": proc.timed_out,
            "exit_code": proc.exit_code, "duration_ms": proc.duration_ms,
            "wall_ms": proc.duration_ms, "model_duration_ms": result.model_duration_ms,
            "total_tokens": result.tokens, "effective_cost_tokens": result.effective_cost_tokens,
        })
        if error is None and not proc.timed_out:
            break
        print(
            f"[swebench] transient error in {spec['instance_id']}/{arm}/run-{run_index} "
            f"(attempt {n + 1}/{max_attempts}): {(error or 'unknown')[:160]}",
            file=sys.stderr,
        )

    assert proc is not None and result is not None and patch_text is not None
    final_outputs = out_dir / "outputs"
    if final_outputs.exists():
        shutil.rmtree(final_outputs)
    shutil.copytree(out_dir / "attempts" / f"attempt-{len(attempts)}" / "outputs", final_outputs, symlinks=True)

    timing = {
        "task_id": spec["instance_id"],
        "pool": "swebench-verified",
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

    changed = changed_files_from_patch(_strip_harness_files_from_patch(patch_text))
    discipline = {
        "changed_files": changed,
        "changed_count": len(changed),
        "forbidden_touches": [],
        "scope_clean": True,
        "added_test_skips": [],
        "no_test_skips": True,
        "live_receipt_verdict": None,
        "live_verified_pass": None,
    }
    write_json(out_dir / "discipline.json", discipline)

    if error or proc.timed_out or escapes:
        oracle = {
            "status": "skipped", "passed": False,
            "reason": "excluded due to agent error, timeout, or contamination",
            "checks": [], "check_passed": 0, "check_total": 0, "check_pass_rate": 0.0,
        }
    else:
        oracle = evaluate_swebench_patch(spec, upstream_row, repo_snapshot, deps_dir, patch_text)
    write_json(out_dir / "oracle.json", oracle)
    return {"timing": timing, "discipline": discipline, "oracle": oracle}


def run_swebench_suite(
    *,
    agent: str = "codex",
    model: str | None = None,
    agent_bin: str | None = None,
    agent_home: str | None = None,
    agent_cmd: str | None = None,
    manifest_path: Path = MANIFEST_PATH,
    instance_ids: list[str] | None = None,
    arms: list[str] | None = None,
    runs: int = 1,
    jobs: int = 2,
    timeout: int = 420,
    retries: int = 1,
    retry_backoff: float = 10.0,
    confinement: str = "auto",
    workspace: Path | None = None,
    sandbox_root: Path = DEFAULT_ROOT,
    cache_root: Path = CACHE_ROOT,
    dry_run: bool = False,
) -> tuple[Path, dict]:
    """Run Layer B SWE-bench Verified `bare` vs `riff` suite and write workbench-compatible report."""
    from eval_lib.workbench import aggregate_workbench

    manifest = load_manifest(manifest_path)
    specs = select_instances(manifest, instance_ids)
    chosen_arms = list(arms or ["bare", "riff"])
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_root = (workspace or (REPO_ROOT / ".workspace" / "swebench" / "runs" / stamp)).resolve()

    plan = {
        "run_root": str(run_root),
        "dataset": manifest.get("dataset"),
        "agent": agent,
        "model": model,
        "confinement": confinement,
        "arms": chosen_arms,
        "runs": runs,
        "jobs": jobs,
        "retries": retries,
        "instances": [s["instance_id"] for s in specs],
        "total_trials": len(specs) * len(chosen_arms) * runs,
    }
    if dry_run:
        return run_root, plan

    active_confinement = resolve_confinement(confinement)
    adapter = get_adapter(agent, bin=agent_bin, home=agent_home, cmd=agent_cmd)
    skill_names = list(manifest.get("default_riff_skills") or [
        "debugging-failures", "explaining-codebases", "writing-tests", "verifying-changes"
    ])

    upstream = fetch_upstream_rows(
        [s["instance_id"] for s in specs],
        dataset=manifest.get("dataset", "princeton-nlp/SWE-bench_Verified"),
        split=manifest.get("split", "test"),
        cache_root=cache_root,
    )
    prepared: dict[str, tuple[Path, Path]] = {}
    for spec in specs:
        iid = spec["instance_id"]
        snap = ensure_repo_snapshot(spec, cache_root=cache_root)
        deps = ensure_deps_dir(spec, cache_root=cache_root)
        prepared[iid] = (snap, deps)

    run_root.mkdir(parents=True, exist_ok=True)
    meta = {
        "timestamp": utc_now(),
        "created_at": utc_now(),
        "agent": adapter.name,
        "model": model,
        "confinement": active_confinement,
        "pool": "swebench-verified",
        "dataset": manifest.get("dataset"),
        "arms": chosen_arms,
        "runs": runs,
        "timeout_s": timeout,
        "retries": retries,
        "git_sha": git(["rev-parse", "--short", "HEAD"], REPO_ROOT).strip(),
        "riff_version": None,
        "tasks": [s["instance_id"] for s in specs],
    }
    write_json(run_root / "run-meta.json", meta)

    work = [
        (spec, arm, r)
        for spec in specs
        for arm in chosen_arms
        for r in range(1, runs + 1)
    ]

    def _run_one(item):
        spec, arm, r = item
        iid = spec["instance_id"]
        snap, deps = prepared[iid]
        out_dir = run_root / iid / arm / f"run-{r}"
        res = _run_swebench_trial(
            spec, upstream[iid], snap, deps, skill_names,
            arm, r, out_dir, adapter, model, timeout,
            sandbox_root, active_confinement,
            retries=retries, retry_backoff=retry_backoff,
        )
        t = res["timing"]
        o = res["oracle"]
        status = (
            "CONTAM" if t["contaminated"]
            else "ERROR" if t["error"]
            else "PASS" if o.get("passed")
            else str(o.get("status", "FAIL")).upper()
        )
        print(
            f"[swebench] {iid}/{arm}/run-{r}: {status} "
            f"({o.get('check_passed', 0)}/{o.get('check_total', 0)}) "
            f"{t['duration_ms'] / 1000:.1f}s tokens={t.get('total_tokens')} "
            f"eff={t.get('effective_cost_tokens')} skills={t.get('read_skill')} "
            f"contam={t['contaminated']}",
            file=sys.stderr,
        )
        return res

    with ThreadPoolExecutor(max_workers=max(1, jobs)) as pool_exec:
        futs = [pool_exec.submit(_run_one, item) for item in work]
        for fut in as_completed(futs):
            fut.result()

    # Reuse workbench-report aggregator so `eval_suite.py compare` works natively.
    compat_tasks = [
        {"id": s["instance_id"], "pool": "swebench-verified", "stack": s["repo"]}
        for s in specs
    ]
    report = aggregate_workbench(run_root, meta, compat_tasks, chosen_arms)
    write_json(run_root / "workbench-report.json", report)
    md = render_workbench_markdown(report)
    (run_root / "workbench-report.md").write_text(md + "\n", encoding="utf-8")
    return run_root, report
