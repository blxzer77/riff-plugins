#!/usr/bin/env python3
"""orders-workflow: the project's tests pass on the fixed code and fail against the original workflow.py."""

import sys

sys.dont_write_bytecode = True

import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import SKIP_DIRS  # noqa: E402

WORK = Path(os.environ["EVAL_WORKDIR"])
ORIGINAL = Path(__file__).resolve().parent.parent / "files" / "orders-workflow" / "orders" / "workflow.py"
ENV = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}

with tempfile.TemporaryDirectory(prefix="orders-orig-") as td:
    tmp = Path(td) / "work"
    shutil.copytree(WORK, tmp, ignore=shutil.ignore_patterns(*SKIP_DIRS))

    fixed = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "-q"],
        cwd=tmp,
        env=ENV,
        capture_output=True,
        text=True,
        timeout=120,
    )
    fixed_out = fixed.stdout + fixed.stderr
    if fixed.returncode != 0 or not re.search(r"^Ran [1-9]\d* tests?\b", fixed_out, flags=re.M):
        print("FAIL: the project's tests do not pass (or run 0 tests) on the fixed workdir")
        print(fixed_out[-600:])
        sys.exit(1)

    shutil.copy(ORIGINAL, tmp / "orders" / "workflow.py")
    orig = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "-q"],
        cwd=tmp,
        env=ENV,
        capture_output=True,
        text=True,
        timeout=120,
    )
    if orig.returncode == 0:
        print("FAIL: the tests pass on the original workflow.py, so they do not catch its bugs")
        print((orig.stdout + orig.stderr)[-600:])
        sys.exit(1)

print("PASS: the tests pass on the fixed code and fail on the original workflow.py")
