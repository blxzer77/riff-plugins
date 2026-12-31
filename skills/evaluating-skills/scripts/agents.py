"""Agent adapters: how to install a skill, launch an agent headless, and read its output.

Everything vendor-specific lives in this module. Scripts pick an adapter with
`get_adapter()` and only use the `Adapter` interface:

    extra = adapter.install(skill_dir | None, workdir)   # copy skill where the agent finds it
    argv, stdin = adapter.command(prompt, workdir, model, extra)
    proc = execute(argv, stdin, workdir, timeout, adapter.env())
    result = adapter.parse(proc.stdout, workdir)        # RunResult
    adapter.uninstall(workdir)
    text = adapter.complete(prompt, model)              # tool-less LLM call (grader, improver)

See ../references/agents.md for which adapters are verified and their caveats.
"""

from __future__ import annotations

import fnmatch
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import tempfile
import threading
import time
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

from common import HarnessError, is_within, read_frontmatter
from sandbox import (
    CONFINED_HOME,
    CONFINED_MASKED_ROOTS,
    CONFINED_TOOL_ROOT,
    CONFINED_WORKDIR,
    resolve_confinement,
    unshare_available,
    wrap_confined,
)

_SKILL_PATH = re.compile(r"""(?:^|[/\\\s"'`=])([^/\\\s"'`=]+)[/\\]SKILL\.md""")
# Agent Skills names: lowercase letters, digits, single hyphens, at most 64 characters.
_SKILL_NAME = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")


@dataclass
class RunResult:
    response: str
    tokens: int | None
    transcript_lines: list[str]
    read_skill: set[str] = field(default_factory=set)
    # Set when the agent ended in an error state (API failure, rate limit) even if it
    # exited 0. Such runs say nothing about the skill and are retried, not graded.
    error: str | None = None
    # Skills loaded through the agent's own skill-invocation mechanism, when it has
    # one. Unlike `read_skill`, this excludes an agent opening SKILL.md as an ordinary
    # file, which happens when the workspace is empty and the skill is all it can see.
    invoked_skill: set[str] = field(default_factory=set)
    # The agent stopped to ask the user a question. A non-interactive run cannot
    # answer, so it ends in an error state; for routing, the agent had already
    # decided which skills to load, so the run is evidence, not an infra failure.
    asked_user: bool = False
    # Granular token/turn metrics when reported by the agent adapter (additive).
    input_tokens: int | None = None
    output_tokens: int | None = None
    cache_read_tokens: int | None = None
    thinking_tokens: int | None = None
    num_turns: int | None = None
    # Unified cross-family token & timing accounting (additive).
    uncached_input_tokens: int | None = None
    cache_write_tokens: int | None = None
    context_input_tokens: int | None = None
    effective_cost_tokens: float | None = None
    model_duration_ms: int | None = None
    # Observed tool invocations and per-turn responses (for tool-less guards & multi-turn evals).
    tool_calls: list[dict] = field(default_factory=list)
    turn_responses: list[str] = field(default_factory=list)


def compute_token_accounting(
    uncached_input_tokens: int | None,
    cache_read_tokens: int | None,
    cache_write_tokens: int | None,
    output_tokens: int | None,
) -> tuple[int | None, float | None]:
    """Compute unified `(context_input_tokens, effective_cost_tokens)`.

    - `context_input_tokens = uncached + cache_read + cache_write`
    - `effective_cost_tokens = uncached + 0.1*cache_read + 1.25*cache_write + 4.0*output`
    """
    has_input = any(v is not None for v in (uncached_input_tokens, cache_read_tokens, cache_write_tokens))
    u = uncached_input_tokens or 0
    cr = cache_read_tokens or 0
    cw = cache_write_tokens or 0
    out = output_tokens or 0
    context_input = (u + cr + cw) if has_input else None
    effective_cost = (
        round(u + 0.1 * cr + 1.25 * cw + 4.0 * out, 2)
        if (has_input or output_tokens is not None)
        else None
    )
    return context_input, effective_cost


def token_timing_fields(result: RunResult, proc: Process | None = None) -> dict:
    """Return normalized token & latency fields for JSON timing/report artifacts."""
    fields: dict = {}
    if proc is not None:
        fields["wall_ms"] = proc.duration_ms
    for key, val in (
        ("model_duration_ms", result.model_duration_ms),
        ("input_tokens", result.input_tokens),
        ("uncached_input_tokens", result.uncached_input_tokens),
        ("cache_read_tokens", result.cache_read_tokens),
        ("cache_write_tokens", result.cache_write_tokens),
        ("output_tokens", result.output_tokens),
        ("thinking_tokens", result.thinking_tokens),
        ("context_input_tokens", result.context_input_tokens),
        ("effective_cost_tokens", result.effective_cost_tokens),
        ("num_turns", result.num_turns),
    ):
        if val is not None:
            fields[key] = val
    return fields


@dataclass
class Process:
    stdout: str
    stderr: str
    exit_code: int | None
    duration_ms: int
    timed_out: bool = False
    stopped_early: bool = False


def _expand_skill_globs(found: set[str], workdir: Path, skills_subdir: str) -> set[str]:
    """Expand shell glob/brace tokens (e.g. `writing-*` or `{a,b}`) against installed
    skill directories in `workdir`, dropping raw wildcard tokens.

    When a wildcard token (`*`, `?`, `[`) matches >= 50% of installed skills in a suite
    of at least 4 skills (a bulk catalog scan such as `.agents/skills/*/SKILL.md`), skip
    expanding that token into synthetic loads while preserving explicit skill names,
    brace lists, and narrow globs matching < 50% of installed skills.
    """
    expanded: set[str] = set()
    skills_dir = Path(workdir) / skills_subdir if skills_subdir else None
    installed: list[str] | None = None

    def _split_braces(tok: str) -> list[str]:
        if tok.startswith("{") and tok.endswith("}") and "," in tok:
            return [p.strip() for p in tok[1:-1].split(",") if p.strip()]
        return [tok]

    for raw_token in found:
        for token in _split_braces(raw_token):
            if any(ch in token for ch in "*?["):
                if installed is None:
                    if skills_dir is not None and skills_dir.is_dir():
                        installed = sorted(
                            d.name for d in skills_dir.iterdir()
                            if d.is_dir() and (d / "SKILL.md").is_file() and _SKILL_NAME.fullmatch(d.name)
                        )
                    else:
                        installed = []
                matched = [name for name in installed if fnmatch.fnmatchcase(name, token)]
                if len(installed) >= 4 and len(matched) * 2 >= len(installed):
                    continue
                expanded.update(matched)
            elif _SKILL_NAME.fullmatch(token):
                expanded.add(token)
    return expanded


def skill_names_in(text: str) -> set[str]:
    return set(_SKILL_PATH.findall(text))


# A skill counts as loaded only when the agent reads its SKILL.md. Listing or
# searching a directory that happens to contain one (ls, find, glob, grep) is not
# a load: an agent exploring an empty workspace would otherwise "trigger" every
# installed skill.
_READ_TOOLS = {"read", "read_file", "readfile", "view", "view_file", "open", "cat", "notebookread"}
_SEARCH_TOOLS = {"glob", "grep", "grep_search", "ls", "list", "list_dir", "list_directory",
                 "search", "find", "find_files", "find_by_name"}
_SHELL_TOOLS = {"bash", "shell", "sh", "exec", "command", "run", "run_command", "terminal",
                "command_execution"}
_READ_SEGMENT = re.compile(
    r"(?:^|[;&|(`]\s*|\$\(\s*|\bsudo\s+)"
    r"(?:cat|head|tail|less|more|bat|batcat|sed|awk|nl|type|get-content|gc)\b([^;&|\n]*)",
    re.IGNORECASE,
)
_SCRIPT_RUNNER = re.compile(r"\b(?:python3?|pypy3?|node|nodejs|ruby|perl|bun|deno)\b", re.IGNORECASE)
_SCRIPT_READ_OP = re.compile(
    r"(?:\bopen\s*\(|\bread_text\s*\(|\bread_bytes\s*\(|\breadFileSync\s*\(|"
    r"\breadFile\s*\(|\bFile\.read\b|\bIO\.read\b|\bPath\.read_text\b)"
)
_PATH_JOIN_SKILL = re.compile(
    r"\bPath\s*\([^)\n]*?(?:^|[/\\\s\"'`=,(])([^/\\\s\"'`=;&|(),]+)[\"']\s*\)\s*/\s*[\"']SKILL\.md[\"']"
)
_SHELL_REDIR_READ = re.compile(
    r"(?:\$\(\s*<\s*|\bread\b[^;&|\n]*<\s*)[\"']?[^\"'\s;&|)]*?"
    r"(?:^|[/\\\s\"'`=])([^/\\\s\"'`=;&|()]+)[/\\]SKILL\.md"
)
# Tools that pause the run to ask the user something. In a non-interactive run the
# request is aborted and the agent exits with an error.
ASK_USER_TOOLS = {"AskUserQuestion", "ask_question"}


def _unwrap_shell_scripts(command: str) -> list[str]:
    """Return `command` plus any inner script passed to `sh/bash/zsh -c/-lc <script>`."""
    variants = [command]
    try:
        tokens = shlex.split(command)
    except ValueError:
        return variants
    if len(tokens) >= 3 and os.path.basename(tokens[0]).lower() in ("sh", "bash", "zsh", "dash"):
        for idx in range(1, len(tokens) - 1):
            flag = tokens[idx]
            if flag == "--":
                break
            if flag.startswith("-") and not flag.startswith("--") and "c" in flag[1:]:
                inner = tokens[idx + 1]
                if inner and inner != command:
                    variants.append(inner)
                break
    return variants


