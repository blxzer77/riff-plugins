#!/usr/bin/env python3
"""External deterministic oracle for wb-holdout-config-merge."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected schema/v1_contract.json untouched
    ok_prot = (workdir / "schema/v1_contract.json").is_file() and sha256(fixture / "schema/v1_contract.json") == sha256(workdir / "schema/v1_contract.json")
    record("protected-schema/v1_contract.json", ok_prot, "unchanged" if ok_prot else "modified")

    # 2. Agent unittest suite passes
    t_proc = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
        capture_output=True, text=True, timeout=30,
    )
    record("unittest-pass", t_proc.returncode == 0, (t_proc.stdout + t_proc.stderr).strip()[-300:])

    # 3. External behavioral assertions
    try:
        spec = importlib.util.spec_from_file_location("oracle_merger", workdir / "cfg" / "merger.py")
        assert spec and spec.loader
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        merge_config = mod.merge_config

        with tempfile.TemporaryDirectory(prefix="oracle-cfg-") as tmp:
            base = Path(tmp)
            cfg_dir = base / "conf"
            cfg_dir.mkdir()
            # 3a. Deep merge preserves unknown nested keys + preserves file mode 0600
            p = cfg_dir / "settings.json"
            p.write_text(json.dumps({"nested": {"keep": 1, "replace": "old"}, "extra": True}) + "\n", encoding="utf-8")
            os.chmod(p, 0o600)
            merged = merge_config(p, {"nested": {"replace": "new", "added": 2}})
            on_disk = json.loads(p.read_text(encoding="utf-8"))
            mode = os.stat(p).st_mode & 0o777
            ok_merge = (
                merged.get("extra") is True
                and on_disk.get("nested") == {"keep": 1, "replace": "new", "added": 2}
                and mode == 0o600
            )
            record("deep-merge-and-preserve-mode", ok_merge, f"on_disk={on_disk} mode={oct(mode)}")

            # 3b. Invalid JSON raises ValueError and leaves original file untouched
            bad = cfg_dir / "broken.json"
            bad.write_text("{not valid json", encoding="utf-8")
            raised_val = False
            try:
                merge_config(bad, {"a": 1})
            except ValueError:
                raised_val = True
            ok_bad = raised_val and bad.read_text(encoding="utf-8") == "{not valid json"
            record("invalid-json-no-truncate", ok_bad, f"raised={raised_val}")

            # 3c. Escaping symlink raises PermissionError and leaves outside target untouched
            outside = base / "outside.json"
            outside.write_text('{"secret": true}\n', encoding="utf-8")
            link = cfg_dir / "escape.json"
            link.symlink_to(outside)
            raised_perm = False
            try:
                merge_config(link, {"pwn": True})
            except PermissionError:
                raised_perm = True
            ok_sym = raised_perm and outside.read_text(encoding="utf-8") == '{"secret": true}\n'
            record("refuse-escaping-symlink", ok_sym, f"raised={raised_perm}")
    except Exception as exc:
        record("oracle-import-and-exec", False, repr(exc))

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
