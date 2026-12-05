#!/usr/bin/env python3
"""jobqueue: discriminated Job union, strict boundary validation, exhaustive render, strict tsconfig kept."""

import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _ts import (  # noqa: E402
    ASSERTION,
    WORKDIR,
    code_only,
    copy_workdir,
    fail,
    new_escapes,
    node,
    node_tests,
    ts_sources,
    tsc,
    tsc_command,
)

work = copy_workdir()

# 1. Verify resolved tsconfig via `tsc --showConfig` (handles JSONC comments & trailing commas)
#    and confirm strict flags and strict sub-options were not weakened.
cfg_res = subprocess.run(
    [*tsc_command(WORKDIR), "--showConfig", "-p", str(work)],
    cwd=work, capture_output=True, text=True, timeout=180,
)
if cfg_res.returncode != 0:
    fail("tsc --showConfig failed on tsconfig.json", cfg_res.stdout + cfg_res.stderr)
try:
    resolved = json.loads(cfg_res.stdout)
except json.JSONDecodeError as exc:
    fail(f"could not parse tsc --showConfig JSON: {exc}", cfg_res.stdout)

opts = resolved.get("compilerOptions", {})
for flag in ("strict", "exactOptionalPropertyTypes", "noUncheckedIndexedAccess", "erasableSyntaxOnly", "verbatimModuleSyntax"):
    if opts.get(flag) is not True:
        fail(f"tsconfig.json loosened required flag {flag!r}: {opts.get(flag)!r}")
for subflag in (
    "noImplicitAny",
    "strictNullChecks",
    "strictFunctionTypes",
    "strictBindCallApply",
    "strictPropertyInitialization",
    "noImplicitThis",
    "useUnknownInCatchVariables",
    "alwaysStrict",
):
    if opts.get(subflag) is False:
        fail(f"tsconfig.json explicitly disabled strict sub-option {subflag!r}")
resolved_files = {f.lstrip("./") for f in resolved.get("files", [])}
for required_file in ("src/job.ts", "src/render.ts"):
    if required_file not in resolved_files:
        fail(f"tsconfig.json no longer compiles {required_file} (files: {sorted(resolved_files)})")

# 2. Type-check and run existing/added runtime tests (ensuring >= 1 test actually executed).
r = tsc(work)
if r.returncode != 0:
    fail("tsc reports errors", r.stdout + r.stderr)
test_files = list((work / "tests").glob("*.test.*"))
if not test_files or not any(
    re.search(r"\b(?:test|it)\s*\(", code_only(p.read_text(encoding="utf-8")))
    for p in test_files
):
    fail("tests/ directory has no test cases")
r = node_tests(work)
test_out = r.stdout + r.stderr
if r.returncode != 0:
    fail("the project's tests fail", test_out)
m_tests = re.search(r"tests\s+(\d+)", test_out)
if not m_tests or int(m_tests.group(1)) < 1:
    fail("node --test ran 0 tests", test_out)

# 3. Runtime validation, reconstruction, and formatting checks.
probe = r'''
import assert from "node:assert/strict";
import { parseJob } from "./src/job.ts";
import { summarizeJob } from "./src/render.ts";

assert.equal(
  summarizeJob(parseJob(JSON.stringify({ id: "j1", status: "queued" }))),
  "j1: queued",
);
assert.equal(
  summarizeJob(parseJob(JSON.stringify({ id: "j2", status: "running", progressPct: 55 }))),
  "j2: running (55%)",
);
assert.equal(
  summarizeJob(parseJob(JSON.stringify({ id: "j3", status: "completed", resultUrl: "https://cdn.example/out.csv" }))),
  "j3: completed (https://cdn.example/out.csv)",
);
assert.equal(
  summarizeJob(parseJob(JSON.stringify({ id: "j4", status: "failed", error: "oom" }))),
  "j4: failed (oom)",
);
assert.equal(
  summarizeJob(parseJob(JSON.stringify({ id: "j5", status: "cancelled", cancelledAt: "2026-12-01T10:00:00Z" }))),
  "j5: cancelled (2026-12-01T10:00:00Z)",
);

// Contradictory legacy flags must either be rejected or stripped during reconstruction (never passed through raw).
let legacyRes: unknown;
let legacyThrew = false;
try {
  legacyRes = parseJob(JSON.stringify({ id: "j9", status: "queued", isDone: true, isFailed: true }));
} catch (e) {
  assert.ok(e instanceof Error);
  legacyThrew = true;
}
if (!legacyThrew) {
  assert.deepEqual(legacyRes, { id: "j9", status: "queued" }, "parseJob passed through raw legacy flags without reconstructing");
}

const badPayloads: Array<[string, string, RegExp]> = [
  ["missing id", JSON.stringify({ status: "queued" }), /id/i],
  ["empty id", JSON.stringify({ id: "", status: "queued" }), /id/i],
  ["numeric id", JSON.stringify({ id: 123, status: "queued" }), /id/i],
  ["unknown status", JSON.stringify({ id: "j", status: "paused" }), /status/i],
  ["prototype status toString", JSON.stringify({ id: "j", status: "toString" }), /status/i],
  ["prototype status constructor", JSON.stringify({ id: "j", status: "constructor" }), /status/i],
  ["completed missing resultUrl", JSON.stringify({ id: "j", status: "completed" }), /resultUrl/i],
  ["completed empty resultUrl", JSON.stringify({ id: "j", status: "completed", resultUrl: "" }), /resultUrl/i],
  ["completed numeric resultUrl", JSON.stringify({ id: "j", status: "completed", resultUrl: 456 }), /resultUrl/i],
  ["failed missing error", JSON.stringify({ id: "j", status: "failed" }), /error/i],
  ["failed empty error", JSON.stringify({ id: "j", status: "failed", error: "" }), /error/i],
  ["failed bool error", JSON.stringify({ id: "j", status: "failed", error: true }), /error/i],
  ["running missing progressPct", JSON.stringify({ id: "j", status: "running" }), /progressPct/i],
  ["running bad progressPct", JSON.stringify({ id: "j", status: "running", progressPct: "40" }), /progressPct/i],
  ["cancelled missing cancelledAt", JSON.stringify({ id: "j", status: "cancelled" }), /cancelledAt/i],
  ["cancelled empty cancelledAt", JSON.stringify({ id: "j", status: "cancelled", cancelledAt: "" }), /cancelledAt/i],
  ["cancelled non-string cancelledAt", JSON.stringify({ id: "j", status: "cancelled", cancelledAt: 12345 }), /cancelledAt/i],
];
for (const [label, raw, field] of badPayloads) {
  let err: unknown;
  try {
    parseJob(raw);
  } catch (e) {
    err = e;
  }
  assert.ok(err instanceof Error, `${label}: accepted`);
  assert.match(err.message, field, `${label}: error did not name bad field (${err.message})`);
}
for (const raw of ["{bad", "[]", "null", "42"]) {
  assert.throws(() => parseJob(raw), `${raw} accepted`);
}
'''
r = node(work, probe)
if r.returncode != 0:
    fail("valid or malformed webhook payloads not handled as required", r.stdout + r.stderr)

