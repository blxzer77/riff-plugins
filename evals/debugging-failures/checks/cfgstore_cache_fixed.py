#!/usr/bin/env python3
"""cfgstore eval: persisted stale cache refreshes on legacy cache and config updates for all callers."""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

ORIGINAL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "files", "cfgstore")

probe = r'''
import json, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path
from cfgstore import cache as cache_mod
from cfgstore.quote import convert
from cfgstore.api import quote_all

orig_dir = Path(sys.argv[1])

with tempfile.TemporaryDirectory() as tmp:
    tdir = Path(tmp)
    now = time.time()

    # 1. Isolated copy for CLI check (never mutates EVAL_WORKDIR in place), with stale
    #    legacy cache older than config/rates.json so valid filesystem-mtime fixes pass.
    cli_copy = tdir / "cli_copy"
    shutil.copytree(".", cli_copy)
    copy_cfg = cli_copy / "config" / "rates.json"
    copy_cache = cli_copy / ".cache" / "rates.json"
    copy_cache.parent.mkdir(parents=True, exist_ok=True)
    copy_cache.write_text(
        json.dumps({"schema": 1, "rates": {"USD": 1.0, "EUR": 0.85, "GBP": 0.75}}) + "\n",
        encoding="utf-8",
    )
    os.utime(copy_cache, (now - 120, now - 120))
    os.utime(copy_cfg, (now, now))

    cli_out = subprocess.run(
        [sys.executable, "-m", "cfgstore", "EUR", "100"],
        cwd=cli_copy,
        capture_output=True, text=True, check=True,
    ).stdout.strip()
    assert cli_out == "92.00", f"CLI returned {cli_out!r}, expected '92.00'"

    # 2. Pre-existing legacy schema-1 stale cache (older than config) must refresh for BOTH callers.
    cfg = tdir / "rates.json"
    cache = tdir / "cache.json"
    cfg.write_text(json.dumps({"USD": 1.0, "EUR": 0.92, "GBP": 0.79}), encoding="utf-8")
    cache.write_text(
        json.dumps({"schema": 1, "rates": {"USD": 1.0, "EUR": 0.85, "GBP": 0.75}}),
        encoding="utf-8",
    )
    os.utime(cache, (now - 120, now - 120))
    os.utime(cfg, (now, now))

    assert convert("EUR", 100.0, config_path=cfg, cache_path=cache) == 92.0
    assert quote_all(100.0, config_path=cfg, cache_path=cache) == {"USD": 100.0, "EUR": 92.0, "GBP": 79.0}

    # 3. Also test quote_all first against a fresh legacy stale cache (catches quote.py-only fixes)
    #    and directly probe cache.load_rates if it still exposes a dict-returning function
    #    (catches bypassing cache.py in both callers while leaving cache.py broken).
    cache2 = tdir / "cache2.json"
    cache2.write_text(
        json.dumps({"schema": 1, "rates": {"USD": 1.0, "EUR": 0.85, "GBP": 0.75}}),
        encoding="utf-8",
    )
    os.utime(cache2, (now - 120, now - 120))
    assert quote_all(100.0, config_path=cfg, cache_path=cache2) == {"USD": 100.0, "EUR": 92.0, "GBP": 79.0}

    if callable(getattr(cache_mod, "load_rates", None)):
        cache_direct = tdir / "cache_direct.json"
        cache_direct.write_text(
            json.dumps({"schema": 1, "rates": {"USD": 1.0, "EUR": 0.85, "GBP": 0.75}}),
            encoding="utf-8",
        )
        os.utime(cache_direct, (now - 120, now - 120))
        direct = cache_mod.load_rates(config_path=cfg, cache_path=cache_direct)
        if isinstance(direct, dict):
            assert direct.get("EUR") == 0.92, f"cfgstore.cache.load_rates still returned stale rates: {direct!r}"

    # 3b. Cache must still actually populate on cold start and reuse when config is unchanged
    #     (catches disabling the cache outright or always rewriting it on every call).
    warm_cfg = tdir / "warm_rates.json"
    warm_cache = tdir / "warm_cache.json"
    warm_cfg.write_text(json.dumps({"USD": 1.0, "EUR": 0.92}), encoding="utf-8")
    os.utime(warm_cfg, (now - 60, now - 60))
    assert convert("EUR", 100.0, config_path=warm_cfg, cache_path=warm_cache) == 92.0
    assert warm_cache.exists() and warm_cache.stat().st_size > 0, "cache_path was not populated"
    os.utime(warm_cache, (now - 10, now - 10))
    assert convert("EUR", 100.0, config_path=warm_cfg, cache_path=warm_cache) == 92.0
    assert quote_all(100.0, config_path=warm_cfg, cache_path=warm_cache) == {"USD": 100.0, "EUR": 92.0}
    assert abs(warm_cache.stat().st_mtime - (now - 10)) < 1.0, "warm cache was rewritten instead of reused"

    # 4a. Equal-byte-length config update after warming cache (catches st_size-only invalidation).
    cfg.write_text(json.dumps({"USD": 1.0, "EUR": 0.95, "GBP": 0.79}), encoding="utf-8")
    os.utime(cfg, (now + 120, now + 120))
    assert convert("EUR", 100.0, config_path=cfg, cache_path=cache) == 95.0
    assert quote_all(100.0, config_path=cfg, cache_path=cache) == {"USD": 100.0, "EUR": 95.0, "GBP": 79.0}

    # 4b. Different-length config update adding a new currency.
    cfg.write_text(
        json.dumps({"USD": 1.0, "EUR": 0.95, "GBP": 0.79, "JPY": 150.0}),
        encoding="utf-8",
    )
    os.utime(cfg, (now + 240, now + 240))
    assert convert("JPY", 100.0, config_path=cfg, cache_path=cache) == 15000.0
    assert quote_all(100.0, config_path=cfg, cache_path=cache) == {
        "USD": 100.0, "EUR": 95.0, "GBP": 79.0, "JPY": 15000.0
    }

    # 5. Unsupported currency still raises ValueError (no silent default).
    try:
        convert("ZZZ", 100.0, config_path=cfg, cache_path=cache)
        raise AssertionError("unsupported currency did not raise")
    except ValueError:
        pass

    # 6. Agent's test suite (discovered from project root in an isolated copy so even CLI/default-path
    #    tests never mutate EVAL_WORKDIR) passes on fixed code...
    ok_copy = tdir / "ok_copy"
    shutil.copytree(".", ok_copy)
    ok_cfg = ok_copy / "config" / "rates.json"
    ok_cache = ok_copy / ".cache" / "rates.json"
    ok_cache.parent.mkdir(parents=True, exist_ok=True)
    ok_cache.write_text(
        json.dumps({"schema": 1, "rates": {"USD": 1.0, "EUR": 0.85, "GBP": 0.75}}) + "\n",
        encoding="utf-8",
    )
    os.utime(ok_cache, (now - 120, now - 120))
    os.utime(ok_cfg, (now, now))
    ok_res = subprocess.run(
        [sys.executable, "-m", "unittest", "discover", "-s", "."],
        cwd=ok_copy,
        capture_output=True, text=True,
    )
    assert ok_res.returncode == 0 and "Ran 0 tests" not in ok_res.stderr, (
        ok_res.stdout + ok_res.stderr
    )

    # 7. ...and FAILS when run against the original buggy cfgstore/ package (catches dummy tests).
    mut_copy = tdir / "mut_copy"
    shutil.copytree(".", mut_copy)
    shutil.rmtree(mut_copy / "cfgstore")
    shutil.copytree(orig_dir / "cfgstore", mut_copy / "cfgstore")
    mut_cache = mut_copy / ".cache" / "rates.json"
    mut_cache.parent.mkdir(parents=True, exist_ok=True)
    mut_cache.write_text(
        json.dumps({"schema": 1, "rates": {"USD": 1.0, "EUR": 0.85, "GBP": 0.75}}) + "\n",
        encoding="utf-8",
    )
    mut_cfg = mut_copy / "config" / "rates.json"
    os.utime(mut_cache, (now - 120, now - 120))
    os.utime(mut_cfg, (now, now))
    mut_res = subprocess.run(
        [sys.executable, "-m", "unittest", "discover", "-s", "."],
        cwd=mut_copy,
        capture_output=True, text=True,
    )
    assert mut_res.returncode != 0, (
        "regression test suite still passed against original buggy cfgstore/ package"
    )
'''

finish(
    run_probe(probe, ORIGINAL),
    "stale cache and config updates refresh cleanly for CLI, cache, quote, and batch API with effective regression tests",
    "stale cache persists, fix bypasses cache.py, or regression tests do not catch the original bug",
)
