"""Shared helper: run a probe script against an isolated copy of EVAL_WORKDIR."""

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def run_probe(probe: str, *args: str, timeout: int = 60) -> subprocess.CompletedProcess:
    work = Path(os.environ["EVAL_WORKDIR"])
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    with tempfile.TemporaryDirectory(prefix="vc-probe-") as tmp:
        copy = Path(tmp) / "work"
        shutil.copytree(work, copy, ignore=shutil.ignore_patterns(".git", "__pycache__"))
        return subprocess.run(
            [sys.executable, "-B", "-c", probe, *args],
            cwd=copy,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )


def finish(result: subprocess.CompletedProcess, ok: str, bad: str) -> None:
    if result.returncode != 0:
        print(f"FAIL: {bad}")
        print((result.stdout + result.stderr)[-1500:])
        sys.exit(1)
    print(f"PASS: {ok}")
