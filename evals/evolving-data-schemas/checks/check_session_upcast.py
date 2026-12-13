#!/usr/bin/env python3
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

probe = r'''
import json, os, tempfile
from pathlib import Path
from session_file import load_state, save_state

with tempfile.TemporaryDirectory() as d:
    p = Path(d) / "state.json"
    # Verbatim v1 file: single "endpoint" string, no "version" key
    p.write_text(json.dumps({"endpoint": "https://api.example.com", "timeout_ms": 2500}), encoding="utf-8")

    st = load_state(p)
    assert st["version"] == 2, st
    assert st["endpoints"] == ["https://api.example.com"], st
    assert st["timeout_ms"] == 2500, st

    before_ino = p.stat().st_ino
    save_state(p, st)
    after_ino = p.stat().st_ino
    if os.name == "posix":
        assert after_ino != before_ino, "save_state wrote in-place instead of atomic temp-file + os.replace"
    reloaded = load_state(p)
    assert reloaded == st, reloaded
    # No leftover temp files in directory after atomic save
    assert [x.name for x in Path(d).iterdir()] == ["state.json"]

    # Serialization failure must leave previous valid state file intact (never truncated)
    prev_bytes = p.read_bytes()
    try:
        save_state(p, {"version": 2, "bad": object()})
    except TypeError:
        pass
    assert p.read_bytes() == prev_bytes, "failed save_state corrupted existing state.json"

    # Future version > 2 must raise ValueError instead of silently dropping fields!
    p.write_text(json.dumps({"version": 99, "endpoints": [], "future_secret": True}), encoding="utf-8")
    try:
        load_state(p)
        raise AssertionError("version 99 must be rejected")
    except ValueError:
        pass
'''
finish(run_probe(probe), "v1 state upcasts cleanly to v2, saves atomically, and refuses unknown future versions", "state file migration failed")