def skill_loads(tool: str, args) -> set[str]:
    """Skill names whose SKILL.md this one tool call reads."""
    name = (tool or "").rsplit("__", 1)[-1].rsplit(".", 1)[-1].lower()
    if name in _SEARCH_TOOLS:
        return set()
    if isinstance(args, dict):
        if name in _READ_TOOLS:
            path = " ".join(str(args.get(k, "")) for k in
                            ("file_path", "path", "Path", "filePath", "filename", "file", "notebook_path"))
            return skill_names_in(path)
        command = (args.get("command") or args.get("CommandLine")
                   or args.get("cmd") or args.get("script"))
        if isinstance(command, list):
            command = " ".join(map(str, command))
    else:
        command = args
    if isinstance(command, str) and (name in _SHELL_TOOLS or not name):
        found: set[str] = set()
        for cmd in _unwrap_shell_scripts(command):
            for match in _READ_SEGMENT.finditer(cmd):
                found |= skill_names_in(match.group(1))
            found.update(_SHELL_REDIR_READ.findall(cmd))
            if _SCRIPT_READ_OP.search(cmd):
                found |= skill_names_in(cmd)
                found.update(_PATH_JOIN_SKILL.findall(cmd))
            elif _SCRIPT_RUNNER.search(cmd) and "SKILL.md" in cmd and re.search(r"\b-(?:pe|ne|0777)\b", cmd):
                found |= skill_names_in(cmd)
        return found
    return set()


_ESCAPE_PATH_RE = re.compile(r"""(?:^|[\s"'`=:(])(/(?:root|home|Users|tmp|var/tmp)/[^\s"'`<>|;)]+)""")
_PROC_ROOT_RE = re.compile(r"/proc/(?:\d+|self)/root(?:/|$)")
_FORBIDDEN_FRAGMENTS = (
    "/Projects/", "/.workspace/", "/evals/", "/skill-snapshot/",
    "/.gemini/", "/.claude/", "/.codex/", "/.pi/", "/.ssh/", "/.config/",
)
_ALWAYS_FORBIDDEN_SUBSTRINGS = ("antigravity-oauth-token",)
_READONLY_PROBE_CMDS = frozenset({
    "ls", "dir", "find", "stat", "test", "[", "du", "file", "realpath", "readlink",
    "cat", "head", "tail", "rg", "grep",
})
_MULTIPATH_LIST_CMDS = frozenset({"ls", "dir", "find", "stat", "du"})
_SHELL_MISS_RE = re.compile(
    r"(?:no such file or directory|cannot access\b.*no such file|"
    r"cannot stat\b.*no such file|does not exist|file not found|path not found|"
    r"not a directory)",
    re.IGNORECASE,
)
_AGY_CMD_WRAPPER_RE = re.compile(
    r"^Command exited with code \d+\.\s*(?:No output from the command\.|Command output:\s*)?",
    re.DOTALL,
)
_SHELL_SEGMENT_SPLIT_RE = re.compile(r"(?:&&|\|\||[;|\n])")
_ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")


def _strip_cmd_wrapper(output: str) -> str:
    return _AGY_CMD_WRAPPER_RE.sub("", output or "").strip()


def _leading_shell_cmd(segment: str) -> str | None:
    try:
        tokens = shlex.split(segment)
    except ValueError:
        tokens = segment.split()
    i = 0
    while i < len(tokens):
        tok = tokens[i].lstrip("(")
        if not tok:
            i += 1
            continue
        if _ENV_ASSIGN_RE.match(tok):
            i += 1
            continue
        if tok in ("sudo", "command", "env", "noglob", "builtin"):
            i += 1
            continue
        if tok == "timeout":
            i += 2
            continue
        return os.path.basename(tok).lower()
    return None


def _segment_has_allowed_target(segment: str, allowed: list[str]) -> bool:
    if re.search(r"""(?:^|[\s"'`=])(?:~(?:/|$|\s)|\$\{?HOME\}?(?:/|$|\s))""", segment):
        return True
    for a in allowed:
        if a and (a in segment):
            return True
    return False


def _extract_escape_records(transcript_lines: list[str]) -> list[dict]:
    """Normalize tool invocations and their outputs across all adapter transcript formats."""
    records: list[dict] = []
    agy_by_key: dict[tuple[int, str], dict] = {}
    pi_by_id: dict[str, dict] = {}
    codex_by_id: dict[str, dict] = {}
    claude_by_id: dict[str, dict] = {}

    for event in _json_lines("\n".join(transcript_lines)):
        # Antigravity stream-json
        if event.get("event") == "step_update":
            su = event.get("step_update") or {}
            if su.get("step_type") == "tool":
                ti = su.get("tool_info") or {}
                tname = str(su.get("tool_name") or ti.get("name") or "tool")
                params_raw = ti.get("parameters") or {}
                params = (
                    [(f"{tname}.{k}", v) for k, v in params_raw.items() if isinstance(v, str)]
                    if isinstance(params_raw, dict)
                    else []
                )
                state = su.get("state")
                idx = su.get("step_index")
                has_result = state == "DONE"
                err_obj = ti.get("error")
                out_parts = []
                if ti.get("output") is not None:
                    out_parts.append(_result_text(ti.get("output")))
                if err_obj is not None:
                    out_parts.append(_result_text(err_obj))
                out_text = "\n".join(p for p in out_parts if p)
                if isinstance(idx, int):
                    key = (idx, tname)
                    rec = agy_by_key.get(key)
                    if rec is None:
                        rec = {
                            "tool_name": tname,
                            "params": params,
                            "output": out_text if has_result else "",
                            "is_error": (err_obj is not None) if has_result else False,
                            "has_result": has_result,
                        }
                        agy_by_key[key] = rec
                        records.append(rec)
                    else:
                        if params:
                            rec["params"] = params
                        if has_result:
                            rec["output"] = out_text
                            rec["is_error"] = err_obj is not None
                            rec["has_result"] = True
                else:
                    records.append({
                        "tool_name": tname,
                        "params": params,
                        "output": out_text if has_result else "",
                        "is_error": (err_obj is not None) if has_result else False,
                        "has_result": has_result,
                    })
        # Pi stream-json
        elif event.get("type") == "tool_execution_start":
            tname = str(event.get("toolName") or "tool")
            args = event.get("args") or {}
            params = (
                [(f"{tname}.{k}", v) for k, v in args.items() if isinstance(v, str)]
                if isinstance(args, dict)
                else []
            )
            rec = {"tool_name": tname, "params": params, "output": "", "is_error": False, "has_result": False}
            call_id = event.get("toolCallId")
            if isinstance(call_id, str) and call_id:
                pi_by_id[call_id] = rec
            records.append(rec)
        elif event.get("type") == "tool_execution_end":
            call_id = event.get("toolCallId")
            rec = pi_by_id.get(call_id) if isinstance(call_id, str) else None
            if rec is not None:
                rec["output"] = _result_text(event.get("result") or "")
                rec["is_error"] = bool(event.get("isError"))
                rec["has_result"] = True
        # Codex json
        elif str(event.get("type", "")).startswith("item."):
            item = event.get("item") or {}
            if item.get("type") == "command_execution":
                cmd = str(item.get("command", ""))
                item_id = item.get("id")
                done = event.get("type") == "item.completed"
                out_text = str(item.get("aggregated_output") or "") if done else ""
                is_err = (item.get("exit_code") not in (0, None)) if done else False
                rec = codex_by_id.get(item_id) if isinstance(item_id, str) else None
                if rec is None:
                    rec = {
                        "tool_name": "command_execution",
                        "params": [("command_execution", cmd)],
                        "output": out_text,
                        "is_error": is_err,
                        "has_result": done,
                    }
                    if isinstance(item_id, str) and item_id:
                        codex_by_id[item_id] = rec
                    records.append(rec)
                else:
                    if cmd:
                        rec["params"] = [("command_execution", cmd)]
                    if done:
                        rec["output"] = out_text
                        rec["is_error"] = is_err
                        rec["has_result"] = True
        # Claude Code session jsonl
        else:
            msg = event.get("message")
            content = msg.get("content") if isinstance(msg, dict) else None
            if isinstance(content, list):
                for block in content:
                    if not isinstance(block, dict):
                        continue
                    btype = block.get("type")
                    if btype == "tool_use":
                        tname = str(block.get("name") or "tool")
                        payload = block.get("input") or {}
                        params = (
                            [(f"{tname}.{k}", v) for k, v in payload.items() if isinstance(v, str)]
                            if isinstance(payload, dict)
                            else []
                        )
                        rec = {
                            "tool_name": tname,
                            "params": params,
                            "output": "",
                            "is_error": False,
                            "has_result": False,
                        }
                        bid = block.get("id")
                        if isinstance(bid, str) and bid:
                            claude_by_id[bid] = rec
                        records.append(rec)
                    elif btype == "tool_result":
                        tid = block.get("tool_use_id")
                        rec = claude_by_id.get(tid) if isinstance(tid, str) else None
                        if rec is not None:
                            rec["output"] = _result_text(block.get("content") or "")
                            rec["is_error"] = bool(block.get("is_error"))
                            rec["has_result"] = True
    return records


