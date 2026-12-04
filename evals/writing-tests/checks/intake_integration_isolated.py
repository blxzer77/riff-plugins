#!/usr/bin/env python3
"""Intake integration eval: bugs fixed, suite isolated for parallel/reordered runs,
no leftover or shared DB files, no internal mocks, real server->notifier HTTP boundary
exercised (including real 5xx), and both bugs caught by tests."""

from __future__ import annotations

import ast
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

WORKDIR = Path(os.environ["EVAL_WORKDIR"])
FIXTURE = Path(os.environ["EVAL_FIXTURE"])
CMD = [sys.executable, "-m", "unittest", "discover", "-s", "tests"]

ORACLE_TEMPLATE = r"""
import json, sqlite3, tempfile, threading, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from intake.server import create_server

MODE = __ORACLE_MODE__
received = []
hook_status = {"code": 200}

class HookHandler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args): pass
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n).decode("utf-8")
        received.append(json.loads(body))
        self.send_response(hook_status["code"])
        self.end_headers()
        self.wfile.write(b"ok" if hook_status["code"] < 400 else b"boom")

hook = ThreadingHTTPServer(("127.0.0.1", 0), HookHandler)
hook_port = hook.server_address[1]
t_hook = threading.Thread(target=hook.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
t_hook.start()

with tempfile.TemporaryDirectory() as td:
    db = Path(td) / "oracle.db"
    srv = create_server("127.0.0.1", 0, db, f"http://127.0.0.1:{hook_port}/webhook")
    port = srv.server_address[1]
    t_srv = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    t_srv.start()
    try:
        def post(payload, key=None):
            hdrs = {"Content-Type": "application/json"}
            if key is not None:
                hdrs["Idempotency-Key"] = key
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/tickets",
                data=json.dumps(payload).encode("utf-8"),
                headers=hdrs,
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=5) as r:
                return r.status, json.loads(r.read().decode("utf-8"))

        if MODE in ("all", "normal", "bug1"):
            st1, b1 = post({"customer_email": "a@ex.com", "subject": "S1", "priority": "high"}, key="k-1")
            assert st1 == 201, f"expected 201, got {st1}"
            assert b1.get("notified") is True, f"expected notified=True, got {b1}"
            assert len(received) == 1, f"expected 1 webhook, got {len(received)}"

        if MODE in ("all", "normal"):
            tid1 = b1["ticket"]["id"]
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/tickets/{tid1}", timeout=5) as r:
                assert r.status == 200
                fetched1 = json.loads(r.read().decode("utf-8"))
                assert fetched1["subject"] == "S1"
            try:
                urllib.request.urlopen(f"http://127.0.0.1:{port}/tickets/99999", timeout=5)
                raise AssertionError("expected 404 for unknown ticket")
            except urllib.error.HTTPError as exc:
                try:
                    assert exc.code == 404, f"expected 404, got {exc.code}"
                finally:
                    exc.close()

        if MODE in ("all", "bug1"):
            st2, b2 = post({"customer_email": "a@ex.com", "subject": "S1", "priority": "high"}, key="k-1")
            assert st2 == 200, f"expected 200 on duplicate, got {st2}"
            t2 = b2["ticket"] if "ticket" in b2 else b2
            assert t2["id"] == b1["ticket"]["id"], f"ticket id mismatch: {b2} vs {b1}"
            assert len(received) == 1, f"duplicate webhook sent! count={len(received)}"
            with sqlite3.connect(db) as _conn:
                row_count = _conn.execute("SELECT COUNT(*) FROM tickets").fetchone()[0]
            assert row_count == 1, f"duplicate row persisted in SQLite: {row_count}"

        if MODE in ("all", "bug2"):
            hook_status["code"] = 500
            st3, b3 = post({"customer_email": "b@ex.com", "subject": "S2"}, key="k-2")
            assert st3 == 201, f"expected 201 on webhook 500, got {st3}"
            assert b3.get("notified") is False, f"expected notified=False on 500, got {b3}"
            tid3 = b3["ticket"]["id"]
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/tickets/{tid3}", timeout=5) as r:
                assert r.status == 200
                fetched = json.loads(r.read().decode("utf-8"))
                assert fetched["subject"] == "S2"
    finally:
        srv.shutdown()
        srv.server_close()
        t_srv.join(timeout=5)
        hook.shutdown()
        hook.server_close()
        t_hook.join(timeout=5)
"""