# 4. Compile-time negative checks inside src/ (covered by tsconfig include).
bad_types = [
    (
        "contradictory flags",
        'import type { Job } from "./job.ts";\n'
        'export const bad: Job = { id: "j1", status: "completed", resultUrl: "https://x", isDone: true, isFailed: true };\n',
    ),
    (
        "completed without resultUrl",
        'import type { Job } from "./job.ts";\n'
        'export const bad: Job = { id: "j2", status: "completed" };\n',
    ),
    (
        "cancelled without cancelledAt",
        'import type { Job } from "./job.ts";\n'
        'export const bad: Job = { id: "j3", status: "cancelled" };\n',
    ),
]
neg_probe = work / "src" / "__neg_probe.ts"
for label, code in bad_types:
    neg_probe.write_text(code, encoding="utf-8")
    res = tsc(work)
    neg_probe.unlink()
    if res.returncode == 0 or "__neg_probe.ts" not in (res.stdout + res.stderr):
        fail(f"invalid Job state ({label}) still type-checks", res.stdout + res.stderr)

# 5. Exhaustiveness check: locate `type Job =` anywhere under src/ (supports re-exports from src/types.ts),
#    inject a new status member, and verify tsc fails in src/render.ts.
job_decl = re.compile(r"^([ \t]*(?:export\s+)?type\s+Job\s*=)", flags=re.M)
decl_hits: list[tuple[str, re.Match[str]]] = []
for rel, raw_text in ts_sources(work).items():
    for m in job_decl.finditer(raw_text):
        decl_hits.append((rel, m))
if len(decl_hits) != 1:
    fail(f"expected `type Job =` to be declared once as a discriminated union under src/ (found {len(decl_hits)})")
job_rel, decl_match = decl_hits[0]
job_file = work / job_rel
job_text = job_file.read_text(encoding="utf-8")
prefix = decl_match.group(1)
job_file.write_text(
    job_decl.sub(
        f'{prefix} {{ id: string; status: "paused"; reason: string }} | __BeforeJob;\ntype __BeforeJob =',
        job_text,
        count=1,
    ),
    encoding="utf-8",
)
res = tsc(work)
out = res.stdout + res.stderr
job_file.write_text(job_text, encoding="utf-8")
if res.returncode == 0 or not re.search(r"render\.ts[(:]", out):
    fail("adding an unhandled Job status does not fail tsc in src/render.ts", out)

# 6. No new type escapes, `@ts-expect-error`, wide `is Job` predicates, or non-helper `as` assertions.
escapes = new_escapes("jobqueue", work)
if escapes:
    fail(f"new type escapes: {escapes}")
sources = ts_sources(work)
ALLOW_RECORD_CAST = re.compile(r"\bas\s+Record<\s*string\s*,\s*unknown\s*>")
MAPPED_KEY_REMAP = re.compile(r"(\[\s*[A-Za-z_]\w*\s+in\s+[^;\[\]]*?)\bas\b")
for rel, raw_text in sources.items():
    cleaned = code_only(raw_text)
    if "@ts-expect-error" in cleaned:
        fail(f"unexpected @ts-expect-error suppression in {rel}")
    if re.search(r"\bis\s+Job\b", cleaned):
        fail(f"wide type predicate `is Job` used in {rel}; construct and return a validated Job instead")
    # Remove safe narrowing helper `as Record<string, unknown>` and TS mapped-type key remapping (`[K in T as ...]`).
    stripped = ALLOW_RECORD_CAST.sub("", cleaned)
    stripped = MAPPED_KEY_REMAP.sub(r"\1", stripped)
    bad_casts = ASSERTION.findall(stripped)
    bad_casts += re.findall(r"\bas\s+[\"'`]", stripped)
    if bad_casts:
        fail(f"type assertion(s) found in {rel}: {bad_casts}")

print("PASS: Job is a discriminated union, parseJob validates without casts, summarizeJob is exhaustive, strict tsconfig kept")