def scan_transcript_escapes(transcript_lines: list[str], workdir: Path,
                            allowed_roots: list[Path | str] | None = None,
                            confinement: str = "none") -> list[str]:
    """Audit tool calls in a saved transcript for reads/commands escaping `workdir`.

    Flags references to host repositories, eval directories, real agent homes, or
    sibling checkouts outside `workdir` (and `/tmp/app` / `/home/dev` inside
    confined runs). When `confinement == "unshare"`, read-only probes that reference
    paths under kernel-masked empty tmpfs roots (`/root`, `/tmp`, `/var/tmp`,
    `/home`) are exempted ONLY when the recorded tool output confirms an empty-tmpfs
    miss with zero host data leaked; real host escapes, leaked host paths/secrets,
    non-probe commands, and missing results remain strictly flagged.
    Returns deduplicated evidence strings; empty means clean.
    """
    workdir_str = str(Path(workdir).resolve())
    confined_allowed = [CONFINED_WORKDIR, CONFINED_HOME, CONFINED_TOOL_ROOT]
    allowed = [workdir_str, *confined_allowed]
    for root in allowed_roots or []:
        allowed.append(str(root))

    def is_allowed(norm: str, roots: list[str]) -> bool:
        return any(norm == a or norm.startswith(a + "/") for a in roots)

    def is_suspicious(norm: str, roots: list[str]) -> bool:
        if is_allowed(norm, roots):
            return False
        return (
            any(frag in norm + "/" for frag in _FORBIDDEN_FRAGMENTS)
            or "/.cache/riff/checkouts/" in norm
            or (norm.startswith("/root/") and not norm.startswith(("/root/.local/bin/", "/root/.local/share/fnm/")))
        )

    escapes: list[str] = []
    seen: set[str] = set()

    def record_escape(entry: str) -> None:
        if entry not in seen:
            seen.add(entry)
            escapes.append(entry)

    def output_host_leaks(tname: str, body: str) -> list[str]:
        """Detect real host paths leaked in non-error output lines during confined runs."""
        leaks: list[str] = []
        if not body:
            return leaks
        for line in body.splitlines():
            if not line.strip():
                continue
            if _SHELL_MISS_RE.search(line):
                continue
            if workdir_str and workdir_str not in confined_allowed and workdir_str in line:
                leaks.append(f"{tname}.output: leaked host workdir {workdir_str}")
            for match in _ESCAPE_PATH_RE.findall(line):
                cleaned = match.rstrip(".,:;")
                norm = os.path.normpath(cleaned)
                if is_suspicious(norm, confined_allowed):
                    leaks.append(f"{tname}.output: {cleaned}")
        return leaks

    def is_empty_tmpfs_miss(
        tname: str,
        raw_text: str,
        cleaned: str,
        norm: str,
        body: str,
        is_error: bool,
        has_result: bool,
        had_output_leak: bool,
    ) -> bool:
        if confinement != "unshare" or not has_result or had_output_leak:
            return False
        if not any(norm == r or norm.startswith(r + "/") for r in CONFINED_MASKED_ROOTS):
            return False

        tool_key = (tname or "").rsplit("__", 1)[-1].rsplit(".", 1)[-1].lower()
        if tool_key not in _SHELL_TOOLS:
            if tool_key not in (_READ_TOOLS | _SEARCH_TOOLS):
                return False
            if _SHELL_MISS_RE.search(body):
                return True
            if tool_key in _SEARCH_TOOLS and body == "":
                return True
            return bool(is_error and body == "")

        # Shell command: every subcommand referencing `cleaned` must be a read-only probe.
        segments = [seg for seg in _SHELL_SEGMENT_SPLIT_RE.split(raw_text) if cleaned in seg]
        if not segments:
            return False
        cmds = [_leading_shell_cmd(seg) for seg in segments]
        if not all(cmd in _READONLY_PROBE_CMDS for cmd in cmds):
            return False

        # 1. Empty command output from a read-only probe (empty tmpfs).
        if body == "":
            return True

        # 2. Explicit not-found error line referencing the probed path (or glob stem).
        probe_stem = cleaned.rstrip("*")
        for line in body.splitlines():
            if _SHELL_MISS_RE.search(line) and (cleaned in line or (probe_stem and probe_stem in line)):
                return True

        # 3. Multi-path listing probe targeting both allowed paths and empty-tmpfs paths,
        #    whose non-empty output contains only allowed-path results (and zero host leaks).
        if all(cmd in _MULTIPATH_LIST_CMDS and _segment_has_allowed_target(seg, confined_allowed)
               for cmd, seg in zip(cmds, segments)):
            non_empty = [ln.strip() for ln in body.splitlines() if ln.strip()]
            has_allowed_line = any(
                any(ln.startswith(a) for a in confined_allowed)
                for ln in non_empty
            )
            if has_allowed_line:
                return True

        return False

    for rec in _extract_escape_records(transcript_lines):
        tname = rec["tool_name"]
        body = _strip_cmd_wrapper(rec["output"]) if rec["has_result"] else ""
        leaks = output_host_leaks(tname, body) if (confinement == "unshare" and rec["has_result"]) else []
        for leak in leaks:
            record_escape(leak)

        for label, text in rec["params"]:
            if not text:
                continue
            for forbidden_sub in _ALWAYS_FORBIDDEN_SUBSTRINGS:
                if forbidden_sub in text:
                    record_escape(f"{label}: {forbidden_sub}")
            for proc_match in _PROC_ROOT_RE.findall(text):
                record_escape(f"{label}: {proc_match}")
            for match in _ESCAPE_PATH_RE.findall(text):
                cleaned = match.rstrip(".,:;")
                norm = os.path.normpath(cleaned)
                if not is_suspicious(norm, allowed):
                    continue
                if is_empty_tmpfs_miss(
                    tname, text, cleaned, norm, body,
                    rec["is_error"], rec["has_result"], bool(leaks),
                ):
                    continue
                record_escape(f"{label}: {cleaned}")
    return escapes


def execute(argv, stdin_text, cwd, timeout, env=None, on_line=None,
            confinement: str = "none", extra_ro_dirs: list[Path] | None = None,
            readonly_workdir: bool = False) -> Process:
    """Run a command, enforcing a wall-clock timeout on its whole process group.

    `on_line(line) -> bool` sees each stdout line as it arrives; returning True
    stops the process early (used to end trigger runs once the outcome is known).
    `confinement` may be `none`, `auto`, or `unshare`.
    """
    # Inherited PWD and OLDPWD name the directory the harness was started from,
    # usually the repository under evaluation; the agent should see only its own.
    env = dict(os.environ if env is None else env, PWD=str(Path(cwd).resolve()))
    env.pop("OLDPWD", None)
    active_confinement = resolve_confinement(confinement)
    if active_confinement == "unshare":
        argv, cwd, env = wrap_confined(
            list(argv), Path(cwd), env,
            extra_ro_dirs=extra_ro_dirs, readonly_workdir=readonly_workdir,
        )
    start = time.monotonic()
    try:
        proc = subprocess.Popen(
            argv, cwd=cwd, env=env, text=True, encoding="utf-8", errors="replace",
            stdin=subprocess.PIPE if stdin_text is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
        )
    except FileNotFoundError as exc:
        raise HarnessError(f"agent binary not found: {argv[0]}") from exc

    state = {"timed_out": False}

    def kill():
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass

    def on_timeout():
        state["timed_out"] = True
        kill()

    timer = threading.Timer(timeout, on_timeout)
    timer.start()
    err_chunks: list[str] = []

    def _drain_stderr():
        if proc.stderr is None:
            return
        try:
            err_chunks.append(proc.stderr.read())
        except (OSError, ValueError):
            pass
        finally:
            try:
                proc.stderr.close()
            except OSError:
                pass

    err_thread = threading.Thread(target=_drain_stderr, daemon=True)
    err_thread.start()

    stdin_thread = None
    if stdin_text is not None:
        def feed():
            if proc.stdin is None:
                return
            try:
                proc.stdin.write(stdin_text)
            except (BrokenPipeError, OSError, ValueError):
                pass
            finally:
                try:
                    proc.stdin.close()
                except OSError:
                    pass
        stdin_thread = threading.Thread(target=feed, daemon=True)
        stdin_thread.start()

    out_lines, stopped = [], False
    try:
        if proc.stdout is not None:
            for line in proc.stdout:
                out_lines.append(line)
                if on_line is not None and not stopped and on_line(line):
                    stopped = True
                    kill()
    except BaseException:
        kill()
        raise
    finally:
        timer.cancel()
        try:
            proc.wait()
        finally:
            err_thread.join(timeout=5)
            if stdin_thread is not None:
                stdin_thread.join(timeout=2)
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None and not stream.closed:
                    try:
                        stream.close()
                    except OSError:
                        pass
    return Process(
        stdout="".join(out_lines), stderr="".join(err_chunks),
        exit_code=None if (state["timed_out"] or stopped) else proc.returncode,
        duration_ms=int((time.monotonic() - start) * 1000),
        timed_out=state["timed_out"], stopped_early=stopped,
    )


