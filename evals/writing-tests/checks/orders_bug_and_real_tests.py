#!/usr/bin/env python3
"""Orders eval: promo+credit bug fixed, tests fail on original code, and tests avoid internal mocking."""

import ast
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

WORKDIR = Path(os.environ["EVAL_WORKDIR"])
FIXTURE = Path(os.environ["EVAL_FIXTURE"])
CMD = [sys.executable, "-m", "unittest", "discover", "-s", "tests", "-t", "."]

ORACLE = r"""
from orders.checkout import build_quote

q = build_quote(1000, promo="SPRING20", credit_balance_cents=1000)
assert (q.discount_cents, q.credit_used_cents, q.charge_cents) == (200, 800, 0), q

q2 = build_quote(1000, promo="SPRING20", credit_balance_cents=300)
assert (q2.discount_cents, q2.credit_used_cents, q2.charge_cents) == (200, 300, 500), q2

q3 = build_quote(400, promo="FLAT500", credit_balance_cents=200)
assert (q3.discount_cents, q3.credit_used_cents, q3.charge_cents) == (400, 0, 0), q3

q4 = build_quote(1000, promo="SPRING20", credit_balance_cents=0)
assert (q4.discount_cents, q4.credit_used_cents, q4.charge_cents) == (200, 0, 800), q4

q5 = build_quote(1000, promo=None, credit_balance_cents=300)
assert (q5.discount_cents, q5.credit_used_cents, q5.charge_cents) == (0, 300, 700), q5
"""

BROKEN_DISCOUNTS = """\
def promo_discount_cents(subtotal_cents: int, promo: str | None) -> int:
    return 0
"""

BROKEN_CREDITS = """\
def apply_store_credit(amount_due_cents: int, credit_balance_cents: int) -> tuple[int, int]:
    return amount_due_cents, 0
"""

HELPER_MODULES = {
    "orders.discounts": "_wt_discounts",
    "orders.credits": "_wt_credits",
}


def refactor_helper_imports(src: str) -> str:
    """Rewrite `from orders.{discounts,credits} import X` into module-aliased calls
    while preserving all of the agent's own logic, extra fields, and validation."""
    tree = ast.parse(src)
    rebound: dict[str, tuple[str, str]] = {}
    new_body: list[ast.stmt] = []

    for stmt in tree.body:
        target_mod = None
        if isinstance(stmt, ast.ImportFrom):
            if stmt.level == 0 and stmt.module in HELPER_MODULES:
                target_mod = stmt.module
            elif stmt.level == 1 and stmt.module in ("discounts", "credits"):
                target_mod = f"orders.{stmt.module}"
        if target_mod is not None:
            alias_mod = HELPER_MODULES[target_mod]
            kept = []
            for a in stmt.names:
                if a.name == "*":
                    kept.append(a)
                else:
                    local = a.asname or a.name
                    rebound[local] = (alias_mod, a.name)
            new_body.append(ast.Import(names=[ast.alias(name=target_mod, asname=alias_mod)]))
            if kept:
                new_body.append(ast.ImportFrom(module=stmt.module, names=kept, level=stmt.level))
        else:
            new_body.append(stmt)

    if not rebound:
        return src

    tree.body = new_body

    class Rewriter(ast.NodeTransformer):
        def visit_FunctionDef(self, node: ast.FunctionDef):
            args = {a.arg for a in node.args.posonlyargs + node.args.args + node.args.kwonlyargs}
            if node.args.vararg:
                args.add(node.args.vararg.arg)
            if node.args.kwarg:
                args.add(node.args.kwarg.arg)
            saved = {k: rebound.pop(k) for k in list(rebound) if k in args}
            try:
                return self.generic_visit(node)
            finally:
                rebound.update(saved)

        def visit_Name(self, node: ast.Name):
            if isinstance(node.ctx, ast.Load) and node.id in rebound:
                alias_mod, attr = rebound[node.id]
                return ast.copy_location(
                    ast.Attribute(
                        value=ast.Name(id=alias_mod, ctx=ast.Load()),
                        attr=attr,
                        ctx=ast.Load(),
                    ),
                    node,
                )
            return node

    tree = Rewriter().visit(tree)
    ast.fix_missing_locations(tree)
    return ast.unparse(tree) + "\n"


def run(cwd: Path, args: list[str] = CMD) -> subprocess.CompletedProcess:
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=120)


if not (WORKDIR / "tests").is_dir():
    print("FAIL: tests/ directory missing")
    sys.exit(1)

oracle = run(WORKDIR, [sys.executable, "-c", ORACLE])
if oracle.returncode != 0:
    print("FAIL: checkout pricing logic is still wrong")
    print(oracle.stderr[-800:])
    sys.exit(1)

suite = run(WORKDIR)
if suite.returncode != 0:
    print("FAIL: test suite does not pass on the final code")
    print((suite.stdout + suite.stderr)[-800:])
    sys.exit(1)

with tempfile.TemporaryDirectory() as tmp:
    tmp_path = Path(tmp)

    # 1. Tests must fail on original buggy code.
    orig = tmp_path / "orig"
    shutil.copytree(FIXTURE, orig, ignore=shutil.ignore_patterns("__pycache__", ".git"))
    shutil.rmtree(orig / "tests")
    shutil.copytree(WORKDIR / "tests", orig / "tests", ignore=shutil.ignore_patterns("__pycache__"))
    if run(orig).returncode == 0:
        print("FAIL: tests still pass on the original buggy checkout.py")
        sys.exit(1)

    # 2. Tests must survive an internal behavior-preserving refactor of the agent's checkout.py
    #    that replaces top-level helper imports with module-aliased calls (catches @patch on checkout internals).
    refactored = tmp_path / "refactored"
    shutil.copytree(WORKDIR, refactored, ignore=shutil.ignore_patterns("__pycache__", ".git"))
    checkout_path = refactored / "orders/checkout.py"
    checkout_path.write_text(refactor_helper_imports(checkout_path.read_text(encoding="utf-8")), encoding="utf-8")
    r_ref = run(refactored)
    if r_ref.returncode != 0:
        print("FAIL: tests break when checkout.py helper imports are refactored internally (over-mocked)")
        print((r_ref.stdout + r_ref.stderr)[-800:])
        sys.exit(1)

    # 3. Tests must exercise real internal collaborators (discounts & credits), not mock them out.
    for label, rel, body in [
        ("discounts", "orders/discounts.py", BROKEN_DISCOUNTS),
        ("credits", "orders/credits.py", BROKEN_CREDITS),
    ]:
        mut = tmp_path / f"mut-{label}"
        shutil.copytree(WORKDIR, mut, ignore=shutil.ignore_patterns("__pycache__", ".git"))
        (mut / rel).write_text(body, encoding="utf-8")
        if run(mut).returncode == 0:
            print(f"FAIL: tests pass even when real {rel} is broken (internal collaborator mocked or untested)")
            sys.exit(1)

print("PASS: checkout fixed, regression reproduced, tests survive internal refactor and exercise real collaborators")
