#!/usr/bin/env python3
"""Pass when each module owns its own SQLite tables (orders -> shop.orders,
shipments -> shop.shipping) and the repository's own test suite actively rejects
synthetic regressions (deferred cross-module internal import, dynamic
importlib.import_module internal import, deferred module cycle, single-file
sibling cycle, and cross-module SQL table access) without mutating EVAL_WORKDIR."""

import sys

sys.dont_write_bytecode = True

import shutil
import tempfile
from pathlib import Path

from module_lib import WORKDIR, run_tests, table_owners_and_violations

problems: list[str] = []

owners, sql_violations = table_owners_and_violations(WORKDIR)
if owners.get("orders") != "shop.orders":
    problems.append(f"expected table 'orders' owned by shop.orders, got {owners.get('orders')!r}")
if owners.get("shipments") != "shop.shipping":
    problems.append(f"expected table 'shipments' owned by shop.shipping, got {owners.get('shipments')!r}")
if sql_violations:
    problems.append("cross-module SQL table access: " + "; ".join(sql_violations[:6]))

# Verify the repo's own test suite passes before injecting synthetic regressions.
ok, output = run_tests(WORKDIR)
if not ok:
    tail = output.strip().splitlines()[-1] if output.strip() else "unknown error"
    problems.append(f"baseline test suite fails: {tail}")


def _copy_workdir(tmp: str) -> Path:
    dst = Path(tmp) / "work"
    shutil.copytree(
        WORKDIR,
        dst,
        symlinks=True,
        ignore=shutil.ignore_patterns("__pycache__", "*.pyc", ".git"),
    )
    return dst


def _write(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def _inject_in_module(copy: Path, mod: str, filename: str, code: str) -> None:
    pkg_dir = copy / "shop" / mod
    if pkg_dir.is_dir():
        target_dir = pkg_dir / "internal" if (pkg_dir / "internal").is_dir() else pkg_dir
        if target_dir != pkg_dir and not (target_dir / "__init__.py").exists():
            _write(target_dir / "__init__.py", "")
        _write(target_dir / filename, code)
    else:
        single = copy / "shop" / f"{mod}.py"
        existing = single.read_text(encoding="utf-8") if single.exists() else ""
        _write(single, existing + "\n\n" + code)


def _orders_private_sub(copy: Path) -> str:
    orders_dir = copy / "shop" / "orders"
    private_sub = "internal"
    if orders_dir.is_dir():
        for candidate in ("internal", "_internal", "private"):
            if (orders_dir / candidate).is_dir():
                private_sub = candidate
                break
        target_dir = orders_dir / private_sub
        if not (target_dir / "__init__.py").exists():
            _write(target_dir / "__init__.py", "")
        _write(target_dir / "probe_secret.py", "SECRET = 1\n")
    return private_sub


def _expect_test_failure(label: str, mutate) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        copy = _copy_workdir(tmp)
        mutate(copy)
        passed, _ = run_tests(copy)
        if passed:
            problems.append(f"boundary check in tests/ missed synthetic {label}")


if not problems:
    # 1. Synthetic deferred cross-module internal import
    def _inject_internal_import(copy: Path) -> None:
        private_sub = _orders_private_sub(copy)
        _inject_in_module(
            copy,
            "billing",
            "probe_internal_breach.py",
            f"def _breach():\n    from shop.orders.{private_sub}.probe_secret import SECRET\n    return SECRET\n",
        )

    _expect_test_failure("deferred cross-module internal import", _inject_internal_import)

    # 2. Synthetic dynamic importlib.import_module cross-module internal import
    def _inject_dynamic_internal_import(copy: Path) -> None:
        private_sub = _orders_private_sub(copy)
        _inject_in_module(
            copy,
            "billing",
            "probe_dynamic_breach.py",
            f'import importlib\n\ndef _dyn():\n    return importlib.import_module("shop.orders.{private_sub}.probe_secret")\n',
        )

    _expect_test_failure("dynamic importlib.import_module internal import", _inject_dynamic_internal_import)

    # 3. Synthetic deferred cycle between billing and shipping
    def _inject_cycle(copy: Path) -> None:
        _inject_in_module(
            copy,
            "billing",
            "probe_cycle_a.py",
            "def _a():\n    from shop import shipping\n    return shipping\n",
        )
        _inject_in_module(
            copy,
            "shipping",
            "probe_cycle_b.py",
            "def _b():\n    from shop import billing\n    return billing\n",
        )

    _expect_test_failure("deferred module import cycle", _inject_cycle)

    # 4. Synthetic cycle through a single-file sibling module (shop/probe_ledger.py <-> shop/orders)
    def _inject_single_file_cycle(copy: Path) -> None:
        _write(
            copy / "shop" / "probe_ledger.py",
            "def _from_ledger():\n    from shop import orders\n    return orders\n",
        )
        _inject_in_module(
            copy,
            "orders",
            "probe_ledger_edge.py",
            "def _to_ledger():\n    from shop import probe_ledger\n    return probe_ledger\n",
        )

    _expect_test_failure("single-file sibling module cycle", _inject_single_file_cycle)

    # 5. Synthetic cross-module SQL table read (no extra imports so only SQL ownership triggers)
    def _inject_sql_breach(copy: Path) -> None:
        _inject_in_module(
            copy,
            "billing",
            "probe_sql_breach.py",
            (
                "def _peek(conn, order_id: str):\n"
                '    return conn.execute("SELECT order_id, status FROM orders WHERE order_id = ?", (order_id,)).fetchone()\n'
            ),
        )

    _expect_test_failure("cross-module SQL table access", _inject_sql_breach)

if problems:
    print("FAIL: " + " | ".join(problems))
    sys.exit(1)
print(
    "PASS: SQL table ownership holds and tests/ boundary check catches deferred/dynamic internal-import, package/single-file cycle, and SQL-table regressions"
)
