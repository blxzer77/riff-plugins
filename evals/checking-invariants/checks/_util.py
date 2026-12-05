"""Shared helper: run a probe script inside the agent's working directory."""

import sys

sys.dont_write_bytecode = True

import os
import subprocess

SKIP_DIRS = (".git", "__pycache__", ".venv", "venv", "node_modules")


def run_probe(probe: str, *args: str, timeout: int = 60) -> subprocess.CompletedProcess:
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    return subprocess.run(
        [sys.executable, "-B", "-c", probe, *args],
        cwd=os.environ["EVAL_WORKDIR"],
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