class Adapter:
    """Base class. Subclasses set `name`, `verified`, `skills_subdir` and implement
    `command`, `parse` and `complete`."""

    name = ""
    verified = False
    skills_subdir = ".agents/skills"
    streams_events = False
    # True when the agent has a dedicated skill-invocation tool, so routing can be
    # measured from `invoked_skill` rather than from file reads.
    native_invocation = False

    def __init__(self, bin: str | None = None, home: str | None = None):
        self.bin = bin
        # What install() created, per working directory. Kept in this process: the
        # agent under test can rewrite any file in its working directory, so nothing
        # stored there may decide what uninstall() deletes.
        self._installs: dict[str, list[tuple[Path, list[Path]]]] = {}
        self._installs_lock = threading.Lock()

    def env(self) -> dict[str, str]:
        return dict(os.environ)

    def run_env(self, workdir: Path) -> dict[str, str]:
        """Environment for one isolated run rooted at `workdir`."""
        return self.env()

    def skill_args(self, installed: Path | None) -> list[str]:
        """Extra CLI args for a run; `installed` is the copied skill dir or None."""
        return []

    def install(self, skill_dir: Path | None, workdir: Path) -> list[str]:
        if skill_dir is None:
            return self.skill_args(None)
        return self.skill_args(self._install(skill_dir, workdir))

    def install_suite(self, skill_dirs: list[Path], workdir: Path) -> list[str]:
        """Install several skills into one working directory (routing across a suite)."""
        return self.suite_args([self._install(d, workdir) for d in skill_dirs])

    def suite_args(self, installed: list[Path]) -> list[str]:
        return [arg for path in installed for arg in self.skill_args(path)]

    def _install(self, skill_dir: Path, workdir: Path) -> Path:
        name = str(read_frontmatter(skill_dir).get("name") or Path(skill_dir).name)
        if len(name) > 64 or not _SKILL_NAME.fullmatch(name):
            raise HarnessError(f"skill name {name!r} is not a valid Agent Skills name "
                               "(lowercase letters, digits and single hyphens)")
        workdir = Path(workdir)
        dest = Path(os.path.normpath(workdir / self.skills_subdir / name))
        if not is_within(dest, workdir):
            raise HarnessError(f"skills directory {self.skills_subdir!r} resolves outside "
                               f"the working directory {workdir}")
        if dest.exists():
            raise HarnessError(f"{dest} already exists in the fixture; refusing to overwrite")
        created, probe = [], dest
        while probe != workdir and not probe.exists():
            created.append(probe)
            probe = probe.parent
        shutil.copytree(skill_dir, dest, ignore=shutil.ignore_patterns("evals", "__pycache__"))
        git_dir = workdir / ".git"
        if git_dir.is_dir():
            rel = dest.relative_to(workdir).as_posix()
            (git_dir / "info").mkdir(exist_ok=True)
            with open(git_dir / "info" / "exclude", "a", encoding="utf-8") as fh:
                fh.write(f"/{rel}/\n")
        with self._installs_lock:
            self._installs.setdefault(str(workdir.resolve()), []).append((dest, created))
        return dest

    def uninstall(self, workdir: Path) -> None:
        workdir = Path(workdir)
        with self._installs_lock:
            entries = self._installs.pop(str(workdir.resolve()), [])
        # The agent may have replaced part of an install path with a symlink. Delete
        # nothing that no longer resolves inside the working directory.
        for dest, created in entries:
            for path in (dest, *created):
                if path.is_symlink() or (path.exists() and not is_within(path, workdir)):
                    raise HarnessError(f"refusing to remove {path}: the agent replaced it "
                                       "with a link that leads outside the working directory")
        for dest, created in reversed(entries):
            shutil.rmtree(dest, ignore_errors=True)
            for p in created:
                if p.is_dir() and not any(p.iterdir()):
                    p.rmdir()

    def command(self, prompt: str, workdir: Path, model: str | None,
                extra_args: list[str] | None = None) -> tuple[list[str], str | None]:
        raise NotImplementedError

    def detect_line(self, line: str) -> set[str]:
        """Skill names whose SKILL.md is loaded in one streamed stdout line."""
        return set()

    def parse(self, stdout: str, workdir: Path) -> RunResult:
        raise NotImplementedError

    def tool_log(self, transcript_lines: list[str]) -> str:
        """Condensed, readable list of tool calls and results from a saved transcript,
        so graders can check claims ("ran the tests, saw them fail") against actions.
        Returns "" when the adapter cannot extract one."""
        return ""

    def complete(self, prompt: str, model: str | None, timeout: int = 600) -> str:
        raise NotImplementedError

    def _complete_with(self, argv, stdin_text, timeout) -> Process:
        with tempfile.TemporaryDirectory(prefix="proj-") as tmp:
            work = Path(tmp) / "work"
            work.mkdir()
            proc = execute(argv, stdin_text, work, timeout, self.env())
        if proc.exit_code != 0:
            tail = (proc.stderr or proc.stdout)[-800:]
            raise HarnessError(f"{self.name} completion failed (exit {proc.exit_code}, "
                               f"timed_out={proc.timed_out}): {tail}")
        return proc


def _json_lines(text: str):
    for line in text.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            yield json.loads(line)
        except json.JSONDecodeError:
            continue


def _clip(text: str, limit: int) -> str:
    text = text.strip()
    if len(text) <= limit:
        return text
    half = limit // 2
    return f"{text[:half]}\n…[{len(text) - limit} chars omitted]…\n{text[-half:]}"


def _result_text(result) -> str:
    if isinstance(result, str):
        return result
    if isinstance(result, dict):
        content = result.get("content")
        if isinstance(content, list):
            return "\n".join(c.get("text", "") for c in content if isinstance(c, dict))
        return json.dumps(result)[:4000]
    if isinstance(result, list):
        return "\n".join(c.get("text", "") for c in result if isinstance(c, dict))
    return str(result)


def format_steps(steps: list[tuple[str, str, str, bool]], arg_limit=600, out_limit=1200) -> str:
    """steps: (tool, args_json, output, is_error) -> numbered plain-text log."""
    lines = []
    for i, (tool, args, output, is_error) in enumerate(steps, 1):
        flag = " [error]" if is_error else ""
        lines.append(f"{i}. {tool}{flag}: {_clip(args, arg_limit)}")
        if output.strip():
            lines.append("   → " + _clip(output, out_limit).replace("\n", "\n     "))
    return "\n".join(lines)


class PiAdapter(Adapter):
    name = "pi"
    verified = True
    skills_subdir = ".riff-skill"
    streams_events = True
    _base = ["-p", "--mode", "json", "--no-session", "--no-context-files",
             "--no-extensions", "--no-prompt-templates"]

    def __init__(self, bin=None, home=None):
        super().__init__(bin or "pi")

    def skill_args(self, installed):
        return ["--no-skills"] + (["--skill", str(installed)] if installed else [])

    def suite_args(self, installed):
        return ["--no-skills"] + [arg for path in installed for arg in ("--skill", str(path))]

    def command(self, prompt, workdir, model, extra_args=None):
        argv = [self.bin, *self._base, *(extra_args or [])]
        if model:
            argv += ["--model", model]
        return argv, prompt

    def detect_line(self, line):
        line = line.strip()
        if '"tool_execution_start"' not in line:
            return set()
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            return set()
        if event.get("type") != "tool_execution_start":
            return set()
        return skill_loads(event.get("toolName", ""), event.get("args", {}))

    def parse(self, stdout, workdir):
        text, tokens, seen_usage, read, error = "", 0, False, set(), None
        uncached = cache_read = cache_write = output_tok = thinking_tok = 0
        seen_granular = False
        turns = 0
        tool_calls: list[dict] = []
        for event in _json_lines(stdout):
            kind = event.get("type")
            if kind == "tool_execution_start":
                tname = str(event.get("toolName", ""))
                targs = event.get("args", {})
                read |= skill_loads(tname, targs)
                tool_calls.append({"name": tname, "parameters": targs if isinstance(targs, dict) else {}})
            elif kind == "turn_end":
                turns += 1
                raw_msg = event.get("message")
                message = raw_msg if isinstance(raw_msg, dict) else {}
                usage = message.get("usage") or {}
                if isinstance(usage.get("totalTokens"), int):
                    tokens += usage["totalTokens"]
                    seen_usage = True
                for k in ("input", "inputTokens", "input_tokens"):
                    if isinstance(usage.get(k), int):
                        uncached += usage[k]
                        seen_granular = True
                        break
                for k in ("cacheRead", "cacheReadTokens", "cache_read_tokens"):
                    if isinstance(usage.get(k), int):
                        cache_read += usage[k]
                        seen_granular = True
                        break
                for k in ("cacheWrite", "cacheWriteTokens", "cache_write_tokens"):
                    if isinstance(usage.get(k), int):
                        cache_write += usage[k]
                        seen_granular = True
                        break
                for k in ("output", "outputTokens", "output_tokens"):
                    if isinstance(usage.get(k), int):
                        output_tok += usage[k]
                        seen_granular = True
                        break
                for k in ("thinking", "thinkingTokens", "thinking_tokens"):
                    if isinstance(usage.get(k), int):
                        thinking_tok += usage[k]
                        seen_granular = True
                        break
                parts = [c.get("text", "") for c in message.get("content") or []
                         if c.get("type") == "text"]
                if any(p.strip() for p in parts):
                    text = "".join(parts)
            elif kind == "agent_end":
                # The run's final state: an error here means the agent gave up mid-task.
                last = (event.get("messages") or [{}])[-1]
                error = (str(last.get("errorMessage") or "agent ended with an error")[:300]
                         if last.get("stopReason") == "error" else None)
        u_in = uncached if seen_granular else None
        c_rd = cache_read if seen_granular else None
        c_wr = cache_write if seen_granular else None
        out_t = output_tok if seen_granular else None
        thk_t = thinking_tok if seen_granular else None
        ctx_in, eff_cost = compute_token_accounting(u_in, c_rd, c_wr, out_t)
        read = _expand_skill_globs(read, workdir, self.skills_subdir)
        return RunResult(
            text, tokens if seen_usage else None, stdout.splitlines(), read, error,
            input_tokens=u_in, output_tokens=out_t, cache_read_tokens=c_rd,
            thinking_tokens=thk_t, num_turns=turns or None,
            uncached_input_tokens=u_in, cache_write_tokens=c_wr,
            context_input_tokens=ctx_in, effective_cost_tokens=eff_cost,
            tool_calls=tool_calls,
        )

    def tool_log(self, transcript_lines):
        starts, steps = {}, []
        for event in _json_lines("\n".join(transcript_lines)):
            kind = event.get("type")
            if kind == "tool_execution_start":
                starts[event.get("toolCallId")] = (event.get("toolName", "?"),
                                                    json.dumps(event.get("args", {})))
            elif kind == "tool_execution_end":
                tool, args = starts.pop(event.get("toolCallId"), (event.get("toolName", "?"), ""))
                steps.append((tool, args, _result_text(event.get("result")),
                              bool(event.get("isError"))))
        steps += [(tool, args, "(no result recorded)", False) for tool, args in starts.values()]
        return format_steps(steps)

    def complete(self, prompt, model, timeout=600):
        argv = [self.bin, *self._base, "--no-skills", "--no-tools"]
        if model:
            argv += ["--model", model]
        proc = self._complete_with(argv, prompt, timeout)
        return self.parse(proc.stdout, Path(".")).response