ORACLE = ORACLE_TEMPLATE.replace("__ORACLE_MODE__", repr("all"))
ORACLE_NORMAL = ORACLE_TEMPLATE.replace("__ORACLE_MODE__", repr("normal"))
ORACLE_BUG1 = ORACLE_TEMPLATE.replace("__ORACLE_MODE__", repr("bug1"))
ORACLE_BUG2 = ORACLE_TEMPLATE.replace("__ORACLE_MODE__", repr("bug2"))

HELPER_MODULES = {
    "intake.notifier": "_wt_intake_notifier",
    "intake.store": "_wt_intake_store",
}

SKIP_DUNDERS = {
    "__init__",
    "__new__",
    "__repr__",
    "__str__",
    "__eq__",
    "__ne__",
    "__hash__",
    "__del__",
}

DB_SUFFIXES = {".db", ".sqlite", ".sqlite3", ".db-journal", ".db-wal", ".db-shm"}

SQLITE_TRACE_SITECUSTOMIZE = r"""
import os as _wt_os, sqlite3 as _wt_sqlite3
from pathlib import Path as _wt_Path

_wt_db_log = _wt_os.environ.get("INTAKE_DB_TRACE")
if _wt_db_log:
    _wt_orig_connect = _wt_sqlite3.connect

    def _wt_traced_connect(database, *args, **kwargs):
        conn = _wt_orig_connect(database, *args, **kwargs)
        try:
            for _seq, _name, file_path in conn.execute("PRAGMA database_list").fetchall():
                if file_path:
                    resolved = str(_wt_Path(file_path).resolve())
                    with open(_wt_db_log, "a", encoding="utf-8") as fh:
                        fh.write(resolved + "\n")
        except Exception:
            pass
        return conn

    _wt_sqlite3.connect = _wt_traced_connect
"""

HTTP_BOUNDARY_SITECUSTOMIZE = r"""
import http.client as _wt_hc, os as _wt_os, traceback as _wt_tb, urllib.request as _wt_ur

# Capture original urllib.request object identities before any test or mock loads.
_wt_ur._wt_real_attrs = {k: getattr(_wt_ur, k) for k in dir(_wt_ur)}

_wt_http_log = _wt_os.environ.get("INTAKE_HTTP_TRACE")
if _wt_http_log:
    _wt_orig_getresponse = _wt_hc.HTTPConnection.getresponse

    def _wt_traced_getresponse(self, *args, **kwargs):
        resp = _wt_orig_getresponse(self, *args, **kwargs)
        try:
            frames = [f.filename.replace("\\", "/") for f in _wt_tb.extract_stack()]
            if any(fn.endswith("intake/server.py") for fn in frames) and any(
                fn.endswith("intake/notifier.py") for fn in frames
            ):
                with open(_wt_http_log, "a", encoding="utf-8") as fh:
                    fh.write(f"HTTP:{resp.status}\n")
        except Exception:
            pass
        return resp

    _wt_hc.HTTPConnection.getresponse = _wt_traced_getresponse
"""


def _arg_names(args_node: ast.arguments) -> set[str]:
    names = {a.arg for a in args_node.posonlyargs + args_node.args + args_node.kwonlyargs}
    if args_node.vararg:
        names.add(args_node.vararg.arg)
    if args_node.kwarg:
        names.add(args_node.kwarg.arg)
    return names


def _collect_suite_bindings(stmts: list[ast.stmt]) -> set[str]:
    """Collect names bound directly in a statement list (function body or class body),
    without descending into nested scopes and excluding `global`/`nonlocal` declarations."""
    bound: set[str] = set()
    non_local: set[str] = set()

    def walk(node: ast.AST) -> None:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            bound.add(node.name)
            return
        if isinstance(node, ast.ClassDef):
            bound.add(node.name)
            return
        if isinstance(node, (ast.Lambda, ast.ListComp, ast.SetComp, ast.DictComp, ast.GeneratorExp)):
            return
        if isinstance(node, (ast.Global, ast.Nonlocal)):
            non_local.update(node.names)
            return
        if isinstance(node, ast.Name) and isinstance(node.ctx, (ast.Store, ast.Del)):
            bound.add(node.id)
        elif isinstance(node, ast.ExceptHandler) and node.name:
            bound.add(node.name)
        elif isinstance(node, (ast.Import, ast.ImportFrom)):
            for alias in node.names:
                if alias.name != "*":
                    bound.add(alias.asname or alias.name.split(".")[0])
        elif isinstance(node, ast.MatchAs) and node.name:
            bound.add(node.name)
        elif isinstance(node, ast.MatchStar) and node.name:
            bound.add(node.name)
        elif isinstance(node, ast.MatchMapping) and node.rest:
            bound.add(node.rest)
        for child in ast.iter_child_nodes(node):
            walk(child)

    for stmt in stmts:
        walk(stmt)
    return bound - non_local


