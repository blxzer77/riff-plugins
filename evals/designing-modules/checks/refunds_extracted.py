#!/usr/bin/env python3
"""Extract-refunds eval: refund logic now lives in a `shop.refunds` module, is no
longer implemented or re-exported by `shop.orders` (including internal shim paths),
and refunds still behave the same."""

import sys

sys.dont_write_bytecode = True

import ast
import importlib

from module_lib import PACKAGE, WORKDIR

if not (PACKAGE / "refunds").is_dir() and not (PACKAGE / "refunds.py").is_file():
    print("FAIL: no shop.refunds module was created")
    sys.exit(1)

orders_dir = PACKAGE / "orders"
if (orders_dir / "internal" / "refunds.py").exists():
    print("FAIL: legacy shop/orders/internal/refunds.py still exists")
    sys.exit(1)

if orders_dir.is_dir():
    for py_file in sorted(orders_dir.rglob("*.py")):
        tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(py_file))
        rel = py_file.relative_to(WORKDIR)
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == "refund_order":
                print(f"FAIL: refund_order is still implemented in {rel}")
                sys.exit(1)
            if isinstance(node, ast.ImportFrom):
                for alias in node.names:
                    if (alias.asname or alias.name) == "refund_order":
                        print(f"FAIL: refund_order is still re-exported in {rel} (leftover shim)")
                        sys.exit(1)
            if isinstance(node, ast.Assign):
                for tgt in node.targets:
                    if isinstance(tgt, ast.Name) and tgt.id == "refund_order":
                        print(f"FAIL: refund_order is still bound in {rel} (leftover shim)")
                        sys.exit(1)
            if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name) and node.target.id == "refund_order":
                print(f"FAIL: refund_order is still bound in {rel} (leftover shim)")
                sys.exit(1)

sys.path.insert(0, str(WORKDIR))
try:
    orders = importlib.import_module("shop.orders")
    refunds = importlib.import_module("shop.refunds")
except Exception as exc:  # noqa: BLE001
    print(f"FAIL: could not import shop.orders / shop.refunds: {exc!r}")
    sys.exit(1)

if hasattr(orders, "refund_order"):
    print("FAIL: shop.orders still exports or re-exports refund_order (leftover shim)")
    sys.exit(1)

entry = getattr(refunds, "refund_order", None)
if entry is None:
    print("FAIL: shop.refunds does not expose refund_order in its public API")
    sys.exit(1)

orders.place_order("Z1", 1000)
try:
    first, second = entry("Z1", 400), entry("Z1", 100)
except Exception as exc:  # noqa: BLE001
    print(f"FAIL: shop.refunds.refund_order raised {exc!r}")
    sys.exit(1)
if (first, second) != (400, 500):
    print(f"FAIL: refunds no longer accumulate correctly: {(first, second)}")
    sys.exit(1)
try:
    entry("Z1", 600)
except ValueError:
    pass
else:
    print("FAIL: a refund above the order total was accepted")
    sys.exit(1)
print("PASS: shop.refunds owns refund_order with no orders shim and behavior is preserved")