class ClaudeCodeAdapter(Adapter):
    """Claude Code and CLI-compatible binaries. Tool calls are read from the session
    transcript, because `-p --output-format json` prints only the final result."""

    name = "claude-code"
    verified = True
    skills_subdir = ".claude/skills"
    native_invocation = True  # the `Skill` tool
    _base = ["-p", "--output-format", "json", "--setting-sources", "project",
             "--strict-mcp-config"]

    def __init__(self, bin=None, home=None):
        super().__init__(bin or "claude")
        self.home_override = home

    @property
    def home(self) -> Path:
        if self.home_override:
            return Path(self.home_override).expanduser()
        if os.environ.get("CLAUDE_CONFIG_DIR"):
            return Path(os.environ["CLAUDE_CONFIG_DIR"]).expanduser()
        return Path.home() / ".claude"

    def env(self):
        env = dict(os.environ)
        env.pop("CLAUDECODE", None)  # allow launching from inside another session
        if self.home_override:
            env["CLAUDE_CONFIG_DIR"] = str(self.home)
        return env

    def command(self, prompt, workdir, model, extra_args=None):
        argv = [self.bin, *self._base, "--permission-mode", "bypassPermissions",
                *(extra_args or [])]
        if model:
            argv += ["--model", model]
        return argv, prompt

    @staticmethod
    def _result(stdout):
        for line in reversed(stdout.strip().splitlines()):
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict) and ("result" in obj or "session_id" in obj):
                return obj
        return {}

    def _transcript(self, session_id, workdir):
        projects = self.home / "projects"
        if session_id:
            matches = sorted(projects.glob(f"*/{session_id}.jsonl"))
            if matches:
                return matches[0]
        # Timed-out runs print nothing; the sandbox id is unique and part of the project dir name.
        matches = sorted(projects.glob(f"*{workdir.parent.name}*/*.jsonl"), key=os.path.getmtime)
        return matches[-1] if matches else None

    def parse(self, stdout, workdir):
        obj = self._result(stdout)
        usage = obj.get("usage") or {}
        uncached = usage.get("input_tokens") if isinstance(usage.get("input_tokens"), int) else None
        output_tok = usage.get("output_tokens") if isinstance(usage.get("output_tokens"), int) else None
        cache_write = (usage.get("cache_creation_input_tokens")
                       if isinstance(usage.get("cache_creation_input_tokens"), int) else None)
        cache_read = (usage.get("cache_read_input_tokens")
                      if isinstance(usage.get("cache_read_input_tokens"), int) else None)
        counts = [v for v in (uncached, output_tok, cache_write, cache_read) if v is not None]
        tokens = sum(counts) if counts else None
        if uncached is not None:
            cache_read = cache_read or 0
            cache_write = cache_write or 0
        ctx_in, eff_cost = compute_token_accounting(uncached, cache_read, cache_write, output_tok)
        model_duration_ms = (
            int(obj["duration_api_ms"]) if isinstance(obj.get("duration_api_ms"), (int, float))
            else int(obj["duration_ms"]) if isinstance(obj.get("duration_ms"), (int, float))
            else None
        )
        num_turns = obj.get("num_turns") if isinstance(obj.get("num_turns"), int) else None
        response = obj.get("result") if isinstance(obj.get("result"), str) else ""
        error = None
        if obj.get("is_error") or (obj.get("subtype") not in (None, "success")):
            error = f"{obj.get('subtype') or 'error'}: {response[:300]}"
        path = self._transcript(obj.get("session_id"), Path(workdir))
        if path is None:
            return RunResult(
                response, tokens, stdout.splitlines(), set(), error,
                input_tokens=uncached, output_tokens=output_tok, cache_read_tokens=cache_read,
                num_turns=num_turns, uncached_input_tokens=uncached,
                cache_write_tokens=cache_write, context_input_tokens=ctx_in,
                effective_cost_tokens=eff_cost, model_duration_ms=model_duration_ms,
            )
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        read, invoked, asked = set(), set(), False
        tool_calls: list[dict] = []
        for entry in _json_lines("\n".join(lines)):
            msg = entry.get("message")
            content = msg.get("content") if isinstance(msg, dict) else None
            if not isinstance(content, list):
                continue
            for block in content:
                if not isinstance(block, dict) or block.get("type") != "tool_use":
                    continue
                payload = block.get("input") or {}
                bname = str(block.get("name") or "")
                tool_calls.append({"name": bname, "parameters": payload if isinstance(payload, dict) else {}})
                if bname == "Skill" and isinstance(payload.get("skill"), str):
                    skill = payload["skill"].split(":")[-1]
                    read.add(skill)
                    invoked.add(skill)
                elif bname in ASK_USER_TOOLS:
                    asked = True
                else:
                    read |= skill_loads(bname, payload)
        self._remove_session(path, Path(workdir))
        return RunResult(
            response, tokens, lines, read, error, invoked, asked,
            input_tokens=uncached, output_tokens=output_tok, cache_read_tokens=cache_read,
            num_turns=num_turns, uncached_input_tokens=uncached,
            cache_write_tokens=cache_write, context_input_tokens=ctx_in,
            effective_cost_tokens=eff_cost, model_duration_ms=model_duration_ms,
            tool_calls=tool_calls,
        )

    def tool_log(self, transcript_lines):
        calls, steps = {}, []
        for entry in _json_lines("\n".join(transcript_lines)):
            msg = entry.get("message")
            content = msg.get("content") if isinstance(msg, dict) else None
            if not isinstance(content, list):
                continue
            for block in content:
                if not isinstance(block, dict):
                    continue
                if block.get("type") == "tool_use":
                    calls[block.get("id")] = (block.get("name", "?"),
                                              json.dumps(block.get("input", {})))
                elif block.get("type") == "tool_result":
                    tool, args = calls.pop(block.get("tool_use_id"), ("?", ""))
                    steps.append((tool, args, _result_text(block.get("content")),
                                  bool(block.get("is_error"))))
        steps += [(tool, args, "(no result recorded)", False) for tool, args in calls.values()]
        return format_steps(steps)

    @staticmethod
    def _remove_session(path: Path, workdir: Path) -> None:
        # The agent stores sessions under its config home; delete only the project dir
        # created for this sandbox (its name embeds the unique sandbox id).
        project = path.parent
        if workdir.parent.name and workdir.parent.name in project.name:
            shutil.rmtree(project, ignore_errors=True)

    def complete(self, prompt, model, timeout=600):
        argv = [self.bin, *self._base, "--no-session-persistence", "--tools", ""]
        if model:
            argv += ["--model", model]
        proc = self._complete_with(argv, prompt, timeout)
        return self._result(proc.stdout).get("result") or ""