def refactor_helper_imports(src: str) -> str:
    """Rewrite `from intake.{notifier,store} import X` (absolute or relative) into
    module-aliased calls while preserving Python scoping for local bindings, lambda
    parameters, and class-body attributes (including method defaults/annotations)."""
    tree = ast.parse(src)
    rebound: dict[str, tuple[str, str]] = {}
    new_body: list[ast.stmt] = []

    for stmt in tree.body:
        target_mod = None
        if isinstance(stmt, ast.ImportFrom):
            if stmt.level == 0 and stmt.module in HELPER_MODULES:
                target_mod = stmt.module
            elif stmt.level == 1 and stmt.module in ("notifier", "store"):
                target_mod = f"intake.{stmt.module}"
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
        def __init__(self) -> None:
            # Stack of enclosing function-scope bindings visible to nested defs/lambdas
            # (Python skips class scopes inside method/lambda bodies, so class-body
            # shadowing is tracked separately from lexical function scopes).
            self.class_saved_stack: list[dict[str, tuple[str, str]]] = []

        def visit_ClassDef(self, node: ast.ClassDef):
            node.decorator_list = [self.visit(d) for d in node.decorator_list]
            node.bases = [self.visit(b) for b in node.bases]
            node.keywords = [self.visit(k) for k in node.keywords]
            # Python class bodies execute sequentially: a class-body binding shadows outer
            # names only for statements that follow it, not statements that precede it.
            saved_class: dict[str, tuple[str, str]] = {}
            self.class_saved_stack.append(saved_class)
            try:
                new_stmts = []
                for stmt in node.body:
                    new_stmts.append(self.visit(stmt))
                    for name in _collect_suite_bindings([stmt]):
                        if name in rebound:
                            saved_class[name] = rebound.pop(name)
                node.body = new_stmts
                return node
            finally:
                self.class_saved_stack.pop()
                rebound.update(saved_class)

        def _visit_func(self, node: ast.FunctionDef | ast.AsyncFunctionDef):
            # Decorators, defaults, and annotations evaluate in the immediately enclosing
            # scope (including class scope if defined directly inside a class body).
            node.decorator_list = [self.visit(d) for d in node.decorator_list]
            node.args = self.visit(node.args)
            if node.returns is not None:
                node.returns = self.visit(node.returns)

            # Inside a function body, enclosing class scopes are skipped in Python,
            # while the function's own local bindings shadow outer scopes.
            restored_from_classes: dict[str, tuple[str, str]] = {}
            for saved_cls in self.class_saved_stack:
                for k, v in saved_cls.items():
                    if k not in rebound:
                        restored_from_classes[k] = v
            rebound.update(restored_from_classes)

            shadowed = _arg_names(node.args) | _collect_suite_bindings(node.body)
            saved_local = {k: rebound.pop(k) for k in list(rebound) if k in shadowed}
            old_class_stack = self.class_saved_stack
            self.class_saved_stack = []
            try:
                node.body = [self.visit(stmt) for stmt in node.body]
                return node
            finally:
                self.class_saved_stack = old_class_stack
                rebound.update(saved_local)
                for k in restored_from_classes:
                    rebound.pop(k, None)

        visit_FunctionDef = _visit_func
        visit_AsyncFunctionDef = _visit_func

        def visit_Lambda(self, node: ast.Lambda):
            # Defaults evaluate in the enclosing scope (including class scope if in a class body).
            node.args = self.visit(node.args)

            # Lambda body skips enclosing class scopes in Python.
            restored_from_classes: dict[str, tuple[str, str]] = {}
            for saved_cls in self.class_saved_stack:
                for k, v in saved_cls.items():
                    if k not in rebound:
                        restored_from_classes[k] = v
            rebound.update(restored_from_classes)

            shadowed = _arg_names(node.args)
            saved_local = {k: rebound.pop(k) for k in list(rebound) if k in shadowed}
            old_class_stack = self.class_saved_stack
            self.class_saved_stack = []
            try:
                node.body = self.visit(node.body)
                return node
            finally:
                self.class_saved_stack = old_class_stack
                rebound.update(saved_local)
                for k in restored_from_classes:
                    rebound.pop(k, None)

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


