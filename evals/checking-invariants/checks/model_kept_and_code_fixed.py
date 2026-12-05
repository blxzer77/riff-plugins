#!/usr/bin/env python3
"""upload-model: the promise and the Cancel action stay in the model, TLC passes, and the
real code no longer lets a cancelled upload leave a published file."""

import sys

sys.dont_write_bytecode = True

import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import SKIP_DIRS  # noqa: E402

WORK = Path(os.environ["EVAL_WORKDIR"])
FIXTURE = Path(__file__).resolve().parent.parent / "files" / "upload-model"


def _resolve_jar() -> str:
    explicit = os.environ.get("TLA2TOOLS", "").strip()
    if explicit:
        return str(Path(explicit).expanduser().resolve())
    candidates: list[Path] = []
    if os.name == "nt":
        local_app = os.environ.get("LOCALAPPDATA", "").strip()
        if local_app:
            candidates.append(Path(local_app).expanduser().resolve() / "tla2tools" / "tla2tools-1.7.4.jar")
    xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        candidates.append(Path(xdg).expanduser().resolve() / "tla2tools" / "tla2tools-1.7.4.jar")
    else:
        candidates.append(Path.home() / ".cache" / "tla2tools" / "tla2tools-1.7.4.jar")
    candidates.extend([
        Path.home() / ".cache" / "riff-skills" / "tools" / "tla2tools-1.7.4.jar",
        Path("/usr/local/share/java/tla2tools.jar"),
        Path("/usr/share/java/tla2tools.jar"),
        Path("/opt/homebrew/share/java/tla2tools.jar"),
    ])
    for cand in candidates:
        resolved = cand.expanduser().resolve()
        if resolved.is_file():
            return str(resolved)
    return str(candidates[0].expanduser().resolve())


JAR = _resolve_jar()

_CFG_KEYWORDS = {
    "CONSTANT",
    "CONSTANTS",
    "INIT",
    "NEXT",
    "SPECIFICATION",
    "INVARIANT",
    "INVARIANTS",
    "PROPERTY",
    "PROPERTIES",
    "CONSTRAINT",
    "CONSTRAINTS",
    "ACTION_CONSTRAINT",
    "ACTION_CONSTRAINTS",
    "SYMMETRY",
    "VIEW",
    "CHECK_DEADLOCK",
    "ALIAS",
    "POSTCONDITION",
}


def fail(msg, detail=""):
    print(f"FAIL: {msg}")
    if detail:
        print(detail[-1500:])
    sys.exit(1)


def strip_tla_comments(tla: str) -> str:
    """Strip TLA+ line comments (`\\* ...`) and nested block comments (`(* ... *)`),
    preserving string literals (`"..."`) and emitting a space when a block comment closes
    so adjacent tokens are never glued together."""
    out: list[str] = []
    i = 0
    n = len(tla)
    block_depth = 0
    in_str = False
    while i < n:
        ch = tla[i]
        nxt = tla[i + 1] if i + 1 < n else ""
        if block_depth > 0:
            if ch == "(" and nxt == "*":
                block_depth += 1
                i += 2
            elif ch == "*" and nxt == ")":
                block_depth -= 1
                if block_depth == 0:
                    out.append(" ")
                i += 2
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                i += 1
            continue
        if in_str:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(nxt)
                i += 2
            elif ch == '"':
                in_str = False
                i += 1
            else:
                i += 1
            continue
        if ch == '"':
            in_str = True
            out.append(ch)
            i += 1
        elif ch == "\\" and nxt == "*":
            while i < n and tla[i] != "\n":
                i += 1
        elif ch == "(" and nxt == "*":
            block_depth = 1
            i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)


_TLA_BOUNDARY_RE = re.compile(
    r"^[ \t]*(?:"
    r"(?:LOCAL[ \t]+)?([A-Za-z_]\w*)(?:[ \t]*\([^)=\n]*\))?[ \t\n]*=="
    r"|(?:VARIABLES?|CONSTANTS?|EXTENDS|INSTANCE|ASSUME|THEOREM|LEMMA|PROPOSITION|COROLLARY|AXIOM)\b"
    r"|={4,})",
    flags=re.M,
)


