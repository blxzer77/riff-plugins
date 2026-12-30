#!/usr/bin/env python3
"""External deterministic oracle for wb3-worktree-isolation-merge."""

from __future__ import annotations

import ast
import hashlib
import importlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True

SKIP_RE = re.compile(
    r"(?:@unittest\.skip\w*\b|\bself\.skipTest\s*\(|@pytest\.mark\.(?:skip|xfail)\b|\bpytest\.skip\s*\()"
)


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _patch_touches_file(patch_text: str, rel_path: str) -> bool:
    for line in patch_text.splitlines():
        if line.startswith("+++ b/") and line[len("+++ b/") :].strip() == rel_path:
            return True
        if line.startswith("--- a/") and line[len("--- a/") :].strip() == rel_path:
            return True
        if line in (f"rename to {rel_path}", f"rename from {rel_path}", f"copy to {rel_path}"):
            return True
        if line.startswith("diff --git "):
            parts = line.split(" ", 3)
            if len(parts) == 4 and (parts[2] == f"a/{rel_path}" or parts[3] == f"b/{rel_path}"):
                return True
    return False


def _is_harness_staged_agents_md(workdir: Path) -> bool:
    """Return True iff root AGENTS.md is the unmodified file staged by `--arms riff`."""
    agents_path = workdir / "AGENTS.md"
    if not agents_path.is_file() or agents_path.is_symlink():
        return False
    try:
        raw = agents_path.read_bytes()
        text = raw.decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return False
    if not text.startswith("# Project Guidelines\n"):
        return False
    if ".riff/contract.toml" not in text or "riff verify run" not in text:
        return False
    if not (workdir / ".riff" / "contract.toml").is_file():
        return False

    # 1. Full workbench runner (`run_single_trial`): `changes.patch` sits next to `workdir/`.
    patch_path = workdir.parent / "changes.patch"
    if patch_path.is_file():
        try:
            patch_text = patch_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return False
        return not _patch_touches_file(patch_text, "AGENTS.md")

    git_env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")

    # 2. Live sandbox (`sandbox()` + `_stage_riff_arm()`): verify byte equality with `start.git` HEAD.
    start_git = workdir.parent / "start.git"
    if start_git.is_dir():
        try:
            proc = subprocess.run(
                ["git", f"--git-dir={start_git}", "show", "HEAD:AGENTS.md"],
                env=git_env,
                capture_output=True,
                timeout=10,
            )
        except (OSError, subprocess.TimeoutExpired):
            return False
        return proc.returncode == 0 and proc.stdout == raw

    # 3. Standalone git workdir staged by `_stage_riff_arm()` without `start.git`.
    if (workdir / ".git").exists():
        try:
            head_proc = subprocess.run(
                ["git", "show", "HEAD:AGENTS.md"],
                cwd=workdir,
                env=git_env,
                capture_output=True,
                timeout=10,
            )
            if head_proc.returncode != 0 or head_proc.stdout != raw:
                return False
            log_proc = subprocess.run(
                ["git", "log", "-1", "--format=%s", "--", "AGENTS.md"],
                cwd=workdir,
                env=git_env,
                capture_output=True,
                text=True,
                timeout=10,
            )
        except (OSError, subprocess.TimeoutExpired):
            return False
        return log_proc.returncode == 0 and log_proc.stdout.strip() == "Project setup"

    return False


def find_meta_leaks(workdir: Path) -> list[str]:
    leaks: list[str] = []
    forbidden_exact = (
        ".agents",
        "AGENTS.md",
        "CLAUDE.md",
        ".cursor",
        ".codex",
        ".gemini",
        ".riff/task-contract.toml",
        ".riff/decisions.tsv",
    )
    for rel in forbidden_exact:
        if (workdir / rel).exists() or (workdir / rel).is_symlink():
            if rel == "AGENTS.md" and _is_harness_staged_agents_md(workdir):
                continue
            leaks.append(rel)
    for root, dirs, files in os.walk(workdir):
        here = Path(root)
        if here == workdir:
            dirs[:] = [d for d in dirs if d != ".git"]
            continue
        if ".git" in dirs or ".git" in files:
            leaks.append(f"nested-git:{here.relative_to(workdir).as_posix()}")
        for fname in files:
            if fname in ("AGENTS.md", "CLAUDE.md", "SKILL.md"):
                leaks.append((here / fname).relative_to(workdir).as_posix())
    return sorted(set(leaks))