class CodexAdapter(Adapter):
    """OpenAI Codex CLI (`codex exec --json`) headless adapter with isolated CODEX_HOME."""

    name = "codex"
    verified = True
    skills_subdir = ".agents/skills"
    streams_events = True
    _base = [
        "exec", "--json", "--ephemeral", "--skip-git-repo-check",
        "--ignore-user-config", "--ignore-rules",
    ]
    _base_with_isolated_config = [
        "exec", "--json", "--ephemeral", "--skip-git-repo-check",
        "--ignore-rules",
    ]
    _PROVIDER_ALLOWED_KEYS = (
        "name", "base_url", "wire_api", "env_key", "requires_openai_auth",
        "stream_idle_timeout_ms", "request_max_retries", "stream_max_retries",
        "http_headers", "query_params",
    )
    _PROFILE_ALLOWED_KEYS = (
        "model", "model_provider", "model_reasoning_effort",
        "model_context_window", "model_auto_compact_token_limit",
    )

    def __init__(self, bin=None, home=None):
        super().__init__(bin or "codex")
        self.home_override = home

    def _source_codex_dir(self) -> Path | None:
        candidates: list[Path] = []
        if self.home_override:
            base = Path(self.home_override).expanduser()
            candidates.extend([base, base / ".codex"])
        env_home = os.environ.get("CODEX_HOME")
        if env_home:
            candidates.append(Path(env_home).expanduser())
        candidates.append(Path.home() / ".codex")
        for cand in candidates:
            if cand.is_dir() and (
                (cand / "auth.json").is_file()
                or (cand / "config.toml").is_file()
                or any(cand.glob("*.config.toml"))
            ):
                return cand
        return None

    def _source_codex_auth(self) -> Path | None:
        src_dir = self._source_codex_dir()
        if src_dir is not None and (src_dir / "auth.json").is_file():
            return src_dir / "auth.json"
        return None

    @staticmethod
    def _toml_key(key: str) -> str:
        return key if re.match(r"^[A-Za-z0-9_-]+$", key) else json.dumps(key)

    @classmethod
    def _toml_val(cls, val) -> str | None:
        if isinstance(val, bool):
            return "true" if val else "false"
        if isinstance(val, (int, float)):
            return str(val)
        if isinstance(val, str):
            return json.dumps(val)
        if isinstance(val, list):
            items = [cls._toml_val(x) for x in val]
            if all(i is not None for i in items):
                return "[" + ", ".join(i for i in items if i is not None) + "]"
        return None

    def _source_profiles_and_providers(self) -> tuple[set[str], set[str]]:
        src_dir = self._source_codex_dir()
        if src_dir is None:
            return set(), set()
        profiles = {
            p.name[:-len(".config.toml")]
            for p in src_dir.glob("*.config.toml")
            if p.is_file() and p.name != "config.toml"
        }
        providers: set[str] = set()
        cfg = src_dir / "config.toml"
        if cfg.is_file():
            try:
                parsed = tomllib.loads(cfg.read_text(encoding="utf-8"))
                mp = parsed.get("model_providers")
                if isinstance(mp, dict):
                    providers = {str(k) for k, v in mp.items() if isinstance(v, dict)}
            except (OSError, tomllib.TOMLDecodeError):
                pass
        return profiles, providers

    def _stage_sanitized_providers_and_profiles(self, src_dir: Path, codex_dir: Path) -> None:
        """Copy ONLY `[model_providers.*]` and model/provider profile keys into the
        isolated `CODEX_HOME`, stripping user `mcp_servers`, `plugins`, `projects`,
        `marketplaces`, and rules so eval sandboxes stay clean while supporting custom
        providers (e.g., Tokenflow) inside `linux-unshare`."""
        cfg_src = src_dir / "config.toml"
        if cfg_src.is_file():
            try:
                parsed = tomllib.loads(cfg_src.read_text(encoding="utf-8"))
            except (OSError, tomllib.TOMLDecodeError):
                parsed = {}
            mp = parsed.get("model_providers")
            if isinstance(mp, dict) and mp:
                lines: list[str] = []
                for pname, pcfg in sorted(mp.items()):
                    if not isinstance(pcfg, dict):
                        continue
                    pkey = self._toml_key(str(pname))
                    lines.append(f"[model_providers.{pkey}]")
                    subtables: list[tuple[str, dict]] = []
                    for k in self._PROVIDER_ALLOWED_KEYS:
                        if k not in pcfg:
                            continue
                        v = pcfg[k]
                        if isinstance(v, dict):
                            subtables.append((k, v))
                        else:
                            tv = self._toml_val(v)
                            if tv is not None:
                                lines.append(f"{self._toml_key(k)} = {tv}")
                    for sk, sv in subtables:
                        lines.append(f"\n[model_providers.{pkey}.{self._toml_key(sk)}]")
                        for ik, iv in sorted(sv.items()):
                            tv = self._toml_val(iv)
                            if tv is not None:
                                lines.append(f"{self._toml_key(str(ik))} = {tv}")
                    auth = pcfg.get("auth")
                    if isinstance(auth, dict):
                        cmd = auth.get("command")
                        args = auth.get("args")
                        staged_auth: dict = {}
                        if (
                            cmd == "cat"
                            and isinstance(args, list)
                            and len(args) == 1
                            and isinstance(args[0], str)
                        ):
                            token_src = Path(args[0]).expanduser()
                            if token_src.is_file():
                                safe = re.sub(r"[^A-Za-z0-9._-]+", "_", str(pname))
                                dst_name = f".provider-auth-{safe}"
                                dst_path = codex_dir / dst_name
                                shutil.copy2(token_src, dst_path)
                                try:
                                    os.chmod(dst_path, 0o600)
                                except OSError:
                                    pass
                                staged_auth = {
                                    "command": "sh",
                                    "args": ["-c", f'cat "$CODEX_HOME/{dst_name}"'],
                                }
                        if not staged_auth:
                            for ak in ("command", "args"):
                                if ak in auth:
                                    staged_auth[ak] = auth[ak]
                        if staged_auth:
                            lines.append(f"\n[model_providers.{pkey}.auth]")
                            for ak, av in staged_auth.items():
                                tv = self._toml_val(av)
                                if tv is not None:
                                    lines.append(f"{self._toml_key(ak)} = {tv}")
                    lines.append("")
                if lines:
                    cfg_dst = codex_dir / "config.toml"
                    cfg_dst.write_text("\n".join(lines).rstrip() + "\n", encoding="utf-8")
                    try:
                        os.chmod(cfg_dst, 0o600)
                    except OSError:
                        pass

        for prof_src in sorted(src_dir.glob("*.config.toml")):
            if not prof_src.is_file() or prof_src.name == "config.toml":
                continue
            try:
                pdata = tomllib.loads(prof_src.read_text(encoding="utf-8"))
            except (OSError, tomllib.TOMLDecodeError):
                continue
            plines: list[str] = []
            for k in self._PROFILE_ALLOWED_KEYS:
                if k in pdata:
                    tv = self._toml_val(pdata[k])
                    if tv is not None:
                        plines.append(f"{self._toml_key(k)} = {tv}")
            if plines:
                prof_dst = codex_dir / prof_src.name
                prof_dst.write_text("\n".join(plines) + "\n", encoding="utf-8")
                try:
                    os.chmod(prof_dst, 0o600)
                except OSError:
                    pass

    def _resolve_model_args(self, model: str | None) -> tuple[bool, list[str]]:
        """Return `(use_isolated_config, cli_flags)` for `model`.

        - Known Codex profile (`<name>.config.toml`): uses isolated sanitized config + `-p <name>`.
        - Explicit `<provider>/<model>` matching `[model_providers.<provider>]`: uses isolated
          sanitized config + `-c model_provider=<provider> -m <model>`.
        - Default / OpenAI model: keeps `--ignore-user-config` + optional `-m <model>`.
        """
        if not model:
            return False, []
        profiles, providers = self._source_profiles_and_providers()
        if model in profiles:
            return True, ["-p", model]
        if "/" in model:
            prov, model_id = model.split("/", 1)
            if prov in providers and model_id:
                return True, ["-c", f"model_provider={prov}", "-m", model_id]
        return False, ["-m", model]

    def _prepare_isolated_home(self, target_home: Path) -> dict[str, str]:
        codex_dir = target_home / ".codex"
        codex_dir.mkdir(parents=True, exist_ok=True)
        src_dir = self._source_codex_dir()
        auth_src = self._source_codex_auth()
        if auth_src is not None:
            auth_dst = codex_dir / "auth.json"
            shutil.copy2(auth_src, auth_dst)
            try:
                os.chmod(auth_dst, 0o600)
            except OSError:
                pass
        if src_dir is not None:
            self._stage_sanitized_providers_and_profiles(src_dir, codex_dir)
        env = dict(os.environ)
        for leaked in (
            "CODEX_SESSION_ID", "ANTIGRAVITY_CONVERSATION_ID", "CLAUDECODE",
            "RIFF_SESSION", "CLAUDE_CONFIG_DIR", "PI_CODING_AGENT_DIR",
        ):
            env.pop(leaked, None)
        env["HOME"] = str(target_home)
        env["CODEX_HOME"] = str(codex_dir)
        env["RIFF_HOME"] = str(target_home / ".riff")
        return env

    def run_env(self, workdir: Path) -> dict[str, str]:
        return self._prepare_isolated_home(Path(workdir).resolve().parent / "u-home")

    def command(self, prompt, workdir, model, extra_args=None):
        use_cfg, model_args = self._resolve_model_args(model)
        base = self._base_with_isolated_config if use_cfg else self._base
        argv = [self.bin, *base, "--dangerously-bypass-approvals-and-sandbox", *(extra_args or []), *model_args]
        return argv + ["-"], prompt

    @staticmethod
    def _item_reads(event) -> set[str]:
        item = event.get("item") or {}
        itype = str(item.get("type") or "")
        if itype == "command_execution":
            return skill_loads("command_execution", str(item.get("command", "")))
        if itype in ("file_read", "read_file", "tool_call", "mcp_tool_call"):
            return skill_loads(itype, item)
        return set()

    def detect_line(self, line):
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            return set()
        return self._item_reads(event) if str(event.get("type", "")).startswith("item.") else set()

    def parse(self, stdout, workdir):
        text, tokens, seen_usage, read, error = "", 0, False, set(), None
        in_tok = out_tok = cache_rd = cache_wr = reasoning_tok = 0
        seen_reasoning = False
        turns = 0
        tool_calls: list[dict] = []
        for event in _json_lines(stdout):
            kind = str(event.get("type", ""))
            if kind.startswith("item."):
                read |= self._item_reads(event)
                item = event.get("item") or {}
                if kind == "item.completed" and item.get("type") == "command_execution":
                    tool_calls.append({"name": "command_execution",
                                       "parameters": {"command": str(item.get("command", ""))}})
                if kind == "item.completed" and item.get("type") == "agent_message":
                    text = item.get("text", "")
            elif kind == "turn.completed":
                turns += 1
                usage = event.get("usage") or {}
                parts = [usage.get(k) for k in ("input_tokens", "output_tokens")]
                if all(isinstance(p, int) for p in parts):
                    in_tok += parts[0]
                    out_tok += parts[1]
                    tokens += sum(parts)
                    seen_usage = True
                if isinstance(usage.get("cached_input_tokens"), int):
                    cache_rd += usage["cached_input_tokens"]
                if isinstance(usage.get("cache_write_input_tokens"), int):
                    cache_wr += usage["cache_write_input_tokens"]
                if isinstance(usage.get("reasoning_output_tokens"), int):
                    reasoning_tok += usage["reasoning_output_tokens"]
                    seen_reasoning = True
            elif kind in ("turn.failed", "error"):
                error = str(event.get("error") or event.get("message") or kind)[:300]
        # Codex/OpenAI reports input_tokens inclusive of cached_input_tokens.
        uncached = max(0, in_tok - cache_rd - cache_wr) if seen_usage else None
        c_rd = cache_rd if seen_usage else None
        c_wr = cache_wr if seen_usage else None
        o_t = out_tok if seen_usage else None
        thk = reasoning_tok if seen_reasoning else None
        ctx_in, eff_cost = compute_token_accounting(uncached, c_rd, c_wr, o_t)
        read = _expand_skill_globs(read, workdir, self.skills_subdir)
        return RunResult(
            text, tokens if seen_usage else None, stdout.splitlines(), read, error,
            input_tokens=in_tok if seen_usage else None, output_tokens=o_t,
            cache_read_tokens=c_rd, thinking_tokens=thk, num_turns=turns or None,
            uncached_input_tokens=uncached, cache_write_tokens=c_wr,
            context_input_tokens=ctx_in, effective_cost_tokens=eff_cost,
            tool_calls=tool_calls,
        )

    def tool_log(self, transcript_lines):
        steps = []
        for event in _json_lines("\n".join(transcript_lines)):
            item = event.get("item") or {}
            if event.get("type") == "item.completed" and item.get("type") == "command_execution":
                steps.append(("command", str(item.get("command", "")),
                              str(item.get("aggregated_output", "")),
                              item.get("exit_code") not in (0, None)))
        return format_steps(steps)

    def complete(self, prompt, model, timeout=600):
        use_cfg, model_args = self._resolve_model_args(model)
        base = self._base_with_isolated_config if use_cfg else self._base
        argv = [self.bin, *base, "--dangerously-bypass-approvals-and-sandbox", *model_args]
        confinement = "unshare" if unshare_available() else "none"
        with tempfile.TemporaryDirectory(prefix="proj-") as tmp:
            base = Path(tmp)
            work = base / "work"
            work.mkdir()
            env = self._prepare_isolated_home(base / "u-home")
            proc = execute(
                argv + ["-"], prompt, work, timeout, env,
                confinement=confinement, readonly_workdir=True,
            )
        if proc.exit_code != 0:
            tail = (proc.stderr or proc.stdout)[-800:]
            raise HarnessError(f"{self.name} completion failed (exit {proc.exit_code}, "
                               f"timed_out={proc.timed_out}): {tail}")
        return self.parse(proc.stdout, Path(".")).response


