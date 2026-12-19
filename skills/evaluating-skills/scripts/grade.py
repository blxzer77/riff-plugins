#!/usr/bin/env python3
"""Grade every run in an iteration against the skill's current assertions.

Script assertions (objects with "script") run mechanically; string assertions go
to an LLM grader driven by references/grader.md through the chosen agent adapter.
Writes run-*/grading.json per references/schemas.md.

Example:
    grade.py --iteration .workspace/writing-tests/iteration-1 \\
             --skill skills/writing-tests --agent pi
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

if __name__ == "__main__":
    sys.dont_write_bytecode = True

from agents import add_agent_args, adapter_from_args, get_adapter  # noqa: E402
from common import (HarnessError, die, eval_dirname, evals_dir, load_evals,  # noqa: E402
                    normalize_assertions, read_json, truncate, write_json)

LIMIT = 60_000
SCRIPT_TIMEOUT = 300
GRADER_ATTEMPTS = 3
DEFAULT_GRADER = Path(__file__).resolve().parent.parent / "references" / "grader.md"


def _broken_check(spec: dict, problem: str) -> dict:
    """A check that cannot run says nothing about the skill; the grading is invalid."""
    return {"id": spec["id"], "text": spec["text"], "passed": False, "method": "script",
            "evidence": problem, "invalid": True}


def run_script(spec: dict, skill_dir: Path, run_dir: Path, fixture: Path) -> dict:
    script = (evals_dir(skill_dir) / spec["script"]).resolve()
    if not script.is_file():
        return _broken_check(spec, f"script not found: {spec['script']}")
    if os.access(script, os.X_OK):
        argv = [str(script)]
    elif script.suffix == ".py":
        argv = [sys.executable, "-B", str(script)]
    elif script.suffix == ".sh":
        argv = ["bash", str(script)]
    else:
        return _broken_check(spec, f"script is not executable and has no known interpreter: "
                                   f"{script.name}")
    extra = spec.get("args") or []
    if not isinstance(extra, list) or not all(isinstance(a, (str, int)) for a in extra):
        return _broken_check(spec, f"assertion args must be a list of strings: {extra!r}")
    argv = argv + [str(a) for a in extra]
    outputs = run_dir / "outputs"
    env = dict(os.environ, EVAL_WORKDIR=str(outputs / "workdir"), EVAL_FIXTURE=str(fixture),
               EVAL_RESPONSE=str(outputs / "response.md"), PYTHONDONTWRITEBYTECODE="1")
    try:
        proc = subprocess.run(argv, cwd=run_dir, env=env, capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=SCRIPT_TIMEOUT)
        output = (proc.stdout + proc.stderr).strip()
        passed = proc.returncode == 0
        evidence = output[-2000:] or f"exit code {proc.returncode}"
    except subprocess.TimeoutExpired:
        passed, evidence = False, f"script timed out after {SCRIPT_TIMEOUT}s"
    except OSError as exc:
        return _broken_check(spec, f"script could not start: {exc}")
    return {"id": spec["id"], "text": spec["text"], "passed": passed,
            "evidence": evidence, "method": "script"}


def _close_brackets(text: str) -> str:
    """Append the closers a JSON document is missing at its end. Models sometimes drop
    the final brace(s) of an otherwise complete object; nothing else is repaired."""
    stack, in_str, escaped = [], False, False
    for ch in text:
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch in "{[":
            stack.append("}" if ch == "{" else "]")
        elif ch in "}]" and stack:
            stack.pop()
    return text if in_str else text + "".join(reversed(stack))


_FENCE_RE = re.compile(r"```[^\n]*\n.*?```", re.DOTALL)
_INLINE_CODE_RE = re.compile(r"`[^`\n]+`")


def normalize_markdown_for_judge(text: str) -> str:
    """Normalize decorative Markdown styling to reduce LLM-as-judge style bias
    (Judging the Judges, arXiv:2604.23178) while preserving code blocks and inline code."""
    if not text:
        return ""
    fences: list[str] = []

    def _stash_fence(m: re.Match) -> str:
        idx = len(fences)
        # Strip optional language banner adornment while keeping code verbatim.
        body = m.group(0)
        nl = body.find("\n")
        clean_block = "```\n" + body[nl + 1:] if nl != -1 else body
        fences.append(clean_block)
        return f"@@CODEBLOCK_{idx}@@"

    out = _FENCE_RE.sub(_stash_fence, text)

    inlines: list[str] = []

    def _stash_inline(m: re.Match) -> str:
        idx = len(inlines)
        inlines.append(m.group(0))
        return f"@@INLINECODE_{idx}@@"

    out = _INLINE_CODE_RE.sub(_stash_inline, out)

    cleaned_lines: list[str] = []
    for line in out.splitlines():
        # Drop decorative horizontal rules.
        if re.match(r"^\s*(?:[-*_]\s*){3,}$", line):
            continue
        # Strip blockquote markers.
        line = re.sub(r"^\s*>\s?", "", line)
        # Strip ATX heading hashes (`### Title` -> `Title`).
        line = re.sub(r"^\s*#{1,6}\s+", "", line)
        # Normalize unordered list bullets (`* `, `+ `, `• ` -> `- `).
        line = re.sub(r"^(\s*)[*+•]\s+", r"\1- ", line)
        # Strip bold/italic emphasis wrappers without touching identifiers with underscores.
        line = re.sub(r"\*\*([^*\n]+)\*\*", r"\1", line)
        line = re.sub(r"__([^_\n]+)__", r"\1", line)
        line = re.sub(r"(?<!\*)\*([^*\n]+)\*(?!\*)", r"\1", line)
        cleaned_lines.append(line.rstrip())

    out = "\n".join(cleaned_lines)
    out = re.sub(r"\n{3,}", "\n\n", out).strip()

    for idx, snippet in enumerate(inlines):
        out = out.replace(f"@@INLINECODE_{idx}@@", snippet)
    for idx, block in enumerate(fences):
        out = out.replace(f"@@CODEBLOCK_{idx}@@", block)
    return out


def _extract_json_from_slice(text: str) -> dict | None:
    decoder = json.JSONDecoder()
    for i, char in enumerate(text):
        if char != "{":
            continue
        for candidate in (text[i:], _close_brackets(text[i:].rstrip())):
            try:
                obj, _ = decoder.raw_decode(candidate)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict) and isinstance(obj.get("assertion_results"), list):
                return obj
    return None


def extract_json(text: str) -> dict | None:
    # Prefer JSON emitted after a CoT-first `</analysis>` block when present.
    marker = "</analysis>"
    pos = text.lower().rfind(marker)
    if pos != -1:
        after = _extract_json_from_slice(text[pos + len(marker):])
        if after is not None:
            return after
    return _extract_json_from_slice(text)


def section(title: str, body: str) -> str:
    body, cut = truncate(body, LIMIT)
    note = f"\n[truncated to the first {LIMIT} characters]" if cut else ""
    return f"## {title}\n\n{body or '(empty)'}{note}\n"


def tool_log(run_adapter, outputs: Path) -> str:
    transcript = outputs / "transcript.jsonl"
    if run_adapter is None or not transcript.is_file():
        return ""
    lines = transcript.read_text(encoding="utf-8", errors="replace").splitlines()
    return run_adapter.tool_log(lines)


def grader_prompt(instructions: str, meta: dict, specs: list[dict], run_dir: Path,
                  run_adapter=None) -> str:
    outputs = run_dir / "outputs"
    raw_response = (outputs / "response.md").read_text(encoding="utf-8", errors="replace") \
        if (outputs / "response.md").is_file() else ""
    response = normalize_markdown_for_judge(raw_response)
    patch = (outputs / "changes.patch").read_text(encoding="utf-8", errors="replace") \
        if (outputs / "changes.patch").is_file() else ""
    actions = tool_log(run_adapter, outputs)
    workdir = outputs / "workdir"
    files = sorted(p.relative_to(workdir).as_posix() for p in workdir.rglob("*") if p.is_file()) \
        if workdir.is_dir() else []
    timing = read_json(run_dir / "timing.json") if (run_dir / "timing.json").is_file() else {}
    numbered = "\n".join(f"- {s['id']}: {s['text']}" for s in specs)
    run_meta = json.dumps({k: timing.get(k) for k in (
        "configuration", "treatment_status", "skill_loaded", "timed_out",
        "attempts", "error", "skill_load_evidence")}, ensure_ascii=False, indent=2)
    return "\n".join([
        instructions.strip(), "",
        "# Grading protocol (CoT-first, artifact-anchored, style-neutral)", "",
        "- The agent's final response below has been Markdown-normalized; ignore stylistic "
        "polish or length and judge strictly on concrete evidence.",
        "- Do NOT perform position swapping on assertions or adversarial cases; evaluate each "
        "assertion independently in the exact order listed.",
        "- FIRST write a brief `<analysis>...</analysis>` block that checks `outputs/changes.patch`, "
        "the chronological tool call log, and the final working directory files BEFORE weighing "
        "claims in `response.md`. Cite concrete diff lines or tool calls for every assertion ID.",
        "- IMMEDIATELY AFTER `</analysis>`, emit one JSON verdict object matching the schema below.", "",
        "# Run metadata (do not infer missing evidence)", "", run_meta, "",
        "# Material to grade", "",
        section("Task prompt given to the agent", meta.get("prompt", "")),
        section("Expected output", meta.get("expected_output", "")),
        section("Assertions to grade (stable IDs)", numbered),
        section("Changes the agent made to the working directory (outputs/changes.patch)", patch),
        section("Tool calls the agent made, in order, with clipped results", actions
                or "(not available for this agent)"),
        section("Files in the final working directory", "\n".join(files[:300])),
        section("Agent's final response (Markdown-normalized outputs/response.md)", response),
        "Respond with `<analysis>...</analysis>` followed by one JSON object shaped like:",
        '{"assertion_results": [{"id": "<stable assertion id>", "passed": true, '
        '"evidence": "<quote or concrete reference>"}], "claims": [], '
        '"eval_feedback": {"suggestions": [], "overall": ""}}',
        "Include every assertion exactly once by id. Do not add unknown ids or use text as the id.",
    ])


def grade_llm(adapter, model, instructions, meta, specs, run_dir,
              run_adapter=None) -> tuple[list[dict], dict]:
    prompt = grader_prompt(instructions, meta, specs, run_dir, run_adapter)
    parsed, error, raw = None, "", ""
    for _ in range(GRADER_ATTEMPTS):
        try:
            raw = adapter.complete(prompt, model)
            parsed = extract_json(raw)
            error = "" if parsed else "no JSON object with assertion_results in reply"
        except HarnessError as exc:
            error, parsed = str(exc), None
        if parsed:
            break
    expected = {s["id"] for s in specs}
    if not parsed:
        (run_dir / "grader-raw.txt").write_text(f"{error}\n\n{raw}", encoding="utf-8")
        evidence = f"grader output unparseable after {GRADER_ATTEMPTS} attempts ({error[:300]}); " \
                   "see grader-raw.txt"
        return [{"id": s["id"], "text": s["text"], "passed": False,
                 "evidence": evidence, "method": "llm"} for s in specs], \
               {"status": "invalid", "grading_error": evidence}

    verdicts = [r for r in parsed["assertion_results"] if isinstance(r, dict)]
    ids = [r.get("id") for r in verdicts]
    if (any(not isinstance(i, str) for i in ids) or len(ids) != len(set(ids))
            or set(ids) != expected):
        evidence = "grader returned duplicate, missing, or unknown assertion IDs"
        return [{"id": s["id"], "text": s["text"], "passed": False,
                 "evidence": evidence, "method": "llm"} for s in specs], \
               {"status": "invalid", "grading_error": evidence}

    by_id = {r["id"]: r for r in verdicts}
    results = [{"id": s["id"], "text": s["text"],
                "passed": by_id[s["id"]].get("passed") is True,
                "evidence": str(by_id[s["id"]].get("evidence", "")), "method": "llm"}
               for s in specs]
    extras = {k: parsed[k] for k in ("claims", "eval_feedback") if k in parsed}
    return results, extras


def grade_run(run_dir, eval_dir, specs, skill_dir, adapter, model, instructions, only_scripts,
              run_adapter=None):
    meta = read_json(eval_dir / "eval_metadata.json")
    fixture = eval_dir / "fixture"
    results: dict[int, dict] = {}
    llm_specs = []
    for i, spec in enumerate(specs):
        if spec.get("script"):
            results[i] = run_script(spec, skill_dir, run_dir, fixture)
        elif not only_scripts:
            llm_specs.append((i, spec))
    extras = {}
    if llm_specs:
        llm_results, extras = grade_llm(adapter, model, instructions, meta,
                                        [s for _, s in llm_specs], run_dir, run_adapter)
        for (i, _), result in zip(llm_specs, llm_results):
            results[i] = result
    graded = [results[i] for i in sorted(results)]
    broken = [r["id"] for r in graded if r.pop("invalid", False)]
    if broken:
        extras["status"] = "invalid"
        extras["grading_error"] = "; ".join(
            filter(None, [extras.get("grading_error"),
                          f"checks could not run: {', '.join(map(str, broken))}"]))
    passed = sum(1 for r in graded if r["passed"])
    timing = read_json(run_dir / "timing.json") if (run_dir / "timing.json").is_file() else {}
    data = {"status": extras.pop("status", "valid"),
            "assertion_results": graded,
            "summary": {"passed": passed, "failed": len(graded) - passed, "total": len(graded),
                        "pass_rate": round(passed / len(graded), 4) if graded else None}}
    if timing.get("treatment_status") is not None:
        data["treatment_status"] = timing["treatment_status"]
    if llm_specs:
        data["grading_protocol"] = "cot_first_normalized_md"
    data.update(extras)
    write_json(run_dir / "grading.json", data)
    return data["summary"]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--iteration", required=True, type=Path, help="iteration-N directory")
    parser.add_argument("--skill", required=True, type=Path,
                        help="skill whose evals/<skill-name>/evals.json holds the assertions")
    parser.add_argument("--only-scripts", action="store_true",
                        help="grade script assertions only (skip LLM-graded ones)")
    parser.add_argument("--skip-untreated", action="store_true",
                        help="skip grading with-skill runs that did not load the skill "
                             "(default: grade them too so aggregate.py can report both ITT and TOT)")
    parser.add_argument("--grader-instructions", type=Path, default=DEFAULT_GRADER,
                        help="grader instructions file (default: references/grader.md)")
    parser.add_argument("--jobs", type=int, default=2, help="parallel grading runs")
    add_agent_args(parser, required=False)
    args = parser.parse_args()

    iter_dir = args.iteration.resolve()
    skill_dir = args.skill.resolve()
    if not iter_dir.is_dir():
        die(f"no such iteration directory: {iter_dir}")
    try:
        evals = {eval_dirname(e): e for e in load_evals(skill_dir)}
    except HarnessError as exc:
        die(str(exc))

    work = []
    for eval_dir in sorted(iter_dir.glob("eval-*")):
        if eval_dir.name not in evals:
            print(f"warning: {eval_dir.name} is not in evals.json; skipped", file=sys.stderr)
            continue
        try:
            specs = normalize_assertions(evals[eval_dir.name].get("assertions"))
        except HarnessError as exc:
            die(f"{eval_dir.name}: {exc}")
        meta_path = eval_dir / "eval_metadata.json"
        meta = read_json(meta_path)
        meta["assertions"] = specs
        write_json(meta_path, meta)
        for run_dir in sorted(eval_dir.glob("*/run-*")):
            timing = read_json(run_dir / "timing.json") if (run_dir / "timing.json").is_file() else {}
            if timing.get("error") or timing.get("timed_out"):
                reason = timing.get("error") or "timed out"
                print(f"warning: {run_dir.relative_to(iter_dir)} is invalid ({reason}); "
                      "not graded (re-run it)", file=sys.stderr)
                (run_dir / "grading.json").unlink(missing_ok=True)
                continue
            if timing.get("treatment_status") == "not_treated" and args.skip_untreated:
                write_json(run_dir / "grading.json", {
                    "status": "not_treated",
                    "treatment_status": "not_treated",
                    "summary": {"passed": None, "failed": None, "total": 0,
                                "pass_rate": None},
                    "reason": "with-skill run did not load the skill",
                })
                print(f"warning: {run_dir.relative_to(iter_dir)} did not load the skill; "
                      "excluded from treatment grading (--skip-untreated)", file=sys.stderr)
                continue
            work.append((run_dir, eval_dir, specs))
    if not work:
        die(f"no runs found under {iter_dir}")

    needs_llm = not args.only_scripts and any(
        not s.get("script") for _, _, specs in work for s in specs)
    adapter, instructions = None, ""
    if needs_llm:
        if not args.agent:
            die("string assertions need an LLM grader: pass --agent (or use --only-scripts)")
        if not args.grader_instructions.is_file():
            die(f"grader instructions not found: {args.grader_instructions}")
        instructions = args.grader_instructions.read_text(encoding="utf-8")
        try:
            adapter = adapter_from_args(args)
        except HarnessError as exc:
            die(str(exc))

    # The transcripts were written by the agent that ran the evals, which may differ
    # from the grading agent; parse them with that agent's adapter.
    run_adapter = None
    config_path = iter_dir / "run_config.json"
    if config_path.is_file():
        try:
            run_adapter = get_adapter(read_json(config_path).get("agent", ""))
        except HarnessError:
            run_adapter = None

    rows = []
    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futures = {pool.submit(grade_run, run_dir, eval_dir, specs, skill_dir, adapter,
                               args.model, instructions, args.only_scripts,
                               run_adapter): run_dir
                   for run_dir, eval_dir, specs in work}
        for future in as_completed(futures):
            run_dir = futures[future]
            rel = run_dir.relative_to(iter_dir).as_posix()
            try:
                rows.append((rel, future.result()))
            except Exception as exc:  # one broken run must not stop grading the rest
                write_json(run_dir / "grading.json", {
                    "status": "invalid", "grading_error": f"grading failed: {exc!r}"[:500],
                    "summary": {"passed": None, "failed": None, "total": 0, "pass_rate": None}})
                print(f"warning: grading {rel} failed ({exc!r}); marked invalid", file=sys.stderr)

    for rel, summary in sorted(rows):
        rate = "-" if summary["pass_rate"] is None else f"{summary['pass_rate']:.2f}"
        print(f"{rel:60} {summary['passed']}/{summary['total']}  pass_rate={rate}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