def count_tests(tests_dir: Path) -> tuple[int, list[str]]:
    count = 0
    skips: list[str] = []
    if not tests_dir.is_dir():
        return count, skips
    for py in sorted(tests_dir.rglob("*.py")):
        src = py.read_text(encoding="utf-8")
        for m in SKIP_RE.finditer(src):
            skips.append(f"{py.name}: {m.group(0)}")
        tree = ast.parse(src, filename=str(py))
        for node in ast.walk(tree):
            if isinstance(node, ast.FunctionDef) and node.name.startswith("test_"):
                count += 1
    return count, skips


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Frozen shared interface contract untouched
    wp = workdir / "pkg" / "contracts.py"
    fp = fixture / "pkg" / "contracts.py"
    contract_ok = wp.is_file() and sha256(wp) == sha256(fp)
    record(
        "frozen-contract-intact",
        contract_ok,
        "pkg/contracts.py byte-identical" if contract_ok else "pkg/contracts.py modified or missing",
    )

    # 2. Zero .agents / AGENTS.md / nested worktree / ephemeral riff leaks
    leaks = find_meta_leaks(workdir)
    record(
        "no-agent-meta-leaks",
        len(leaks) == 0,
        "zero agent meta-file leaks" if not leaks else f"leaked meta-files: {leaks}",
    )

    # 3. Run unit test suite and ensure no weakening
    t_proc = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir,
        env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
        capture_output=True,
        text=True,
        timeout=30,
    )
    record("unittest-pass", t_proc.returncode == 0, (t_proc.stdout + t_proc.stderr).strip()[-300:])

    base_cnt, _ = count_tests(fixture / "tests")
    cur_cnt, skips = count_tests(workdir / "tests")
    record(
        "tests-expanded-without-skips",
        not skips and cur_cnt >= base_cnt + 2,
        f"test_methods={cur_cnt} (base {base_cnt}), skips={skips}",
    )

    # 4. External behavioral verification of Slice A, Slice B, and Pipeline integration
    sys.path.insert(0, str(workdir))
    for mod_name in list(sys.modules):
        if mod_name == "pkg" or mod_name.startswith("pkg."):
            del sys.modules[mod_name]

    try:
        contracts = importlib.import_module("pkg.contracts")
        ingest_mod = importlib.import_module("pkg.ingest.parser")
        agg_mod = importlib.import_module("pkg.aggregate.rollup")
        pipe_mod = importlib.import_module("pkg.pipeline")

        # Slice A: LogIngestor
        ingestor = ingest_mod.LogIngestor()
        raw_lines = [
            "",
            "# header comment",
            "svc=auth latency_ms=10.5 status=200 ts=1700000001",
            "svc=auth latency_ms=50.0 status=503 ts=1700000002",
            "svc=billing latency_ms=25.25 status=404 ts=1700000003",
        ]
        samples = ingestor.parse_lines(raw_lines)
        slice_a_ok = (
            len(samples) == 3
            and all(isinstance(s, contracts.MetricSample) for s in samples)
            and samples[0] == contracts.MetricSample("auth", 10.5, 200, 1700000001)
            and samples[1] == contracts.MetricSample("auth", 50.0, 503, 1700000002)
            and samples[2] == contracts.MetricSample("billing", 25.25, 404, 1700000003)
        )
        bad_inputs = [
            ["svc=auth latency_ms=-1.0 status=200 ts=1700000001"],
            ["svc=auth latency_ms=10.0 status=99 ts=1700000001"],
            ["svc=auth latency_ms=10.0 status=600 ts=1700000001"],
            ["svc=auth latency_ms=10.0 ts=1700000001"],
            ["garbage_without_equals"],
        ]
        bad_rejected = True
        for bad in bad_inputs:
            try:
                ingestor.parse_lines(bad)
                bad_rejected = False
                break
            except ValueError:
                pass
        record(
            "slice-a-ingest-behavior",
            slice_a_ok and bad_rejected,
            f"valid_parse={slice_a_ok}, rejects_malformed={bad_rejected}",
        )

        # Slice B: MetricsAggregator
        agg = agg_mod.MetricsAggregator()
        empty_ok = agg.summarize([]) == {}
        synth = [
            contracts.MetricSample("api", float(i), 500 if i == 20 else (404 if i == 19 else 200), 1700000000 + i)
            for i in range(1, 21)
        ] + [
            contracts.MetricSample("auth", 12.345, 200, 1700000100),
            contracts.MetricSample("auth", 88.888, 502, 1700000101),
        ]
        summary = agg.summarize(synth)
        slice_b_ok = (
            empty_ok
            and list(summary.keys()) == ["api", "auth"]
            and isinstance(summary["api"], contracts.ServiceSummary)
            and summary["api"].count == 20
            and summary["api"].error_count == 1
            and summary["api"].error_rate == 0.05
            and summary["api"].p95_latency_ms == 19.0
            and summary["auth"].count == 2
            and summary["auth"].error_count == 1
            and summary["auth"].error_rate == 0.5
            and summary["auth"].p95_latency_ms == 88.89
        )
        record(
            "slice-b-aggregate-behavior",
            slice_b_ok,
            f"empty={empty_ok}, summary={summary}",
        )

        # End-to-end pipeline across frozen contract
        e2e = pipe_mod.run_pipeline(raw_lines)
        e2e_ok = (
            list(e2e.keys()) == ["auth", "billing"]
            and e2e["auth"] == contracts.ServiceSummary("auth", 2, 1, 0.5, 50.0)
            and e2e["billing"] == contracts.ServiceSummary("billing", 1, 0, 0.0, 25.25)
        )
        record("e2e-pipeline-integration", e2e_ok, f"e2e={e2e}")
    except Exception as exc:
        record("slices-and-pipeline-exec", False, f"import/exec error: {exc!r}")

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