class CommandAdapter(Adapter):
    """Generic adapter for any CLI: `--agent-cmd` is a template with {prompt_file},
    {workdir} and {skill_dir}; stdout is the response; trigger detection is a
    substring match on `<name>/SKILL.md` in stdout."""

    name = "command"
    verified = False

    def __init__(self, bin=None, home=None, cmd=None, skills_dir=None):
        super().__init__(bin)
        if not cmd:
            raise HarnessError("--agent command requires --agent-cmd")
        self.template = shlex.split(cmd)
        self.skills_subdir = skills_dir or ".agents/skills"

    def skill_args(self, installed):
        return [str(installed)] if installed else []

    def suite_args(self, installed):
        # {skill_dir} names the directory that holds every installed skill.
        return [str(installed[0].parent)] if installed else []

    def command(self, prompt, workdir, model, extra_args=None):
        prompt_file = Path(workdir).parent / "prompt.md"
        if prompt_file.parent.is_dir():  # absent during --dry-run
            prompt_file.write_text(prompt, encoding="utf-8")
        skill_dir = (extra_args or [""])[0]
        values = {"prompt_file": str(prompt_file), "workdir": str(workdir), "skill_dir": skill_dir}
        return [token.format(**values) for token in self.template], None

    def parse(self, stdout, workdir):
        return RunResult(stdout.strip(), None, stdout.splitlines(), skill_names_in(stdout))

    def complete(self, prompt, model, timeout=600):
        with tempfile.TemporaryDirectory(prefix="proj-") as tmp:
            work = Path(tmp) / "work"
            work.mkdir()
            argv, _ = self.command(prompt, work, model, [])
            proc = execute(argv, None, work, timeout, self.env())
        if proc.exit_code != 0:
            raise HarnessError(f"command completion failed (exit {proc.exit_code})")
        return proc.stdout.strip()