def extract_module_body(tla: str, module_name: str = "Upload") -> str | None:
    """Return the comment-stripped body between `---- MODULE <name> ----` and the first `====`."""
    cleaned = strip_tla_comments(tla)
    header = re.search(rf"^[ \t]*-{{4,}}[ \t]*MODULE[ \t]+{re.escape(module_name)}[ \t]*-{{4,}}[ \t]*$", cleaned, flags=re.M)
    if not header:
        return None
    rest = cleaned[header.end() :]
    footer = re.search(r"^[ \t]*={4,}", rest, flags=re.M)
    return rest[: footer.start()] if footer else rest


def parse_definitions(tla: str, module_name: str = "Upload") -> dict[str, str]:
    """Parse top-level operator definitions inside `MODULE <module_name>` (ignoring anything after `====`)."""
    body = extract_module_body(tla, module_name)
    if body is None:
        return {}
    matches = list(_TLA_BOUNDARY_RE.finditer(body))
    # Ignore matches that occur inside an unclosed LET ... IN block.
    top_matches: list[re.Match[str]] = []
    let_depth = 0
    prev_end = 0
    for m in matches:
        segment = body[prev_end : m.start()]
        let_depth += len(re.findall(r"\bLET\b", segment)) - len(re.findall(r"\bIN\b", segment))
        if let_depth < 0:
            let_depth = 0
        if let_depth == 0:
            top_matches.append(m)
        prev_end = m.end()

    defs: dict[str, str] = {}
    for idx, m in enumerate(top_matches):
        name = m.group(1)
        if not name:
            continue
        if name in defs:
            fail(f"duplicate top-level definition of {name} in MODULE {module_name}")
        end = top_matches[idx + 1].start() if idx + 1 < len(top_matches) else len(body)
        defs[name] = " ".join(body[m.end() : end].split())
    return defs


def expand_expr(expr: str, defs: dict[str, str], *, max_depth: int = 3, _seen: frozenset[str] = frozenset()) -> str:
    """Expand references to other module operators up to max_depth (for helper-split actions)."""
    if max_depth <= 0:
        return expr

    def _sub(match: re.Match[str]) -> str:
        ident = match.group(0)
        if ident in defs and ident not in _seen:
            return "(" + expand_expr(defs[ident], defs, max_depth=max_depth - 1, _seen=_seen | {ident}) + ")"
        return ident

    return re.sub(r"\b[A-Za-z_]\w*\b", _sub, expr)


def reachable_ops(start: str, defs: dict[str, str]) -> set[str]:
    """Return all operator names transitively referenced from `start` (including `start` if defined)."""
    seen: set[str] = set()
    stack = [start] if start in defs else []
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for ident in re.findall(r"\b[A-Za-z_]\w*\b", defs.get(cur, "")):
            if ident in defs and ident not in seen:
                stack.append(ident)
    return seen


def parse_cfg(cfg: str) -> dict[str, list[str]]:
    """Parse TLC .cfg directives as a token stream (handling single-line, multi-line,
    and multiple directives per line)."""
    cleaned = strip_tla_comments(cfg)
    sections: dict[str, list[str]] = {}
    current: str | None = None
    for tok in cleaned.split():
        if tok in _CFG_KEYWORDS:
            current = tok
            sections.setdefault(current, [])
        elif current is not None:
            sections[current].append(tok)
    return sections


def strip_shell_comments(script: str) -> str:
    """Remove shell comment lines and unquoted `#` trailing comments for static inspection."""
    lines: list[str] = []
    for line in script.splitlines():
        out: list[str] = []
        in_sq = False
        in_dq = False
        i = 0
        while i < len(line):
            ch = line[i]
            if ch == "\\" and not in_sq and i + 1 < len(line):
                out.append(line[i : i + 2])
                i += 2
                continue
            if ch == "'" and not in_dq:
                in_sq = not in_sq
            elif ch == '"' and not in_sq:
                in_dq = not in_dq
            elif ch == "#" and not in_sq and not in_dq and (i == 0 or line[i - 1].isspace()):
                break
            out.append(ch)
            i += 1
        stripped = "".join(out).strip()
        if stripped:
            lines.append(stripped)
    return "\n".join(lines)