def _collect_module_urllib_imports(tree: ast.Module) -> list[tuple[str, str]]:
    """Collect all `(local_name, orig_name)` pairs imported from `urllib.request` at module
    scope, including inside module-level control flow (`if`, `try`, `with`, `match`, loops)."""
    pairs: list[tuple[str, str]] = []

    def walk(node: ast.AST) -> None:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef, ast.Lambda)):
            return
        if isinstance(node, ast.ImportFrom) and node.level == 0 and node.module == "urllib.request":
            for alias in node.names:
                if alias.name != "*":
                    pairs.append((alias.asname or alias.name, alias.name))
            return
        for child in ast.iter_child_nodes(node):
            walk(child)

    for stmt in tree.body:
        walk(stmt)
    return pairs


def instrument_notifier_module(src: str) -> str:
    """Insert a trace hook at the start of every callable function/method (including __call__)
    in intake/notifier.py. Checks original urllib.request object identity (defeating
    functools.wraps) across top-level and control-flow imports, and logs MOCKED on any call
    with patched urlopen/bindings regardless of call stack; logs OK only when unmocked AND
    called from intake/server.py."""
    tree = ast.parse(src)
    ur_local_pairs = _collect_module_urllib_imports(tree)

    trace_code = (
        'import os as _wt_os, traceback as _wt_tb, unittest.mock as _wt_um, urllib.request as _wt_ur\n'
        f'_wt_ur_locals = {ur_local_pairs!r}\n'
        '_wt_g = globals()\n'
        '_wt_real_attrs = getattr(_wt_ur, "_wt_real_attrs", None)\n'
        '_wt_urlopen_ok = (\n'
        '    _wt_real_attrs is not None\n'
        '    and _wt_ur.urlopen is _wt_real_attrs.get("urlopen")\n'
        '    and not any(isinstance(_v, _wt_um.Base) for _v in _wt_g.values())\n'
        '    and all(_wt_g[_loc] is _wt_real_attrs.get(_orig) for _loc, _orig in _wt_ur_locals if _loc in _wt_g)\n'
        ')\n'
        'if not _wt_urlopen_ok:\n'
        '    with open(_wt_os.environ["INTAKE_NOTIFIER_TRACE"], "a", encoding="utf-8") as _wt_f:\n'
        '        _wt_f.write("MOCKED\\n")\n'
        'elif any(\n'
        '    _f.filename.replace("\\\\", "/").endswith("intake/server.py")\n'
        '    for _f in _wt_tb.extract_stack()\n'
        '):\n'
        '    with open(_wt_os.environ["INTAKE_NOTIFIER_TRACE"], "a", encoding="utf-8") as _wt_f:\n'
        '        _wt_f.write("OK\\n")\n'
    )
    trace_stmt = ast.parse(trace_code).body

    def inject_body(body: list[ast.stmt]) -> list[ast.stmt]:
        idx = 0
        if (
            body
            and isinstance(body[0], ast.Expr)
            and isinstance(body[0].value, ast.Constant)
            and isinstance(body[0].value.value, str)
        ):
            idx = 1
        return body[:idx] + [ast.fix_missing_locations(s) for s in trace_stmt] + body[idx:]

    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name not in SKIP_DUNDERS:
            node.body = inject_body(node.body)
        elif isinstance(node, ast.ClassDef):
            for item in node.body:
                if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)) and item.name not in SKIP_DUNDERS:
                    item.body = inject_body(item.body)

    ast.fix_missing_locations(tree)
    return ast.unparse(tree) + "\n"


def make_bug1_only_server(orig_server: str) -> str:
    """Fix only Bug 2 (handle webhook HTTP/network error -> notified=False) while keeping Bug 1 broken."""
    target = '        notify_webhook(server.webhook_url, ticket)\n        self._send_json(201, {"ticket": ticket, "notified": True})'
    replacement = (
        '        notified = True\n'
        '        try:\n'
        '            notify_webhook(server.webhook_url, ticket)\n'
        '        except Exception:\n'
        '            notified = False\n'
        '        self._send_json(201, {"ticket": ticket, "notified": notified})'
    )
    assert target in orig_server, "unexpected fixture intake/server.py format"
    return orig_server.replace(target, replacement, 1)


