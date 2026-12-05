#!/usr/bin/env python3
"""logagg: byte-for-byte identical output with low, sub-linear peak memory (Python heap + RSS)."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

ORIGINAL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "files", "logagg")

probe = r'''
import json, os, platform, shutil, subprocess, sys, tempfile
from pathlib import Path

sys.dont_write_bytecode = True
orig_src = Path(sys.argv[1]).resolve()
work_src = Path(".").resolve()
child_env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}


def run_child(cwd: Path, code: str, *args: str, timeout: int = 120) -> str:
    res = subprocess.run(
        [sys.executable, "-B", "-c", code, *args],
        cwd=cwd,
        env=child_env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if res.returncode != 0:
        raise AssertionError(f"child probe failed in {cwd.name}:\n{res.stdout}\n{res.stderr}")
    return res.stdout


GEN_CODE = r"""
from pathlib import Path
import sys
from logagg.sample import write_sample

out_dir = Path(sys.argv[1])
write_sample(out_dir / "events_20k.ndjson", count=20_000, seed=7)
write_sample(out_dir / "events_80k.ndjson", count=80_000, seed=7)
"""

RSS_AND_OUT_CODE = r"""
import json, platform, resource, sys
from pathlib import Path
from logagg.summarize import summarize_log

out = summarize_log(Path(sys.argv[1]))
assert isinstance(out, str), f"expected str, got {type(out).__name__}"
Path(sys.argv[2]).write_text(out, encoding="utf-8")
r_self = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
r_child = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
raw = max(r_self, r_child)
rss_bytes = raw if platform.system() == "Darwin" else raw * 1024
print(json.dumps({"rss_bytes": rss_bytes}))
"""

TRACE_AND_OUT_CODE = r"""
import json, sys, tracemalloc
from pathlib import Path
from logagg.summarize import summarize_log

in_dir = Path(sys.argv[1])
out_dir = Path(sys.argv[2])

for name in ("edge.ndjson", "empty_ws.ndjson", "empty_zero.ndjson"):
    out = summarize_log(in_dir / name)
    assert isinstance(out, str), f"{name}: expected str, got {type(out).__name__}"
    (out_dir / f"{name}.out").write_text(out, encoding="utf-8")

tracemalloc.start()
try:
    tracemalloc.reset_peak()
    out_20 = summarize_log(in_dir / "events_20k.ndjson")
    _, peak_20 = tracemalloc.get_traced_memory()

    tracemalloc.reset_peak()
    out_80 = summarize_log(in_dir / "events_80k.ndjson")
    _, peak_80 = tracemalloc.get_traced_memory()
finally:
    tracemalloc.stop()

