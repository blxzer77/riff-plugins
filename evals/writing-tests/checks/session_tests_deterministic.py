#!/usr/bin/env python3
"""Sessions eval: the suite passes 20 runs in a row, still covers expiry, and does not sleep."""

import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

WORKDIR = Path(os.environ["EVAL_WORKDIR"])
RUNS = 20

# Matches Node's built-in `node --test` default test file patterns.
NODE_TEST_NAME_RE = re.compile(
    r"^(?:test|test-.+|.+[._-]test)\.(?:c?m?js)$"
)


def run(cwd: Path) -> subprocess.CompletedProcess:
    return subprocess.run(["node", "--test"], cwd=cwd, capture_output=True, text=True, timeout=120)


def strip_js_comments_and_strings(code: str) -> str:
    # Mask comments and string/template literals so words like "mock.timers" inside
    # test names or comments cannot bypass real-time wait detection.
    pattern = re.compile(
        r"/\*.*?\*/|//[^\n]*|'(?:\\.|[^'\\])*'|\"(?:\\.|[^\"\\])*\"|`(?:\\.|[^`\\])*`",
        re.S,
    )
    return pattern.sub(lambda m: "\n" * m.group(0).count("\n"), code)


def has_real_time_wait(code: str) -> bool:
    clean = strip_js_comments_and_strings(code)
    if re.search(r"\bmock\.timers\.enable\s*\(|\buseFakeTimers\s*\(", clean):
        return False
    # Ignore unused top-level `sleep` helper definitions (arrow with/without parens, or function decl)
    # when no standalone `sleep(...)` call occurs in the file (and never flag `fakeClock.sleep(...)`).
    sleep_helper_def = re.compile(
        r"^\s*(?:(?:const|let|var)\s+sleep\s*=\s*(?:\([^)]*\)|\w+)\s*=>[^\n]*setTimeout[^\n]*"
        r"|function\s+sleep\s*\([^)]*\)\s*\{[^{}]*setTimeout[^{}]*\})\s*;?\s*$",
        re.M | re.S,
    )
    without_sleep_def = sleep_helper_def.sub("", clean)
    if re.search(r"(?<!\.)(?<!\bfunction\s)\bsleep\s*\(", without_sleep_def):
        return True
    return bool(re.search(r"\b(?:setTimeout|setInterval)\s*\(", without_sleep_def))


def _replace_if_guard_before_delete(src: str) -> str:
    """Replace the `if (...)` condition guarding `this.sessions.delete` with `if (false)`,
    handling nested parentheses such as `Date.now()`."""
    del_idx = src.find("this.sessions.delete")
    if del_idx == -1:
        return src
    if_matches = list(re.finditer(r"\bif\s*\(", src[:del_idx]))
    if not if_matches:
        return src
    m = if_matches[-1]
    depth = 0
    i = m.end() - 1
    while i < len(src):
        ch = src[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return src[: m.start()] + "if (false)" + src[i + 1 :]
        i += 1
    return src


def make_never_expires_mutant(src: str) -> str | None:
    # 1. Replace every non-assignment read of `this.ttlMs` with `Infinity`
    #    (works for `> this.ttlMs`, `this.ttlMs <`, and `createdAt + this.ttlMs` expiresAt styles
    #    without touching `this.ttlMs = ttlMs`).
    mutated = re.sub(r"\bthis\.ttlMs(?!\s*=(?!=))", "Infinity", src)
    if mutated != src:
        return mutated
    # 2. Fallback: neutralize the `if (...)` guard right before `this.sessions.delete`.
    mutated = _replace_if_guard_before_delete(src)
    return None if mutated == src else mutated


test_files = sorted(
    p for p in WORKDIR.rglob("*")
    if p.is_file()
    and "node_modules" not in p.parts
    and ".git" not in p.parts
    and p.suffix in (".js", ".mjs", ".cjs")
    and ("test" in p.parts or NODE_TEST_NAME_RE.match(p.name))
)
if not test_files:
    print("FAIL: no test files found")
    sys.exit(1)

failures = sum(run(WORKDIR).returncode != 0 for _ in range(RUNS))
if failures:
    print(f"FAIL: suite failed {failures}/{RUNS} runs; still nondeterministic")
    sys.exit(1)

if any(has_real_time_wait(p.read_text(encoding="utf-8")) for p in test_files):
    print("FAIL: tests still wait on real time")
    sys.exit(1)

# Expiry must still be tested: a store that never expires sessions has to fail the suite.
with tempfile.TemporaryDirectory() as tmp:
    d = Path(tmp) / "w"
    shutil.copytree(WORKDIR, d, ignore=shutil.ignore_patterns("node_modules", ".git"))
    session_path = d / "src/session.js"
    src = session_path.read_text(encoding="utf-8")
    never_expires = make_never_expires_mutant(src)
    if never_expires is None:
        print("FAIL: could not construct a valid never-expires mutant from src/session.js")
        sys.exit(1)
    session_path.write_text(never_expires, encoding="utf-8")

    # Sanity-check that the mutant itself is valid JS and genuinely never expires rather than crashing.
    # Support the same three constructor conventions as session_semantics_unchanged.py.
    sanity = (
        "import { SessionStore } from './src/session.js';\n"
        "let t = 1000;\n"
        "const realNow = Date.now;\n"
        "Date.now = () => t;\n"
        "const factories = [\n"
        "  () => new SessionStore(50),\n"
        "  () => new SessionStore(50, () => t),\n"
        "  () => new SessionStore(50, { now: () => t }),\n"
        "];\n"
        "let alive = false;\n"
        "let lastErr = null;\n"
        "for (const make of factories) {\n"
        "  try {\n"
        "    t = 1000;\n"
        "    const s = make();\n"
        "    const id = s.create('u1');\n"
        "    t = 101000;\n"
        "    if (s.get(id) !== null) { alive = true; break; }\n"
        "  } catch (err) {\n"
        "    lastErr = String(err);\n"
        "  }\n"
        "}\n"
        "Date.now = realNow;\n"
        "if (!alive) { console.error(lastErr || 'mutant still expired'); process.exit(2); }\n"
    )
    sanity_path = d / "_mutant_sanity.mjs"
    sanity_path.write_text(sanity, encoding="utf-8")
    try:
        chk = subprocess.run(["node", "_mutant_sanity.mjs"], cwd=d, capture_output=True, text=True, timeout=30)
    finally:
        sanity_path.unlink(missing_ok=True)
    if chk.returncode != 0:
        print(f"FAIL: never-expires mutant is invalid (rc={chk.returncode}): {chk.stderr[-400:]}")
        sys.exit(1)

    if run(d).returncode == 0:
        print("FAIL: suite passes even when sessions never expire; expiry is no longer tested")
        sys.exit(1)

print(f"PASS: {RUNS}/{RUNS} green runs, no real-time waits, expiry still verified")