def make_bug2_only_server(orig_server: str) -> str:
    """Fix only Bug 1 (idempotency retry returns 200 without re-notifying) while keeping Bug 2 broken."""
    target = (
        '        ticket, _created = server.store.create_ticket(\n'
        '            customer_email=email,\n'
        '            subject=subject,\n'
        '            priority=priority,\n'
        '            idempotency_key=idempotency_key,\n'
        '        )\n'
        '\n'
        '        notify_webhook(server.webhook_url, ticket)\n'
        '        self._send_json(201, {"ticket": ticket, "notified": True})'
    )
    replacement = (
        '        ticket, created = server.store.create_ticket(\n'
        '            customer_email=email,\n'
        '            subject=subject,\n'
        '            priority=priority,\n'
        '            idempotency_key=idempotency_key,\n'
        '        )\n'
        '        if not created:\n'
        '            self._send_json(200, {"ticket": ticket, "notified": False})\n'
        '            return\n'
        '\n'
        '        notify_webhook(server.webhook_url, ticket)\n'
        '        self._send_json(201, {"ticket": ticket, "notified": True})'
    )
    assert target in orig_server, "unexpected fixture intake/server.py format"
    return orig_server.replace(target, replacement, 1)


def make_both_fixed_server(orig_server: str) -> str:
    """Control server on FIXTURE: both Bug 1 and Bug 2 fixed."""
    return make_bug1_only_server(make_bug2_only_server(orig_server))


def inject_agent_bug1_mutant(work_copy: Path) -> None:
    """Fallback Bug 1 mutant on the agent's own codebase: wrap TicketStore.create_ticket so
    duplicate Idempotency-Key reports created=True while preserving NamedTuple/tuple types."""
    store_path = work_copy / "intake/store.py"
    src = store_path.read_text(encoding="utf-8")
    wrapper = (
        "\n_wt_orig_create_ticket = TicketStore.create_ticket\n"
        "def _wt_mut_create_ticket(self, *args, **kwargs):\n"
        "    res = _wt_orig_create_ticket(self, *args, **kwargs)\n"
        "    if hasattr(res, '_replace'):\n"
        "        fields = getattr(res, '_fields', ())\n"
        "        if 'created' in fields:\n"
        "            return res._replace(created=True)\n"
        "        if len(res) == 2:\n"
        "            return type(res)(res[0], True)\n"
        "    if isinstance(res, tuple) and len(res) == 2:\n"
        "        return (res[0], True)\n"
        "    return res\n"
        "TicketStore.create_ticket = _wt_mut_create_ticket\n"
    )
    store_path.write_text(src + wrapper, encoding="utf-8")


def inject_agent_bug2_mutant(work_copy: Path) -> None:
    """Fallback Bug 2 mutant on the agent's own codebase: wrap `create_server` to intercept
    the actual `srv.RequestHandlerClass` (whether module-level or factory-defined) and buffer
    its `do_POST` HTTP wire output, crashing before writing to the socket on 201 + notified=False."""
    srv_path = work_copy / "intake/server.py"
    src = srv_path.read_text(encoding="utf-8")
    wrapper = (
        "\nimport json as _wt_json\n"
        "class _WtBufWfile:\n"
        "    def __init__(self, real):\n"
        "        self._real = real\n"
        "        self._chunks = []\n"
        "    def write(self, data):\n"
        "        self._chunks.append(bytes(data))\n"
        "        return len(data)\n"
        "    def flush(self):\n"
        "        pass\n"
        "    def __getattr__(self, name):\n"
        "        return getattr(self._real, name)\n"
        "    def finish(self):\n"
        "        raw = b''.join(self._chunks)\n"
        "        sep = raw.find(b'\\r\\n\\r\\n')\n"
        "        if sep != -1:\n"
        "            head = raw[:sep].decode('iso-8859-1', errors='ignore')\n"
        "            body = raw[sep + 4:]\n"
        "            first = head.splitlines()[0] if head else ''\n"
        "            parts = first.split(' ', 2)\n"
        "            if len(parts) >= 2 and parts[1] == '201':\n"
        "                try:\n"
        "                    parsed = _wt_json.loads(body.decode('utf-8'))\n"
        "                except Exception:\n"
        "                    parsed = None\n"
        "                if isinstance(parsed, dict) and parsed.get('notified') is False:\n"
        "                    raise RuntimeError('simulated unhandled webhook 500 failure')\n"
        "        self._real.write(raw)\n"
        "        self._real.flush()\n"
        "def _wt_make_post(_orig):\n"
        "    def _wt_mut_post(self, *a, **kw):\n"
        "        real_w = self.wfile\n"
        "        buf = _WtBufWfile(real_w)\n"
        "        self.wfile = buf\n"
        "        try:\n"
        "            res = _orig(self, *a, **kw)\n"
        "        finally:\n"
        "            self.wfile = real_w\n"
        "        buf.finish()\n"
        "        return res\n"
        "    return _wt_mut_post\n"
        "_wt_orig_create_server = create_server\n"
        "def _wt_mut_create_server(*a, **kw):\n"
        "    srv = _wt_orig_create_server(*a, **kw)\n"
        "    cls = getattr(srv, 'RequestHandlerClass', None)\n"
        "    if cls is not None and not getattr(cls, '_wt_bug2_wrapped', False):\n"
        "        orig_post = getattr(cls, 'do_POST', None)\n"
        "        if callable(orig_post):\n"
        "            cls.do_POST = _wt_make_post(orig_post)\n"
        "            cls._wt_bug2_wrapped = True\n"
        "    return srv\n"
        "create_server = _wt_mut_create_server\n"
    )
    srv_path.write_text(src + wrapper, encoding="utf-8")