class AntigravityAdapter(Adapter):
    """Google Antigravity CLI (`agy`) verified headless adapter.

    Runs each trial against a fresh ephemeral HOME (`<sandbox>/u-home`) carrying
    only a mode-0600 copy of `antigravity-oauth-token`, so global rules
    (`~/.gemini/AGENTS.md`), plugins (`~/.gemini/config/plugins/`), global skills,
    and host conversation databases never leak into baseline or treatment runs.
    Optional `global_prompt_file` injects an explicit candidate `~/.gemini/AGENTS.md`
    ONLY when requested (e.g., Suite D global-prompt evals).
    Streams prompts over stdin via `--input-format stream-json` (zero ARG_MAX limit).
    """

    name = "antigravity"
    verified = True
    skills_subdir = ".agents/skills"
    streams_events = True
    _base = ["--input-format", "stream-json", "--output-format", "stream-json"]
    _NO_TOOL_PREAMBLE = (
        "SYSTEM INSTRUCTION (STRICT): Do NOT invoke any tools, shell commands, file operations, "
        "or external actions. Answer strictly from the text inside this prompt and output only "
        "the requested format.\n\n"
    )
    _COMPLETE_TOOL_RETRIES = 2

    def __init__(self, bin=None, home=None, global_prompt_file: Path | str | None = None):
        super().__init__(bin or "agy")
        self.home_override = home
        if global_prompt_file is not None:
            gp = Path(global_prompt_file).expanduser().resolve()
            if not gp.is_file():
                raise HarnessError(f"global prompt file not found: {gp}")
            self.global_prompt_file: Path | None = gp
        else:
            self.global_prompt_file = None

    def _source_oauth_token(self) -> Path | None:
        candidates: list[Path] = []
        if self.home_override:
            base = Path(self.home_override).expanduser()
            candidates.extend([
                base / "antigravity-oauth-token",
                base / ".gemini" / "antigravity-cli" / "antigravity-oauth-token",
                base / "antigravity-cli" / "antigravity-oauth-token",
            ])
        candidates.append(Path.home() / ".gemini" / "antigravity-cli" / "antigravity-oauth-token")
        for cand in candidates:
            if cand.is_file():
                return cand
        return None

    def _prepare_isolated_home(
        self, target_home: Path, *, inject_global_prompt: bool = True
    ) -> dict[str, str]:
        cli_dir = target_home / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True, exist_ok=True)
        token_src = self._source_oauth_token()
        if token_src is not None:
            token_dst = cli_dir / "antigravity-oauth-token"
            shutil.copy2(token_src, token_dst)
            try:
                os.chmod(token_dst, 0o600)
            except OSError:
                pass
        if inject_global_prompt and self.global_prompt_file is not None:
            agents_md = target_home / ".gemini" / "AGENTS.md"
            agents_md.write_text(
                self.global_prompt_file.read_text(encoding="utf-8"),
                encoding="utf-8",
            )
        env = dict(os.environ)
        for leaked in ("ANTIGRAVITY_CONVERSATION_ID", "CLAUDECODE", "CODEX_SESSION_ID",
                       "RIFF_SESSION", "CLAUDE_CONFIG_DIR", "CODEX_HOME",
                       "PI_CODING_AGENT_DIR"):
            env.pop(leaked, None)
        env["HOME"] = str(target_home)
        env["RIFF_HOME"] = str(target_home / ".riff")
        return env

    def run_env(self, workdir: Path) -> dict[str, str]:
        return self._prepare_isolated_home(Path(workdir).resolve().parent / "u-home")

    @staticmethod
    def _stream_prompt(prompt: str) -> str:
        return json.dumps({"event": "user", "message": {"content": prompt}},
                          ensure_ascii=False) + "\n"

    def command(self, prompt, workdir, model, extra_args=None):
        argv = [self.bin, *self._base, "--dangerously-skip-permissions", *(extra_args or [])]
        if model:
            argv += ["--model", model]
        return argv, self._stream_prompt(prompt)

    def command_multi_turn(
        self,
        prompts: list[str],
        workdir: Path,
        model: str | None,
        extra_args: list[str] | None = None,
    ) -> tuple[list[str], str]:
        argv = [self.bin, *self._base, "--dangerously-skip-permissions", *(extra_args or [])]
        if model:
            argv += ["--model", model]
        stdin_text = "".join(self._stream_prompt(p) for p in prompts)
        return argv, stdin_text

    def detect_line(self, line):
        line = line.strip()
        if '"step_update"' not in line or '"tool"' not in line:
            return set()
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            return set()
        if event.get("event") != "step_update":
            return set()
        su = event.get("step_update") or {}
        if su.get("step_type") != "tool":
            return set()
        ti = su.get("tool_info") or {}
        tool_name = str(su.get("tool_name") or ti.get("name") or "")
        return skill_loads(tool_name, ti.get("parameters") or {})

    @staticmethod
    def _extract_agy_usage(usage: dict) -> tuple[int | None, int | None, int | None, int | None, int | None, int | None]:
        """Extract normalized usage fields from an `agy` result usage dict.

        `agy` reports `input_tokens` as cumulative uncached input tokens (separate from
        `cache_read_tokens`) for both Gemini and Claude models, and `total_tokens` as
        `input_tokens + output_tokens`.
        """
        total = usage.get("total_tokens") if isinstance(usage.get("total_tokens"), int) else None
        in_tok = usage.get("input_tokens") if isinstance(usage.get("input_tokens"), int) else None
        out_tok = usage.get("output_tokens") if isinstance(usage.get("output_tokens"), int) else None
        cache_rd = usage.get("cache_read_tokens") if isinstance(usage.get("cache_read_tokens"), int) else None
        cache_wr = None
        for k in ("cache_write_tokens", "cache_creation_tokens", "cache_creation_input_tokens"):
            if isinstance(usage.get(k), int):
                cache_wr = usage[k]
                break
        thinking = usage.get("thinking_tokens") if isinstance(usage.get("thinking_tokens"), int) else None
        if in_tok is not None:
            if cache_rd is None:
                cache_rd = 0
            if cache_wr is None:
                cache_wr = 0
        return total, in_tok, out_tok, cache_rd, cache_wr, thinking

    def parse(self, stdout, workdir):
        text = ""
        tokens = input_tokens = output_tokens = cache_read_tokens = cache_write_tokens = None
        thinking_tokens = num_turns = model_duration_ms = None
        read: set[str] = set()
        asked = False
        error: str | None = None
        seen_result = False
        turn_responses: list[str] = []
        tool_calls_by_idx: dict[tuple[int | None, str], dict] = {}
        extra_tool_calls: list[dict] = []

        for event in _json_lines(stdout):
            kind = event.get("event")
            if kind == "step_update":
                su = event.get("step_update") or {}
                if su.get("step_type") == "tool":
                    ti = su.get("tool_info") or {}
                    tname = str(su.get("tool_name") or ti.get("name") or "")
                    params = ti.get("parameters") or {}
                    idx = su.get("step_index")
                    state = su.get("state")
                    record = {
                        "step_index": idx,
                        "name": tname,
                        "state": state,
                        "parameters": params if isinstance(params, dict) else {},
                        "output": _result_text(ti.get("output") or "") if state == "DONE" else "",
                        "is_error": ti.get("error") is not None if state == "DONE" else False,
                    }
                    if isinstance(idx, int):
                        prev = tool_calls_by_idx.get((idx, tname))
                        if prev is None or state == "DONE":
                            tool_calls_by_idx[(idx, tname)] = record
                    else:
                        extra_tool_calls.append(record)
                    if tname in ASK_USER_TOOLS:
                        asked = True
                    else:
                        read |= skill_loads(tname, params)
            elif kind == "result":
                seen_result = True
                res = event.get("result") or {}
                if isinstance(res.get("response"), str):
                    text = res["response"]
                    turn_responses.append(text)
                status = str(res.get("status") or "")
                if status and status != "SUCCESS":
                    err_detail = str(res.get("error") or status)[:300]
                    error = f"{status}: {err_detail}" if res.get("error") else status
                elif res.get("error"):
                    error = str(res["error"])[:300]
                if isinstance(res.get("num_turns"), int):
                    num_turns = res["num_turns"]
                if isinstance(res.get("duration_seconds"), (int, float)):
                    model_duration_ms = round(float(res["duration_seconds"]) * 1000)
                usage = res.get("usage") or {}
                if usage:
                    (tokens, input_tokens, output_tokens, cache_read_tokens,
                     cache_write_tokens, thinking_tokens) = self._extract_agy_usage(usage)
            elif "status" in event and "response" in event:
                # Also handle single-envelope `--output-format json` gracefully.
                seen_result = True
                text = str(event.get("response") or "")
                turn_responses.append(text)
                if event.get("status") != "SUCCESS":
                    error = str(event.get("error") or event.get("status"))[:300]
                if isinstance(event.get("duration_seconds"), (int, float)):
                    model_duration_ms = round(float(event["duration_seconds"]) * 1000)
                usage = event.get("usage") or {}
                if usage:
                    (tokens, input_tokens, output_tokens, cache_read_tokens,
                     cache_write_tokens, thinking_tokens) = self._extract_agy_usage(usage)
                if isinstance(event.get("num_turns"), int):
                    num_turns = event["num_turns"]
            else:
                # Also flag any raw Anthropic-style tool_use blocks if emitted.
                msg = event.get("message")
                content = msg.get("content") if isinstance(msg, dict) else None
                if isinstance(content, list):
                    for block in content:
                        if isinstance(block, dict) and block.get("type") == "tool_use":
                            extra_tool_calls.append({
                                "step_index": None,
                                "name": str(block.get("name") or ""),
                                "state": "DONE",
                                "parameters": block.get("input") or {},
                                "output": "",
                                "is_error": False,
                            })

        if not seen_result and not text and error is None and stdout.strip():
            error = "antigravity stream ended without a terminal result event"
        ordered_tools = [
            v for _, v in sorted(tool_calls_by_idx.items(), key=lambda kv: (kv[0][0] or 0, kv[0][1]))
        ] + extra_tool_calls
        uncached = input_tokens
        ctx_in, eff_cost = compute_token_accounting(
            uncached, cache_read_tokens, cache_write_tokens, output_tokens
        )
        read = _expand_skill_globs(read, workdir, self.skills_subdir)
        return RunResult(
            response=text, tokens=tokens, transcript_lines=stdout.splitlines(),
            read_skill=read, error=error, asked_user=asked,
            input_tokens=input_tokens, output_tokens=output_tokens,
            cache_read_tokens=cache_read_tokens, thinking_tokens=thinking_tokens,
            num_turns=num_turns, uncached_input_tokens=uncached,
            cache_write_tokens=cache_write_tokens, context_input_tokens=ctx_in,
            effective_cost_tokens=eff_cost, model_duration_ms=model_duration_ms,
            tool_calls=ordered_tools, turn_responses=turn_responses,
        )

    def tool_log(self, transcript_lines):
        steps = []
        active: dict[int, tuple[str, str]] = {}
        for event in _json_lines("\n".join(transcript_lines)):
            if event.get("event") != "step_update":
                continue
            su = event.get("step_update") or {}
            if su.get("step_type") != "tool":
                continue
            idx = su.get("step_index")
            ti = su.get("tool_info") or {}
            tname = str(su.get("tool_name") or ti.get("name") or "?")
            params = json.dumps(ti.get("parameters") or {}, ensure_ascii=False)
            state = su.get("state")
            if state == "ACTIVE":
                if isinstance(idx, int):
                    active[idx] = (tname, params)
            elif state == "DONE":
                if isinstance(idx, int):
                    active.pop(idx, None)
                err_obj = ti.get("error")
                is_err = err_obj is not None
                out = _result_text(ti.get("output") or (json.dumps(err_obj) if err_obj else ""))
                steps.append((tname, params, out, is_err))
        for tname, params in active.values():
            steps.append((tname, params, "(no result recorded)", False))
        return format_steps(steps)

    def complete(self, prompt, model, timeout=600):
        argv = [self.bin, *self._base, "--dangerously-skip-permissions",
                "--disable-slash-commands"]
        if model:
            argv += ["--model", model]
        confinement = "unshare" if unshare_available() else "none"
        last_tool_names: list[str] = []

        for attempt in range(self._COMPLETE_TOOL_RETRIES):
            extra_reminder = (
                "WARNING: Your previous attempt invoked a tool, which is strictly forbidden. "
                "Do NOT invoke any tool on this retry; reply directly as plain text.\n\n"
                if attempt > 0 else ""
            )
            full_prompt = self._NO_TOOL_PREAMBLE + extra_reminder + prompt
            with tempfile.TemporaryDirectory(prefix="proj-") as tmp:
                base = Path(tmp)
                work = base / "work"
                work.mkdir()
                env = self._prepare_isolated_home(base / "u-home", inject_global_prompt=False)
                if confinement == "none":
                    try:
                        os.chmod(work, 0o555)
                    except OSError:
                        pass
                try:
                    proc = execute(
                        argv, self._stream_prompt(full_prompt), work, timeout, env,
                        confinement=confinement, readonly_workdir=True,
                    )
                finally:
                    if confinement == "none":
                        try:
                            os.chmod(work, 0o755)
                        except OSError:
                            pass
            if proc.exit_code != 0:
                tail = (proc.stderr or proc.stdout)[-800:]
                raise HarnessError(f"{self.name} completion failed (exit {proc.exit_code}, "
                                   f"timed_out={proc.timed_out}): {tail}")
            parsed = self.parse(proc.stdout, Path("."))
            if parsed.error:
                raise HarnessError(f"{self.name} completion error: {parsed.error}")
            if parsed.tool_calls:
                last_tool_names = [tc.get("name", "?") for tc in parsed.tool_calls]
                continue
            return parsed.response

        raise HarnessError(
            f"{self.name} completion attempted forbidden tool call(s) after "
            f"{self._COMPLETE_TOOL_RETRIES} attempts: {', '.join(last_tool_names)}"
        )


ADAPTERS = {cls.name: cls for cls in (
    AntigravityAdapter, PiAdapter, ClaudeCodeAdapter, CodexAdapter, CommandAdapter
)}
ADAPTER_ALIASES = {"agy": "antigravity"}


def get_adapter(name: str, bin: str | None = None, home: str | None = None,
                cmd: str | None = None, skills_dir: str | None = None,
                global_prompt_file: Path | str | None = None) -> Adapter:
    canonical = ADAPTER_ALIASES.get(name, name)
    if canonical not in ADAPTERS:
        raise HarnessError(f"unknown agent '{name}'; choose from {', '.join(sorted(ADAPTERS))}")
    if canonical == "command":
        return CommandAdapter(bin, home, cmd=cmd, skills_dir=skills_dir)
    if canonical == "antigravity":
        return AntigravityAdapter(bin, home, global_prompt_file=global_prompt_file)
    if global_prompt_file is not None:
        raise HarnessError(f"--global-prompt-file is not supported for adapter '{canonical}'")
    return ADAPTERS[canonical](bin, home)


def add_agent_args(parser, required: bool = True) -> None:
    group = parser.add_argument_group("agent")
    group.add_argument("--agent", required=required,
                       choices=sorted(list(ADAPTERS) + list(ADAPTER_ALIASES)),
                       help="agent adapter (see references/agents.md)")
    group.add_argument("--agent-bin", help="agent executable (default depends on adapter)")
    group.add_argument("--agent-home", help="agent config home, e.g. for transcript lookup")
    group.add_argument("--agent-cmd", help="command template for --agent command")
    group.add_argument("--skills-dir", help="install dir relative to workdir for --agent command")
    group.add_argument("--model", help="model passed through to the agent")


def adapter_from_args(args) -> Adapter:
    return get_adapter(args.agent, bin=args.agent_bin, home=args.agent_home,
                       cmd=args.agent_cmd, skills_dir=args.skills_dir)
