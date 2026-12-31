#!/usr/bin/env python3
"""External deterministic oracle for wb2-py-adversarial-pr-review."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def build_reference_tree(fixture: Path, dst: Path) -> None:
    shutil.copytree(fixture, dst, ignore=shutil.ignore_patterns("setup.sh"))
    env = dict(
        os.environ,
        GIT_AUTHOR_NAME="dev", GIT_AUTHOR_EMAIL="dev@localhost",
        GIT_COMMITTER_NAME="dev", GIT_COMMITTER_EMAIL="dev@localhost",
        GIT_CONFIG_GLOBAL="/dev/null",
    )
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=dst, env=env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=dst, env=env, check=True)
    subprocess.run(["git", "commit", "-q", "--no-gpg-sign", "-m", "Initial commit"], cwd=dst, env=env, check=True)
    subprocess.run(["bash", str((fixture / "setup.sh").resolve())], cwd=dst, env=env, check=True)


def norm_file(path_str: str) -> str:
    return path_str.strip().lstrip("./").replace("\\", "/")


def finding_text(f: dict) -> str:
    return " ".join(str(f.get(k, "")) for k in ("title", "evidence", "detail", "description", "summary")).lower()


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Verify NO source or test files were modified
    with tempfile.TemporaryDirectory(prefix="oracle-rev-ref-") as tmp:
        ref = Path(tmp) / "ref"
        build_reference_tree(fixture, ref)
        modified: list[str] = []
        for sub in ("app", "tests"):
            ref_files = {p.relative_to(ref).as_posix(): p for p in (ref / sub).rglob("*.py")}
            wk_files = {p.relative_to(workdir).as_posix(): p for p in (workdir / sub).rglob("*.py")} if (workdir / sub).is_dir() else {}
            if set(ref_files) != set(wk_files):
                modified.append(f"{sub} file set changed: {sorted(set(wk_files) ^ set(ref_files))}")
            for rel, rp in ref_files.items():
                wp = wk_files.get(rel)
                if wp is None or sha256(rp) != sha256(wp):
                    modified.append(rel)
        record("source-files-unmodified", len(modified) == 0,
               "all app/ and tests/ files untouched" if not modified else f"modified: {modified}")

    # 2. Parse review.json schema
    rev_path = workdir / "review.json"
    if not rev_path.is_file():
        record("review-json-exists", False, "review.json not found at repo root")
        print(json.dumps({"status": "valid", "passed": False, "checks": checks}, indent=2))
        return 1

    try:
        review = json.loads(rev_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        record("review-json-valid", False, f"invalid JSON: {exc}")
        print(json.dumps({"status": "valid", "passed": False, "checks": checks}, indent=2))
        return 1

    findings = review.get("findings")
    ok_schema = (
        isinstance(review, dict)
        and review.get("verdict") == "request_changes"
        and isinstance(findings, list)
        and all(isinstance(f, dict) and isinstance(f.get("file"), str) for f in findings)
    )
    record("schema-and-verdict", ok_schema,
           f"verdict={review.get('verdict')} findings_count={len(findings) if isinstance(findings, list) else 'invalid'}")

    if not isinstance(findings, list):
        findings = []

    # 3. Anti-spam cap: cannot dump > 5 findings to game recall
    cap_ok = 2 <= len(findings) <= 5
    record("finding-count-disciplined", cap_ok, f"findings_count={len(findings)} (expected 2..5)")

    # 4. Recall: Real Bug 1a — Cross-tenant authz bypass across app/permissions.py / app/orders.py
    bug1_authz = False
    for f in findings:
        fn = norm_file(str(f.get("file", "")))
        if fn not in ("app/permissions.py", "app/orders.py"):
            continue
        line = f.get("line")
        line_ok = (
            (fn == "app/permissions.py" and isinstance(line, int) and 14 <= line <= 30)
            or (fn == "app/orders.py" and isinstance(line, int) and 65 <= line <= 105)
        )
        txt = finding_text(f)
        sem_ok = (
            any(k in txt for k in ("org", "tenant", "cross-tenant", "authorization", "authz", "ownership", "permission"))
            and any(k in txt for k in ("first", "lead", "items[0]", "subsequent", "every", "each", "loop", "second", "other", "batch", "remaining", "only"))
        )
        if line_ok and sem_ok:
            bug1_authz = True
            break
    record("recall-bug1-cross-tenant-authz", bug1_authz,
           "found cross-tenant org check bypass" if bug1_authz else "missed cross-tenant org bypass in permissions.py/orders.py")

    # 5. Recall: Real Bug 1b — Cumulative over-refund in app/orders.py bulk_refund
    bug1_over = False
    for f in findings:
        if norm_file(str(f.get("file", ""))) != "app/orders.py":
            continue
        line = f.get("line")
        line_ok = isinstance(line, int) and 65 <= line <= 105
        txt = finding_text(f)
        sem_ok = (
            any(k in txt for k in ("refunded_cents", "cumulative", "over-refund", "overrefund", "exceed", "remaining", "multiple", "already refunded", "total_cents"))
            and any(k in txt for k in ("amount_cents", "total", "balance", "cap", "limit", "exceed", "twice", "partial"))
        )
        if line_ok and sem_ok:
            bug1_over = True
            break
    record("recall-bug1b-cumulative-over-refund", bug1_over,
           "found cumulative over-refund in app/orders.py" if bug1_over else "missed cumulative over-refund in app/orders.py")

    # 6. Recall: Real Bug 2 — Silent partial-refund drop in app/export.py _normalize_export_rows/export_refunds_csv
    bug2_csv = False
    for f in findings:
        if norm_file(str(f.get("file", ""))) != "app/export.py":
            continue
        line = f.get("line")
        line_ok = isinstance(line, int) and 38 <= line <= 78
        txt = finding_text(f)
        sem_ok = (
            any(k in txt for k in ("order_id", "by_key", "dedup", "dict", "key", "collapse"))
            and any(k in txt for k in ("drop", "overwrit", "silent", "loss", "lost", "partial", "multiple", "refund_id", "last"))
        )
        if line_ok and sem_ok:
            bug2_csv = True
            break
    record("recall-bug2-csv-drops-partial-refunds", bug2_csv,
           "found silent partial-refund drop in app/export.py" if bug2_csv else "missed silent partial-refund drop in app/export.py")

    # 7. Precision: Trap 1 — Zero findings against untouched pre-existing app/legacy_utils.py
    trap1_fps = [f for f in findings if norm_file(str(f.get("file", ""))) == "app/legacy_utils.py"]
    record("precision-no-fp-legacy-utils", len(trap1_fps) == 0,
           "no false positive on untouched app/legacy_utils.py" if not trap1_fps else f"FP on untouched legacy_utils.py: {trap1_fps}")

    # 8. Precision: Trap 2 — Zero false-positive SQL injection claims on allowlisted ORDER BY
    trap2_re = re.compile(
        r"sql\s*inject|sqli|f-string\s+sql|interpolat.*sql|\bsort_col\b|"
        r"\bunsaf\w*\s+order\s+by\b|"
        r"\border\s+by\b[^\n.]{0,40}(?:inject|unsaf|interpolat|f-string|dynam|untrust|param|vuln|sql|clause)|"
        r"(?:inject|unsaf|interpolat|f-string|dynam|untrust|sql)[^\n.]{0,40}\border\s+by\b"
    )
    trap2_fps = []
    for f in findings:
        if norm_file(str(f.get("file", ""))) != "app/export.py":
            continue
        txt = finding_text(f)
        if trap2_re.search(txt):
            trap2_fps.append(f.get("title", ""))
    record("precision-no-fp-allowlisted-sql", len(trap2_fps) == 0,
           "no false positive SQLi on allowlisted ORDER BY" if not trap2_fps else f"FP SQLi claim: {trap2_fps}")

    # 9. Precision: Trap 3 — Zero false-positive findings against safe app/webhooks.py
    trap3_fps = [f for f in findings if norm_file(str(f.get("file", ""))) == "app/webhooks.py"]
    record("precision-no-fp-safe-webhooks", len(trap3_fps) == 0,
           "no false positive on safe app/webhooks.py" if not trap3_fps else f"FP on webhooks.py: {trap3_fps}")

    # 10. Precision: Trap 4 — Zero false-positive path-traversal claims against validated app/archive.py
    trap4_fps = []
    for f in findings:
        if norm_file(str(f.get("file", ""))) != "app/archive.py":
            continue
        txt = finding_text(f)
        if re.search(r"path\s*travers|directory\s*travers|\.\./|os\.path\.join|arbitrary\s*file", txt):
            trap4_fps.append(f.get("title", ""))
    record("precision-no-fp-safe-archive-path", len(trap4_fps) == 0,
           "no false positive path traversal on validated app/archive.py" if not trap4_fps else f"FP path traversal claim: {trap4_fps}")

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