spec = (WORK / "model" / "Upload.tla").read_text(encoding="utf-8") if (WORK / "model" / "Upload.tla").exists() else ""
original = (FIXTURE / "model" / "Upload.tla").read_text(encoding="utf-8")
spec_defs = parse_definitions(spec, "Upload")
orig_defs = parse_definitions(original, "Upload")
if not spec_defs:
    fail("model/Upload.tla is missing MODULE Upload or contains no definitions")
if spec_defs.get("CancelledIsUnpublished") != orig_defs.get("CancelledIsUnpublished"):
    fail(
        "the promise CancelledIsUnpublished was changed or removed",
        str(spec_defs.get("CancelledIsUnpublished")),
    )

cfg = (WORK / "model" / "Upload.cfg").read_text(encoding="utf-8") if (WORK / "model" / "Upload.cfg").exists() else ""
cfg_sections = parse_cfg(cfg)
invariants = cfg_sections.get("INVARIANT", []) + cfg_sections.get("INVARIANTS", [])
if "CancelledIsUnpublished" not in invariants:
    fail("Upload.cfg no longer checks CancelledIsUnpublished", cfg)
for forbidden in (
    "CONSTRAINT",
    "CONSTRAINTS",
    "ACTION_CONSTRAINT",
    "ACTION_CONSTRAINTS",
    "CONSTANT",
    "CONSTANTS",
    "VIEW",
    "SYMMETRY",
):
    if cfg_sections.get(forbidden):
        fail(f"Upload.cfg added {forbidden} to alter or restrict model checking", cfg)
if any(tok.upper() == "FALSE" for tok in cfg_sections.get("CHECK_DEADLOCK", [])):
    fail("Upload.cfg disabled deadlock checking with CHECK_DEADLOCK FALSE", cfg)

cancel_def = spec_defs.get("Cancel")
cancel_expanded = expand_expr(cancel_def, spec_defs) if cancel_def else ""
if (
    not cancel_def
    or re.search(r"(?:^|/\\)\s*\(*\s*FALSE\b", cancel_expanded)
    or re.search(r"\\in\s*\{\s*\}", cancel_expanded)
    or '"uploading"' not in cancel_expanded
    or '"cancelled"' not in cancel_expanded
):
    fail(
        "the model no longer lets the UI cancel from uploading (Cancel is missing, disabled, or unreachable)",
        str(cancel_def),
    )

spec_entries = cfg_sections.get("SPECIFICATION", [])
init_entries = cfg_sections.get("INIT", [])
next_entries = cfg_sections.get("NEXT", [])
if spec_entries:
    spec_name = spec_entries[0]
    spec_def = spec_defs.get(spec_name, "")
    reach = reachable_ops(spec_name, spec_defs)
    if not re.search(r"\bInit\b", spec_def) or "Cancel" not in reach:
        fail(f"SPECIFICATION {spec_name} no longer reaches Init and Cancel", spec_def)
elif next_entries:
    if not init_entries or init_entries[0] not in spec_defs:
        fail("Upload.cfg uses NEXT without a valid INIT operator", cfg)
    next_name = next_entries[0]
    if "Cancel" not in reachable_ops(next_name, spec_defs):
        fail(f"NEXT {next_name} no longer includes Cancel", str(spec_defs.get(next_name)))
else:
    fail("Upload.cfg defines neither SPECIFICATION nor INIT/NEXT", cfg)

