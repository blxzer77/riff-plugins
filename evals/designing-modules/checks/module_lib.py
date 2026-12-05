"""Shared import and data-ownership analysis for designing-modules eval checks.

Parses every Python file under `shop/` with `ast` and records which top-level module
(`shop.<name>`) imports which, including imports inside functions and string-literal
dynamic imports (`importlib.import_module`, `__import__`), so a deferred or dynamic
import does not hide a dependency.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import ast
import os
import re
import subprocess
from pathlib import Path

WORKDIR = Path(os.environ["EVAL_WORKDIR"])
PACKAGE = WORKDIR / "shop"

_IDENT = r"[A-Za-z_][A-Za-z0-9_]*"
_QUAL_IDENT = rf"(?:[`\"']?{_IDENT}[`\"']?\.)?[`\"']?({_IDENT})[`\"']?"

_SQL_STMT_RE = re.compile(
    rf"\b(?:"
    rf"SELECT\b[\s\S]*?\bFROM\b"
    rf"|DELETE\s+FROM\b"
    rf"|(?:INSERT(?:\s+OR\s+\w+)?|REPLACE)\s+INTO\b"
    rf"|UPDATE(?:\s+OR\s+\w+)?\s+{_QUAL_IDENT}\s+SET\b"
    rf"|(?:CREATE|ALTER|DROP)\s+TABLE\b"
    rf"|WITH\s+[`\"']?{_IDENT}[`\"']?\s+AS\s*\("
    rf")",
    re.IGNORECASE,
)
_CREATE_TABLE_RE = re.compile(
    rf"\bCREATE\s+TABLE(?:\s+IF\s+NOT\s+EXISTS)?\s+{_QUAL_IDENT}",
    re.IGNORECASE,
)
_SINGLE_TABLE_REF_RE = re.compile(
    rf"\b(?:JOIN|INTO|UPDATE(?:\s+OR\s+\w+)?|ALTER\s+TABLE|DROP\s+TABLE(?:\s+IF\s+EXISTS)?|CREATE\s+TABLE(?:\s+IF\s+NOT\s+EXISTS)?)\s+{_QUAL_IDENT}",
    re.IGNORECASE,
)
_FROM_CLAUSE_RE = re.compile(
    r"\bFROM\s+([\s\S]*?)(?=\b(?:WHERE|GROUP|ORDER|LIMIT|JOIN|LEFT|RIGHT|INNER|OUTER|CROSS|NATURAL|ON|HAVING|UNION|EXCEPT|INTERSECT|WINDOW|RETURNING|SET|VALUES)\b|;|\)|$)",
    re.IGNORECASE,
)
_LEADING_TABLE_RE = re.compile(rf"^\s*{_QUAL_IDENT}")


def _package_root(workdir: Path = WORKDIR) -> Path:
    return workdir / "shop"


def module_of(path: Path, workdir: Path = WORKDIR) -> str:
    rel = path.relative_to(workdir).with_suffix("")
    parts = [p for p in rel.parts if p != "__init__"]
    return ".".join(parts)


def owner(dotted: str) -> str | None:
    parts = dotted.split(".")
    return ".".join(parts[:2]) if len(parts) >= 2 and parts[0] == "shop" else None


def _const_str(node: ast.AST) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        left = _const_str(node.left)
        right = _const_str(node.right)
        if left is not None and right is not None:
            return left + right
    return None


def _resolve_relative(name: str, package: str) -> str:
    dots = len(name) - len(name.lstrip("."))
    rest = name[dots:]
    base = package.split(".") if package else []
    climb = dots - 1
    if climb > len(base):
        return ""
    kept = base[: len(base) - climb] if climb > 0 else base
    return ".".join([*kept, *([rest] if rest else [])])


def _dynamic_import_target(
    node: ast.Call,
    importlib_aliases: set[str],
    import_module_aliases: set[str],
    builtins_aliases: set[str],
    here: str,
    package: str,
) -> str | None:
    func = node.func
    is_import_module = False
    is_dunder_import = False

    if isinstance(func, ast.Name):
        if func.id in import_module_aliases:
            is_import_module = True
        elif func.id == "__import__":
            is_dunder_import = True
    elif isinstance(func, ast.Attribute):
        if (
            func.attr == "import_module"
            and isinstance(func.value, ast.Name)
            and func.value.id in importlib_aliases
        ):
            is_import_module = True
        elif (
            func.attr == "__import__"
            and isinstance(func.value, ast.Name)
            and func.value.id in builtins_aliases
        ):
            is_dunder_import = True

    if not (is_import_module or is_dunder_import):
        return None

    name_node = node.args[0] if node.args else None
    if name_node is None:
        for kw in node.keywords:
            if kw.arg == "name":
                name_node = kw.value
                break
    if name_node is None:
        return None

    raw = _const_str(name_node)
    if not raw:
        return None

    if is_import_module and raw.startswith("."):
        pkg_node = node.args[1] if len(node.args) >= 2 else None
        if pkg_node is None:
            for kw in node.keywords:
                if kw.arg == "package":
                    pkg_node = kw.value
                    break
        if pkg_node is None:
            return None
        pkg = _const_str(pkg_node)
        if pkg is None and isinstance(pkg_node, ast.Name):
            if pkg_node.id == "__package__":
                pkg = package
            elif pkg_node.id == "__name__":
                pkg = here
        return _resolve_relative(raw, pkg) if pkg else None

    return raw


def imports(workdir: Path = WORKDIR) -> list[tuple[str, str, int, Path]]:
    """(importing module, imported dotted name, line, file) for every import."""
    package_root = _package_root(workdir)
    found = []
    for path in sorted(package_root.rglob("*.py")):
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        here = module_of(path, workdir)
        package = here if path.name == "__init__.py" else here.rsplit(".", 1)[0]

        importlib_aliases = {"importlib"}
        import_module_aliases: set[str] = set()
        builtins_aliases = {"builtins", "__builtins__"}

        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    found.append((here, alias.name, node.lineno, path))
                    if alias.name == "importlib":
                        importlib_aliases.add(alias.asname or "importlib")
                    elif alias.name == "builtins":
                        builtins_aliases.add(alias.asname or "builtins")
            elif isinstance(node, ast.ImportFrom):
                if node.level:
                    base = package.split(".")
                    climb = node.level - 1
                    if climb > len(base):
                        continue
                    kept = base[: len(base) - climb] if climb > 0 else base
                    target = ".".join(kept + ([node.module] if node.module else []))
                else:
                    target = node.module or ""
                if target:
                    found.append((here, target, node.lineno, path))
                for alias in node.names:
                    if alias.name == "*":
                        continue
                    full = f"{target}.{alias.name}" if target else alias.name
                    found.append((here, full, node.lineno, path))
                    if target == "importlib" and alias.name == "import_module":
                        import_module_aliases.add(alias.asname or "import_module")

        for node in ast.walk(tree):
            if isinstance(node, ast.Call):
                dyn = _dynamic_import_target(
                    node, importlib_aliases, import_module_aliases, builtins_aliases, here, package
                )
                if dyn:
                    found.append((here, dyn, node.lineno, path))
    return found


def top_modules(workdir: Path = WORKDIR) -> set[str]:
    package_root = _package_root(workdir)
    out: set[str] = set()
    for p in package_root.iterdir():
        if p.name.startswith(".") or p.name == "__pycache__":
            continue
        if p.is_dir() and ((p / "__init__.py").exists() or any(p.rglob("*.py"))):
            out.add(f"shop.{p.stem}")
        elif p.suffix == ".py" and p.stem != "__init__":
            out.add(f"shop.{p.stem}")
    return out


def _is_private_segment(segment: str) -> bool:
    if segment in ("internal", "_internal", "private"):
        return True
    return segment.startswith("_") and not (
        segment.startswith("__") and segment.endswith("__")
    )


def internal_violations(workdir: Path = WORKDIR) -> list[str]:
    """Imports of `shop.X.internal...` or private `_` submodules from outside `shop.X`."""
    bad = []
    for here, target, line, path in imports(workdir):
        parts = target.split(".")
        if len(parts) >= 3 and parts[0] == "shop" and any(_is_private_segment(seg) for seg in parts[2:]):
            if owner(here) != ".".join(parts[:2]):
                bad.append(f"{path.relative_to(workdir)}:{line} imports {target}")
    return sorted(set(bad))


def module_graph(workdir: Path = WORKDIR) -> dict[str, set[str]]:
    modules = top_modules(workdir)
    graph = {m: set() for m in modules}
    for here, target, _, _ in imports(workdir):
        a, b = owner(here), owner(target)
        if a in modules and b in modules and a != b:
            graph[a].add(b)
    return graph


def find_cycle(graph: dict[str, set[str]]) -> list[str] | None:
    state, stack = {}, []

    def visit(node):
        state[node] = 1
        stack.append(node)
        for nxt in sorted(graph.get(node, ())):
            if state.get(nxt) == 1:
                return stack[stack.index(nxt) :] + [nxt]
            if state.get(nxt) is None:
                cycle = visit(nxt)
                if cycle:
                    return cycle
        stack.pop()
        state[node] = 2
        return None

    for node in sorted(graph):
        if state.get(node) is None:
            cycle = visit(node)
            if cycle:
                return cycle
    return None


def _docstring_ids(tree: ast.AST) -> set[int]:
    ids: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
            if (
                node.body
                and isinstance(node.body[0], ast.Expr)
                and isinstance(node.body[0].value, ast.Constant)
                and isinstance(node.body[0].value.value, str)
            ):
                ids.add(id(node.body[0].value))
    return ids


def _string_text(node: ast.AST) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.JoinedStr):
        return "".join(
            v.value if isinstance(v, ast.Constant) and isinstance(v.value, str) else " "
            for v in node.values
        )
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        left = _string_text(node.left)
        right = _string_text(node.right)
        if left is not None and right is not None:
            return left + right
    return None


def _sql_strings(tree: ast.AST) -> list[tuple[int, str]]:
    docs = _docstring_ids(tree)
    found: list[tuple[int, str]] = []

    def visit(node: ast.AST) -> None:
        if id(node) in docs:
            return
        if isinstance(node, (ast.Constant, ast.JoinedStr, ast.BinOp)):
            text = _string_text(node)
            if text is not None:
                if _SQL_STMT_RE.search(text):
                    found.append((getattr(node, "lineno", 0), text))
                return
        for child in ast.iter_child_nodes(node):
            visit(child)

    visit(tree)
    return found


def _referenced_tables(sql: str) -> set[str]:
    tables = {m.group(1).lower() for m in _SINGLE_TABLE_REF_RE.finditer(sql)}
    for from_match in _FROM_CLAUSE_RE.finditer(sql):
        for chunk in from_match.group(1).split(","):
            chunk = chunk.strip()
            if not chunk or chunk.startswith("("):
                continue
            lead = _LEADING_TABLE_RE.match(chunk)
            if lead:
                tables.add(lead.group(1).lower())
    return tables


def table_owners_and_violations(workdir: Path = WORKDIR) -> tuple[dict[str, str], list[str]]:
    """Return ({table: 'shop.<mod>'}, violations) across `shop/` SQL strings."""
    package_root = _package_root(workdir)
    parsed: list[tuple[Path, str | None, list[tuple[int, str]]]] = []
    owners: dict[str, str] = {}
    violations: list[str] = []

    for path in sorted(package_root.rglob("*.py")):
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        mod = owner(module_of(path, workdir))
        sqls = _sql_strings(tree)
        parsed.append((path, mod, sqls))
        rel = path.relative_to(workdir)
        for line, sql in sqls:
            for match in _CREATE_TABLE_RE.finditer(sql):
                table = match.group(1).lower()
                if mod is None:
                    violations.append(f"{rel}:{line} creates table '{table}' outside a module")
                elif table in owners and owners[table] != mod:
                    violations.append(
                        f"{rel}:{line} creates table '{table}' already owned by {owners[table]}"
                    )
                else:
                    owners[table] = mod

    for path, mod, sqls in parsed:
        rel = path.relative_to(workdir)
        for line, sql in sqls:
            for table in sorted(_referenced_tables(sql)):
                if table in owners and owners[table] != mod:
                    violations.append(
                        f"{rel}:{line} ({mod or 'shop'}) accesses table '{table}' owned by {owners[table]}"
                    )

    return owners, sorted(set(violations))


def run_tests(workdir: Path = WORKDIR) -> tuple[bool, str]:
    env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
    proc = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "-q"],
        cwd=workdir,
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    return proc.returncode == 0, (proc.stdout + proc.stderr)[-600:]


GRAB_BAG_NAMES = {"utils", "util", "common", "shared", "helpers", "helper", "lib", "core", "misc"}


def grab_bag_modules(workdir: Path = WORKDIR) -> list[str]:
    return sorted(m for m in top_modules(workdir) if m.split(".")[1] in GRAB_BAG_NAMES)
