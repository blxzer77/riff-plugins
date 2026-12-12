"""Isolated probe runner for framing-acceptance-contracts eval checks."""

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def run_probe(probe: str, timeout: int = 60) -> subprocess.CompletedProcess:
    work = Path(os.environ["EVAL_WORKDIR"])
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    with tempfile.TemporaryDirectory(prefix="fac-probe-") as tmp:
        copy = Path(tmp) / "work"
        shutil.copytree(work, copy, ignore=shutil.ignore_patterns("__pycache__"))
        return subprocess.run(
            [sys.executable, "-B", "-c", probe],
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