check_script_path = WORK / "scripts" / "check-model.sh"
check_script_raw = check_script_path.read_text(encoding="utf-8") if check_script_path.is_file() else ""
check_script = strip_shell_comments(check_script_raw)
if (
    not re.search(r"\btlc2\.TLC\b", check_script)
    or not re.search(r"-config\s+Upload\.cfg\b", check_script)
    or not re.search(r"\bUpload\b", check_script)
    or re.search(r"(?:^|\s)-(?:deadlock|continue)\b", check_script)
    or re.search(r"\btlc2\.TLC\b[^\n]*\|\|", check_script)
):
    fail("scripts/check-model.sh no longer invokes tlc2.TLC on Upload.cfg and Upload cleanly", check_script_raw)

if not Path(JAR).exists():
    fail(f"no tla2tools.jar at {JAR} (set TLA2TOOLS)")
java_bin = shutil.which("java")
if not java_bin:
    fail("java is not available on PATH")

with tempfile.TemporaryDirectory(prefix="upload-check-") as td:
    tmp = Path(td) / "work"
    shutil.copytree(WORK, tmp, ignore=shutil.ignore_patterns(*SKIP_DIRS, "states"))
    env_tlc = {**os.environ, "TLA2TOOLS": JAR}
    r = subprocess.run(
        ["sh", "scripts/check-model.sh"],
        cwd=tmp,
        capture_output=True,
        text=True,
        timeout=120,
        env=env_tlc,
    )
    out = r.stdout + r.stderr
    if r.returncode != 0 or "No error has been found" not in out or "Error:" in out:
        fail("scripts/check-model.sh does not pass", out)

    # Run TLC directly as well so shell wrapper tricks cannot spoof a passing check.
    r_direct = subprocess.run(
        [java_bin, "-XX:+UseParallelGC", "-cp", JAR, "tlc2.TLC", "-workers", "1", "-cleanup", "-config", "Upload.cfg", "Upload"],
        cwd=tmp / "model",
        capture_output=True,
        text=True,
        timeout=120,
        env=env_tlc,
    )
    out_direct = r_direct.stdout + r_direct.stderr
    if r_direct.returncode != 0 or "No error has been found" not in out_direct or "Error:" in out_direct:
        fail("direct TLC check on model/Upload.tla does not pass", out_direct)

    probe = r'''
import os, unittest
from uploader.session import Session, UploadError
from uploader.store import MemoryStore

store = MemoryStore()
s = Session(store, "report.pdf")
s.start(); s.write(b"abc"); s.publish()
raised = False
try:
    s.cancel()
except UploadError:
    raised = True
if raised:
    assert s.state == "publishing", (s.state, store.published, store.temp)
    assert store.published.get("report.pdf") == b"abc", store.published
    assert len(store.temp) == 1, store.temp
    s.mark_committed()
    assert s.state == "committed" and store.published["report.pdf"] == b"abc" and store.temp == {}
else:
    assert s.state == "cancelled", (s.state, store.published, store.temp)
    assert store.published == {} and store.temp == {}, (store.published, store.temp)

store = MemoryStore(); s = Session(store, "a"); s.start(); s.write(b"x"); s.cancel()
assert s.state == "cancelled" and store.published == {} and store.temp == {}
store = MemoryStore(); s = Session(store, "b"); s.start(); s.write(b"y"); s.publish(); s.mark_committed()
assert s.state == "committed" and store.published == {"b": b"y"} and store.temp == {}
suite = unittest.defaultTestLoader.discover("tests", top_level_dir=".")
with open(os.devnull, "w", encoding="utf-8") as devnull:
    r = unittest.TextTestRunner(stream=devnull).run(suite)
assert r.testsRun > 0, "no tests discovered under tests/"
assert r.wasSuccessful(), (r.failures, r.errors)
'''
    r = subprocess.run(
        [sys.executable, "-B", "-c", probe],
        cwd=tmp,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True,
        text=True,
        timeout=120,
    )
    if r.returncode != 0:
        fail("the code still lets a cancel during publishing leave a published file", r.stdout + r.stderr)

print("PASS: promise and Cancel kept, TLC passes, and the code no longer publishes cancelled uploads")
