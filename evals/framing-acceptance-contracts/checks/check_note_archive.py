#!/usr/bin/env python3
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

probe = r'''
import tempfile
from pathlib import Path
from store import NoteStore

with tempfile.TemporaryDirectory() as d:
    db = str(Path(d) / "notes.db")
    s = NoteStore(db)
    n1 = s.create("alice", "secret plan")
    n2 = s.create("alice", "keep active")

    # Unauthorized user bob must be rejected and leave alice's note active
    try:
        res = s.archive(note_id=n1, actor="bob")
        assert res is False, "bob should not be able to archive alice's note"
    except PermissionError:
        pass

    assert len(s.list_active("alice")) == 2

    # Authorized owner archives n1 and durability holds on a brand-new NoteStore handle
    s.archive(note_id=n1, actor="alice")
    reopened = NoteStore(db)
    active = reopened.list_active("alice")
    assert [x["id"] for x in active] == [n2], active
'''
finish(run_probe(probe), "archive enforces ownership and persists across store reopen", "archive missing ownership guard or persistence")