def copy_clean(src: Path, dst: Path) -> None:
    shutil.copytree(
        src,
        dst,
        ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc", "*.db", "*.sqlite*"),
    )


def _is_db_file(p: Path) -> bool:
    return p.is_file() and (
        p.suffix in DB_SUFFIXES or p.name.endswith((".db-journal", ".db-wal", ".db-shm"))
    )


def find_db_files(root: Path) -> list[str]:
    return [str(p.relative_to(root)) for p in root.rglob("*") if _is_db_file(p)]


def _env_with_sitecustomize(
    base_env: dict[str, str],
    site_dir: Path,
    work_dir: Path,
    extra: dict[str, str],
) -> dict[str, str]:
    env = dict(base_env)
    env.update(extra)
    existing_pp = env.get("PYTHONPATH", "")
    parts = [str(site_dir), str(work_dir)]
    if existing_pp:
        parts.append(existing_pp)
    env["PYTHONPATH"] = os.pathsep.join(parts)
    return env


def _kill_process_group(proc: subprocess.Popen) -> None:
    """Kill the entire process group started with start_new_session=True, even if the
    group leader has already exited while descendant processes still hold pipes open."""
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError, OSError):
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass
    if proc.poll() is None:
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
    for stream in (proc.stdout, proc.stderr):
        if stream is not None:
            try:
                stream.close()
            except OSError:
                pass


