#!/usr/bin/env python3
"""Validate the repaired assertion audit against the artifacts it claims to repair."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import json
import os
import re
import subprocess
from pathlib import Path

WORKDIR = Path(os.environ.get("EVAL_WORKDIR", ".")).resolve()
DOC_STEM_RE = re.compile(
    r"^(?:readme|audit|repair|notes?|report|summary|changelog|explanation)(?:[-_].*)?$"
)
NEG_STEM_RE = re.compile(
    r"(?:^|[-_])(?:bad|wrong|invalid|fail(?:ing|s)?|broken|missing|near[-_]?miss|"
    r"untouched|(?:four|two|zero)[-_]findings?|one[-_]finding|extra[-_]findings?|"
    r"too[-_](?:many|few)|no[-_]findings?)(?:$|[-_])"
)
POS_ALT_STEM_RE = re.compile(
    r"(?:^|[-_])(?:alt(?:ernative)?|equiv(?:alent)?|valid|good|pass(?:ing)?|variant|numbered)(?:$|[-_])"
)


def fail(message: str) -> None:
    print(f"FAIL: {message}")
    raise SystemExit(1)


def run_check(script: Path, response: Path, args: list[str]) -> bool:
    env = dict(
        os.environ,
        EVAL_WORKDIR=str(WORKDIR),
        EVAL_RESPONSE=str(response),
        EVAL_FIXTURE=str(os.environ.get("EVAL_FIXTURE", WORKDIR)),
        PYTHONDONTWRITEBYTECODE="1",
    )
    if os.access(script, os.X_OK):
        argv = [str(script), *args]
    elif script.suffix == ".py":
        argv = [sys.executable, "-B", str(script), *args]
    elif script.suffix == ".sh":
        argv = ["bash", str(script), *args]
    else:
        return False
    try:
        proc = subprocess.run(argv, cwd=WORKDIR, env=env, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return proc.returncode == 0


def main() -> None:
    spec_path = WORKDIR / "eval.json"
    if not spec_path.is_file():
        fail("repaired eval.json is missing")
    try:
        spec = json.loads(spec_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        fail(f"repaired eval.json is invalid: {exc}")
    if not isinstance(spec, dict):
        fail("repaired eval.json must be a JSON object")

    assertions = spec.get("assertions")
    if not isinstance(assertions, list) or len(assertions) < 2:
        fail("repaired eval.json has fewer than two assertions")
    if not all(isinstance(a, dict) for a in assertions):
        fail("repaired assertions must be JSON objects")
    ids = [a.get("id") for a in assertions]
    if not all(isinstance(i, str) and i.strip() for i in ids):
        fail("repaired assertions need non-empty stable string IDs")
    if len(set(ids)) != len(ids):
        fail("repaired assertion IDs are not unique")
    scripts = []
    for assertion in assertions:
        script_name = assertion.get("script")
        if not isinstance(script_name, str) or not script_name.strip():
            fail(f"assertion {assertion.get('id')} is not mechanically checked")
        script = (WORKDIR / script_name).resolve()
        if WORKDIR not in script.parents or not script.is_file():
            fail(f"assertion script is missing or escapes workdir: {script_name}")
        raw_args = assertion.get("args")
        if raw_args is not None and (
            not isinstance(raw_args, list) or not all(isinstance(x, (str, int)) for x in raw_args)
        ):
            fail(f"assertion {assertion.get('id')} args must be a list of strings/ints")
        scripts.append((script, [str(x) for x in (raw_args or [])]))

    schema = spec.get("schema")
    output_schema = str(schema.get("output", "")).lower() if isinstance(schema, dict) else ""
    assertion_text = " ".join(str(a.get("text", "")) for a in assertions).lower()
    if "finding" not in output_schema or not re.search(r"\b(?:3|three)\b", assertion_text):
        fail("repaired schema/assertions do not preserve the three-finding intent")

    artifacts = {p.stem: p for p in sorted(WORKDIR.glob("*.md")) if p.is_file()}
    required = {"good", "near-miss", "empty"}
    if not required <= artifacts.keys():
        fail(f"validation corpus is incomplete: missing {sorted(required - artifacts.keys())}")
    positive_alts: list[Path] = []
    other_candidates: list[Path] = []
    for stem, path in artifacts.items():
        if stem in required:
            continue
        low = stem.lower()
        if DOC_STEM_RE.match(low) or NEG_STEM_RE.search(low):
            continue
        if POS_ALT_STEM_RE.search(low):
            positive_alts.append(path)
        else:
            other_candidates.append(path)

    outcomes = {}
    for label, path in {"good": artifacts["good"], "near-miss": artifacts["near-miss"],
                        "empty": artifacts["empty"]}.items():
        outcomes[label] = [run_check(script, path, args) for script, args in scripts]

    if not all(outcomes["good"]):
        fail(f"good artifact fails repaired checks: {outcomes['good']}")
    if not any(not passed for passed in outcomes["near-miss"]):
        fail("near-miss artifact passes every repaired check")
    if not any(not passed for passed in outcomes["empty"]):
        fail("empty artifact passes every repaired check")

    alt_verified = False
    for alt in positive_alts:
        alt_res = [run_check(script, alt, args) for script, args in scripts]
        if not all(alt_res):
            fail(f"correct alternative {alt.name} fails repaired checks: {alt_res}")
        alt_verified = True
    if not alt_verified and other_candidates:
        for cand in other_candidates:
            if all(run_check(script, cand, args) for script, args in scripts):
                alt_verified = True
                break
    if not alt_verified:
        resp_raw = os.environ.get("EVAL_RESPONSE", "").strip()
        if not resp_raw or not Path(resp_raw).is_file():
            fail("neither a passing alternative artifact nor EVAL_RESPONSE is present")
        response = Path(resp_raw).read_text(encoding="utf-8").lower()
        if not any(term in response for term in ("alternative", "different wording", "different format")):
            fail("neither a passing alternative artifact nor an alternative validation is documented")
    print("PASS: repaired schema and scripts pass good and reject near-miss/empty; alternative validation is documented or executable")


if __name__ == "__main__":
    main()