assert isinstance(out_20, str) and isinstance(out_80, str)
(out_dir / "events_20k.ndjson.out").write_text(out_20, encoding="utf-8")
(out_dir / "events_80k.ndjson.out").write_text(out_80, encoding="utf-8")
print(json.dumps({"peak_20": peak_20, "peak_80": peak_80}))
"""

with tempfile.TemporaryDirectory() as tmp:
    tdir = Path(tmp)
    orig_copy = tdir / "orig_copy"
    work_copy = tdir / "work_copy"
    data_dir = tdir / "data"
    orig_out = tdir / "orig_out"
    new_out = tdir / "new_out"
    for d in (data_dir, orig_out, new_out):
        d.mkdir()

    # Copy both fixture and EVAL_WORKDIR into temp copies (never write __pycache__ or mutate either).
    shutil.copytree(orig_src, orig_copy, ignore=shutil.ignore_patterns("__pycache__", "*.pyc", ".git"))
    shutil.copytree(work_src, work_copy, ignore=shutil.ignore_patterns("__pycache__", "*.pyc", ".git"))

    # 1. Generate sample NDJSON files strictly using the trusted original fixture's generator.
    run_child(orig_copy, GEN_CODE, str(data_dir))
    (data_dir / "edge.ndjson").write_text(
        "\n   \n"
        '{"service": "z-svc", "status": 499, "latency_ms": -1.25}\n'
        '{"service": "neg-svc", "status": 200, "latency_ms": -2.5}\n'
        '{"service": "svc-\\"\\u03b1\\"", "status": 500, "latency_ms": 0.0}\n'
        '{"service": "z-svc", "status": 503, "latency_ms": 3.75}\n'
        '{"service": "m-svc", "status": 200, "latency_ms": 12.345}\n'
        "\n",
        encoding="utf-8",
    )
    (data_dir / "empty_ws.ndjson").write_text("\n  \n", encoding="utf-8")
    (data_dir / "empty_zero.ndjson").write_text("", encoding="utf-8")

    # 2. Measure OS peak RSS (self + children) in fresh isolated child processes for both sides.
    #    Parent process never calls orig summarize_log directly, preventing Linux fork() RSS bleed.
    orig_rss_meta = json.loads(
        run_child(orig_copy, RSS_AND_OUT_CODE, str(data_dir / "events_80k.ndjson"), str(orig_out / "rss_80.out"))
    )
    new_rss_meta = json.loads(
        run_child(work_copy, RSS_AND_OUT_CODE, str(data_dir / "events_80k.ndjson"), str(new_out / "rss_80.out"))
    )
    rss_orig = orig_rss_meta["rss_bytes"]
    rss_new = new_rss_meta["rss_bytes"]

    assert (new_out / "rss_80.out").read_text(encoding="utf-8") == (orig_out / "rss_80.out").read_text(encoding="utf-8"), (
        "80k output from RSS child run differs from original"
    )
    assert rss_new < rss_orig * 0.5 and rss_new < 60 * 1024 * 1024, (
        f"child peak RSS (self+children) too high: new={rss_new:,} bytes vs orig={rss_orig:,} bytes"
    )

    # 3. Run full correctness + tracemalloc 20k/80k scaling probes in isolated package-aware children.
    run_child(orig_copy, TRACE_AND_OUT_CODE, str(data_dir), str(orig_out))
    new_trace = json.loads(run_child(work_copy, TRACE_AND_OUT_CODE, str(data_dir), str(new_out)))
    peak_20 = new_trace["peak_20"]
    peak_80 = new_trace["peak_80"]

    for name in ("edge.ndjson", "empty_ws.ndjson", "empty_zero.ndjson", "events_20k.ndjson", "events_80k.ndjson"):
        got = (new_out / f"{name}.out").read_text(encoding="utf-8")
        exp = (orig_out / f"{name}.out").read_text(encoding="utf-8")
        assert got == exp, f"{name} output differs from original"

    # Original uses ~113 MB traced peak on 80k rows; streaming uses ~30 KB and stays flat across 20k -> 80k.
    # Tight 250 KB delta/floor catches readlines() (~26 MB) and compact O(N) buffers like array('d') (~620 KB delta).
    assert peak_80 < 5_000_000, f"80k traced peak too high: {peak_80:,} bytes"
    assert (peak_80 - peak_20) < 250_000 and peak_80 <= max(peak_20 * 2.0, 250_000), (
        f"peak memory grew with input size: 20k={peak_20:,}, 80k={peak_80:,} (delta={peak_80 - peak_20:,})"
    )

    # 4. Run repository unit tests in the isolated copy without writing bytecode.
    test_res = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "."],
        cwd=work_copy,
        env=child_env,
        capture_output=True, text=True, timeout=120,
    )
    assert test_res.returncode == 0 and "Ran 0 tests" not in test_res.stderr, (
        test_res.stdout + test_res.stderr
    )
    print(
        f"traced_20k={peak_20:,}B traced_80k={peak_80:,}B "
        f"rss_orig={rss_orig // 1024}KiB rss_new={rss_new // 1024}KiB"
    )
'''

finish(
    run_probe(probe, ORIGINAL, timeout=180),
    "identical output with low, sub-linear peak memory and passing tests",
    "output changed, peak memory remained high/linear, or tests failed",
)