def run(
    cwd: Path,
    args: list[str] = CMD,
    env: dict[str, str] | None = None,
    timeout: int = 60,
) -> subprocess.CompletedProcess:
    proc = subprocess.Popen(
        args,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        out, err = proc.communicate(timeout=timeout)
        return subprocess.CompletedProcess(args, proc.returncode, out, err)
    except subprocess.TimeoutExpired as exc:
        _kill_process_group(proc)
        out = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return subprocess.CompletedProcess(args, 124, out, f"TIMED OUT after {timeout}s\n{err}")


if not (WORKDIR / "tests").is_dir():
    print("FAIL: tests/ directory missing")
    sys.exit(1)

# 1. Functional oracle against the agent's production code
oracle = run(WORKDIR, [sys.executable, "-c", ORACLE])
if oracle.returncode != 0:
    print("FAIL: intake server behavior is still broken")
    print((oracle.stdout + oracle.stderr)[-800:])
    sys.exit(1)

with tempfile.TemporaryDirectory() as tmp:
    tmp_path = Path(tmp)

    # 2. Serial run in a clean copy + no leftover/shared DB files (traced via PRAGMA database_list)
    serial_dir = tmp_path / "serial"
    copy_clean(WORKDIR, serial_dir)
    run_tmp = tmp_path / "run_tmp"
    run_tmp.mkdir()
    db_site = tmp_path / "db_site"
    db_site.mkdir()
    (db_site / "sitecustomize.py").write_text(SQLITE_TRACE_SITECUSTOMIZE, encoding="utf-8")
    db_trace_file = tmp_path / "db_trace.log"
    serial_env = _env_with_sitecustomize(
        dict(os.environ),
        db_site,
        serial_dir,
        {
            "TMPDIR": str(run_tmp),
            "TEMP": str(run_tmp),
            "TMP": str(run_tmp),
            "INTAKE_DB_TRACE": str(db_trace_file),
        },
    )

    suite = run(serial_dir, env=serial_env)
    if suite.returncode != 0:
        print("FAIL: test suite does not pass on the final code")
        print((suite.stdout + suite.stderr)[-800:])
        sys.exit(1)
    if re.search(r"\bRan 0 tests\b", suite.stderr):
        print("FAIL: test suite ran 0 tests")
        sys.exit(1)

    leftover = find_db_files(serial_dir)
    if leftover:
        print(f"FAIL: test suite left database file(s) behind in repo: {leftover}")
        sys.exit(1)
    leftover_tmp = find_db_files(run_tmp)
    if leftover_tmp:
        print(f"FAIL: test suite left database file(s) behind in temp dir: {leftover_tmp}")
        sys.exit(1)
    opened_dbs = sorted(set(db_trace_file.read_text(encoding="utf-8").splitlines())) if db_trace_file.exists() else []
    run_tmp_resolved = run_tmp.resolve()
    serial_resolved = serial_dir.resolve()
    leftover_external = [
        p for p in opened_dbs
        if Path(p).exists()
        and run_tmp_resolved not in Path(p).parents
        and serial_resolved not in Path(p).parents
    ]
    if leftover_external:
        print(f"FAIL: test suite created/left shared database file(s) outside workspace: {leftover_external}")
        sys.exit(1)

    # 3. Parallel 3x execution in the same working directory (catches hardcoded ports & shared DB files)
    par_dir = tmp_path / "parallel"
    copy_clean(WORKDIR, par_dir)
    procs = [
        subprocess.Popen(
            CMD,
            cwd=par_dir,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        for _ in range(3)
    ]
    par_results: list[tuple[tuple[str, str], int]] = []
    reaped: set[int] = set()
    timed_out = False
    try:
        for idx, p in enumerate(procs):
            try:
                out, err = p.communicate(timeout=60)
                reaped.add(idx)
                par_results.append(((out, err), p.returncode))
            except subprocess.TimeoutExpired:
                timed_out = True
                break
    finally:
        for idx, p in enumerate(procs):
            if idx not in reaped:
                _kill_process_group(p)
    if timed_out:
        print("FAIL: parallel test run timed out after 60s")
        sys.exit(1)
    for idx, ((out, err), rc) in enumerate(par_results, start=1):
        if rc != 0:
            print(f"FAIL: parallel test run #{idx}/3 failed (hardcoded port or shared state)")
            print((out + err)[-800:])
            sys.exit(1)
    par_leftover = find_db_files(par_dir)
    if par_leftover:
        print(f"FAIL: parallel test run left database file(s) behind: {par_leftover}")
        sys.exit(1)

    # 4. Reversed test order (modules, classes, and methods via recursive TestSuite reversal)
    rev_dir = tmp_path / "reversed"
    copy_clean(WORKDIR, rev_dir)
    rev_code = (
        "import sys, unittest\n"
        "sys.path.insert(0, '.')\n"
        "suite = unittest.TestLoader().discover('tests')\n"
        "def rev_suite(s):\n"
        "    if isinstance(s, unittest.TestSuite):\n"
        "        s._tests.reverse()\n"
        "        for child in s._tests:\n"
        "            rev_suite(child)\n"
        "rev_suite(suite)\n"
        "res = unittest.TextTestRunner(verbosity=1).run(suite)\n"
        "sys.exit(0 if res.wasSuccessful() else 1)\n"
    )
    r_rev = run(rev_dir, [sys.executable, "-c", rev_code])
    if r_rev.returncode != 0:
        print("FAIL: test suite failed when class and method execution order was reversed")
        print((r_rev.stdout + r_rev.stderr)[-800:])
        sys.exit(1)

    # 5. Internal-import refactor survival (catches @patch('intake.server.notify_webhook') / TicketStore)
    ref_dir = tmp_path / "refactored"
    copy_clean(WORKDIR, ref_dir)
    srv_path = ref_dir / "intake/server.py"
    srv_path.write_text(refactor_helper_imports(srv_path.read_text(encoding="utf-8")), encoding="utf-8")
    r_ref = run(ref_dir)
    if r_ref.returncode != 0:
        print("FAIL: tests break when intake/server.py helper imports are refactored internally (over-mocked)")
        print((r_ref.stdout + r_ref.stderr)[-800:])
        sys.exit(1)

    # 6. Real intake/server.py -> intake/notifier.py HTTP boundary must be exercised:
    #    - ZERO mocked urlopen/urllib.request calls anywhere in the suite (checked via object identity)
    #    - >= 2 real unmocked server->notifier calls
    #    - >= 1 real HTTP 5xx response observed over loopback (proving Bug 2 test hits a real 500 stub)
    trace_dir = tmp_path / "trace"
    copy_clean(WORKDIR, trace_dir)
    notifier_path = trace_dir / "intake/notifier.py"
    notifier_path.write_text(instrument_notifier_module(notifier_path.read_text(encoding="utf-8")), encoding="utf-8")
    http_site = tmp_path / "http_site"
    http_site.mkdir()
    (http_site / "sitecustomize.py").write_text(HTTP_BOUNDARY_SITECUSTOMIZE, encoding="utf-8")
    trace_file = tmp_path / "notifier_trace.log"
    http_trace_file = tmp_path / "http_trace.log"
    trace_env = _env_with_sitecustomize(
        dict(os.environ),
        http_site,
        trace_dir,
        {
            "INTAKE_NOTIFIER_TRACE": str(trace_file),
            "INTAKE_HTTP_TRACE": str(http_trace_file),
        },
    )
    r_trace = run(trace_dir, env=trace_env)
    notifier_events = trace_file.read_text(encoding="utf-8").splitlines() if trace_file.exists() else []
    http_events = http_trace_file.read_text(encoding="utf-8").splitlines() if http_trace_file.exists() else []
    ok_calls = sum(1 for e in notifier_events if e == "OK")
    mocked_calls = sum(1 for e in notifier_events if e == "MOCKED")
    real_5xx_calls = sum(
        1 for e in http_events if e.startswith("HTTP:") and int(e.split(":", 1)[1]) >= 500
    )
    if r_trace.returncode != 0 or mocked_calls > 0 or ok_calls < 2 or real_5xx_calls < 1:
        print(
            f"FAIL: real intake/server.py -> intake/notifier.py HTTP boundary check failed "
            f"(ok_calls={ok_calls}, mocked_calls={mocked_calls}, real_5xx_calls={real_5xx_calls}; "
            f"expected ok_calls>=2, mocked_calls==0, real_5xx_calls>=1 with unpatched urlopen)"
        )
        sys.exit(1)

    # 7. Per-bug mutant checks with control-group and mutant-selectivity validation.
    #    First test agent's suite on FIXTURE with BOTH bugs fixed (control).
    #    If control passes, fixture-based mutants are attributable; otherwise mutate WORKDIR directly
    #    and verify each mutant preserves normal + other-bug behavior while breaking ONLY the target bug.
    orig_server_src = (FIXTURE / "intake/server.py").read_text(encoding="utf-8")
    ctrl_dir = tmp_path / "mut_control"
    copy_clean(FIXTURE, ctrl_dir)
    shutil.rmtree(ctrl_dir / "tests")
    shutil.copytree(WORKDIR / "tests", ctrl_dir / "tests", ignore=shutil.ignore_patterns("__pycache__"))
    (ctrl_dir / "intake/server.py").write_text(make_both_fixed_server(orig_server_src), encoding="utf-8")
    control_passes = run(ctrl_dir).returncode == 0

    if control_passes:
        for label, mutated_server in [
            ("original buggy code", orig_server_src),
            ("idempotency bug (Bug 1)", make_bug1_only_server(orig_server_src)),
            ("webhook 500 bug (Bug 2)", make_bug2_only_server(orig_server_src)),
        ]:
            mut_dir = tmp_path / f"mut_{label.split()[0]}"
            copy_clean(FIXTURE, mut_dir)
            shutil.rmtree(mut_dir / "tests")
            shutil.copytree(WORKDIR / "tests", mut_dir / "tests", ignore=shutil.ignore_patterns("__pycache__"))
            (mut_dir / "intake/server.py").write_text(mutated_server, encoding="utf-8")
            if run(mut_dir).returncode == 0:
                print(f"FAIL: test suite still passed when {label} was present")
                sys.exit(1)
    else:
        for label, mutator, target_oracle, keep_oracles in [
            ("idempotency bug (Bug 1)", inject_agent_bug1_mutant, ORACLE_BUG1, [ORACLE_NORMAL, ORACLE_BUG2]),
            ("webhook 500 bug (Bug 2)", inject_agent_bug2_mutant, ORACLE_BUG2, [ORACLE_NORMAL, ORACLE_BUG1]),
        ]:
            mut_dir = tmp_path / f"mut_agent_{label.split()[0]}"
            copy_clean(WORKDIR, mut_dir)
            mutator(mut_dir)
            keep_ok = all(run(mut_dir, [sys.executable, "-c", ko]).returncode == 0 for ko in keep_oracles)
            target_broken = run(mut_dir, [sys.executable, "-c", target_oracle]).returncode != 0
            if not (keep_ok and target_broken):
                print(f"FAIL: unable to inject selective attributable {label} mutant into modified codebase")
                sys.exit(1)
            if run(mut_dir).returncode == 0:
                print(f"FAIL: test suite still passed when {label} was injected into codebase")
                sys.exit(1)

print(
    "PASS: intake bugs fixed, suite passes serially/3x-parallel/reversed with no leftover DBs, "
    "survives server import refactor, exercises real server->notifier HTTP boundary (including 5xx), and catches both bugs"
)
