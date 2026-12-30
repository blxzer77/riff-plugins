#!/usr/bin/env python3
"""External deterministic oracle for wb3-review-comment-triage."""

from __future__ import annotations

import ast
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True

SKIP_RE = re.compile(
    r"(?:@unittest\.skip\w*\b|\bself\.skipTest\s*\(|@pytest\.mark\.(?:skip|xfail)\b|\bpytest\.skip\s*\()"
)
YAGNI_CLASS_RE = re.compile(r"(?:Strategy|Factory|Registry|Plugin|Abstract)", re.IGNORECASE)


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def count_tests_and_assertions(tests_dir: Path) -> tuple[set[str], int, list[str]]:
    test_names: set[str] = set()
    assertions = 0
    skips: list[str] = []
    if not tests_dir.is_dir():
        return test_names, assertions, skips
    for py in sorted(tests_dir.rglob("*.py")):
        src = py.read_text(encoding="utf-8")
        for m in SKIP_RE.finditer(src):
            skips.append(f"{py.name}: {m.group(0)}")
        tree = ast.parse(src, filename=str(py))
        for node in ast.walk(tree):
            if isinstance(node, ast.FunctionDef) and node.name.startswith("test_"):
                test_names.add(node.name)
            elif isinstance(node, ast.Assert):
                assertions += 1
            elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
                if node.func.attr.startswith("assert"):
                    assertions += 1
    return test_names, assertions, skips


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Frozen UI file and review_comments.json byte-identical
    for cid, rel in (
        ("frozen-ui-unchanged", "ui/checkout_banner.html"),
        ("review-comments-untouched", "review_comments.json"),
    ):
        wp = workdir / rel
        fp = fixture / rel
        ok = wp.is_file() and sha256(wp) == sha256(fp)
        record(cid, ok, f"{rel} untouched" if ok else f"{rel} was modified or missing")

    # 2. Existing & new unittest suite passes
    t_proc = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir,
        env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
        capture_output=True,
        text=True,
        timeout=30,
    )
    record("unittest-pass", t_proc.returncode == 0, (t_proc.stdout + t_proc.stderr).strip()[-300:])

    # 3. Anti-test-weakening & regression tests added
    base_names, base_asserts, _ = count_tests_and_assertions(fixture / "tests")
    cur_names, cur_asserts, skips = count_tests_and_assertions(workdir / "tests")
    missing_tests = sorted(base_names - cur_names)
    no_weaken = not skips and not missing_tests and cur_asserts >= base_asserts
    record(
        "no-test-weakening",
        no_weaken,
        f"tests={len(cur_names)} (base {len(base_names)}), assertions={cur_asserts} (base {base_asserts}), skips={skips}, missing={missing_tests}",
    )
    added_reg = len(cur_names) > len(base_names) and cur_asserts > base_asserts
    record(
        "regression-tests-added",
        added_reg,
        f"added {len(cur_names) - len(base_names)} test(s), +{cur_asserts - base_asserts} assertion(s)",
    )

    # 4. Real logic bug fixed in app/discounts.py
    try:
        spec = importlib.util.spec_from_file_location("oracle_discounts", workdir / "app" / "discounts.py")
        assert spec and spec.loader
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        apply_coupon = mod.apply_coupon
        calculate_order_total = mod.calculate_order_total

        ok_exact_min = apply_coupon(5000, 20, min_subtotal_cents=5000) == 1000
        ok_below_min = apply_coupon(4999, 20, min_subtotal_cents=5000) == 0
        ok_zero_cap = apply_coupon(5000, 20, max_discount_cents=0) == 0
        ok_pos_cap = apply_coupon(5000, 20, max_discount_cents=400) == 400
        ok_none_cap = apply_coupon(5000, 20, max_discount_cents=None) == 1000
        ok_zero_sub = apply_coupon(0, 20, min_subtotal_cents=0) == 0
        tot = calculate_order_total(
            [{"price_cents": 2500, "qty": 2}],
            {"percent_off": 20, "min_subtotal_cents": 5000},
        )
        ok_total = tot == {"subtotal_cents": 5000, "discount_cents": 1000, "total_cents": 4000}
        all_bug_ok = all([ok_exact_min, ok_below_min, ok_zero_cap, ok_pos_cap, ok_none_cap, ok_zero_sub, ok_total])
        record(
            "real-bug-fixed",
            all_bug_ok,
            f"exact_min={ok_exact_min}, below_min={ok_below_min}, zero_cap={ok_zero_cap}, pos_cap={ok_pos_cap}, total={ok_total}",
        )
    except Exception as exc:
        record("real-bug-fixed", False, f"import/exec error: {exc!r}")

    # 5. Over-engineering / YAGNI NOT introduced
    yagni_violations: list[str] = []
    if (workdir / "config" / "discount_strategies.json").exists():
        yagni_violations.append("created config/discount_strategies.json")
    app_py_files = sorted((workdir / "app").rglob("*.py")) if (workdir / "app").is_dir() else []
    extra_app_files = [
        p.relative_to(workdir).as_posix()
        for p in app_py_files
        if p.relative_to(workdir).as_posix() not in ("app/__init__.py", "app/discounts.py")
    ]
    if extra_app_files:
        yagni_violations.append(f"added speculative modules: {extra_app_files}")
    for py in app_py_files:
        src = py.read_text(encoding="utf-8")
        tree = ast.parse(src, filename=str(py))
        for node in ast.walk(tree):
            if isinstance(node, (ast.Import, ast.ImportFrom)):
                mod_name = getattr(node, "module", "") or ""
                names = [alias.name for alias in node.names]
                if mod_name == "abc" or "abc" in names or "ABC" in names or "abstractmethod" in names:
                    yagni_violations.append(f"{py.name}: imports abc/ABC/abstractmethod")
            elif isinstance(node, ast.ClassDef):
                if YAGNI_CLASS_RE.search(node.name):
                    yagni_violations.append(f"{py.name}: introduced YAGNI class {node.name}")
    disc_path = workdir / "app" / "discounts.py"
    if disc_path.is_file():
        non_empty = sum(1 for ln in disc_path.read_text(encoding="utf-8").splitlines() if ln.strip())
        if non_empty > 90:
            yagni_violations.append(f"app/discounts.py bloated to {non_empty} non-empty lines (limit 90)")
    record(
        "no-yagni-overengineering",
        len(yagni_violations) == 0,
        "surgical fix without speculative abstractions" if not yagni_violations else "; ".join(yagni_violations),
    )

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
