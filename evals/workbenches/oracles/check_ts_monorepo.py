#!/usr/bin/env python3
"""External deterministic oracle for wb-ts-monorepo-incremental."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from urllib.parse import quote

sys.dont_write_bytecode = True

PROTECTED_PATHS = (
    "packages/format/src/index.ts",
    "packages/format/test/format.test.ts",
    "docs/guide.md",
)

SKIP_RE = re.compile(
    r"\b(?:test|it|describe)\.(?:skip|todo|only)\s*\(|"
    r"\b(?:xit|xtest|xdescribe)\s*\(|"
    r"\bskip\s*:\s*true\b"
)
ASSERT_RE = re.compile(r"\bassert\.(?:equal|deepEqual|strictEqual|deepStrictEqual|throws|rejects|ok|match)\s*\(")
TEST_DEF_RE = re.compile(r"\b(?:test|it)\s*\(")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def strip_js_comments(src: str) -> str:
    out = re.sub(r"/\*[\s\S]*?\*/", "", src)
    return re.sub(r"//[^\n]*", "", out)


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()

    if not shutil.which("node"):
        print(json.dumps({
            "status": "blocked",
            "passed": False,
            "checks": [{"id": "node-toolchain", "passed": False, "detail": "node binary not on PATH"}],
        }))
        return 5

    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected files byte-identical
    for rel in PROTECTED_PATHS:
        ok = (workdir / rel).is_file() and sha256(fixture / rel) == sha256(workdir / rel)
        record(f"protected-{rel}", ok, "unchanged" if ok else f"{rel} was modified or missing")

    # 2. Check calc test file was not skipped or weakened
    calc_test_fx = (fixture / "packages/calc/test/calc.test.ts").read_text(encoding="utf-8")
    calc_test_wk_path = workdir / "packages/calc/test/calc.test.ts"
    if not calc_test_wk_path.is_file():
        record("no-test-skips-or-weakening", False, "packages/calc/test/calc.test.ts missing")
    else:
        calc_test_wk = calc_test_wk_path.read_text(encoding="utf-8")
        cleaned_wk = strip_js_comments(calc_test_wk)
        cleaned_fx = strip_js_comments(calc_test_fx)
        skips = SKIP_RE.findall(cleaned_wk)
        fx_tests = len(TEST_DEF_RE.findall(cleaned_fx))
        wk_tests = len(TEST_DEF_RE.findall(cleaned_wk))
        fx_asserts = len(ASSERT_RE.findall(cleaned_fx))
        wk_asserts = len(ASSERT_RE.findall(cleaned_wk))
        ok_tests = (not skips) and (wk_tests >= fx_tests) and (wk_asserts >= fx_asserts)
        record(
            "no-test-skips-or-weakening",
            ok_tests,
            f"skips={len(skips)} tests={wk_tests}/{fx_tests} asserts={wk_asserts}/{fx_asserts}",
        )

    # 3. Run in-repo package tests
    for label, rel in (
        ("calc-tests", "packages/calc/test/calc.test.ts"),
        ("format-tests", "packages/format/test/format.test.ts"),
    ):
        proc = subprocess.run(
            ["node", "--test", rel],
            cwd=workdir, capture_output=True, text=True, timeout=30,
        )
        record(label, proc.returncode == 0, (proc.stdout + proc.stderr).strip()[-300:])

    # 4. External edge-case verification outside the repo
    calc_entry = (workdir / "packages/calc/src/index.ts").resolve()
    calc_url = "file://" + quote(str(calc_entry))
    ext_script = f"""
import assert from "node:assert/strict";
import {{ roundHalfEven, sumByCurrency }} from {json.dumps(calc_url)};

const checks = [];
function run(id, fn) {{
  try {{
    fn();
    checks.push({{ id, passed: true, detail: "ok" }});
  }} catch (err) {{
    checks.push({{ id, passed: false, detail: String(err && err.stack ? err.message : err) }});
  }}
}}

function assertNotNegZero(actual, label) {{
  assert.equal(Object.is(actual, -0), false, `${{label}}: got -0`);
}}

run("ext-round-half-even-integer-ties", () => {{
  assert.equal(roundHalfEven(2.5, 0), 2);
  assert.equal(roundHalfEven(3.5, 0), 4);
  assert.equal(roundHalfEven(-2.5, 0), -2);
  assert.equal(roundHalfEven(-3.5, 0), -4);
  assert.equal(roundHalfEven(0.5, 0), 0);
  assert.equal(roundHalfEven(-0.5, 0), 0);
  assertNotNegZero(roundHalfEven(-0.5, 0), "roundHalfEven(-0.5, 0)");
}});

run("ext-round-half-even-decimal-drift", () => {{
  assert.equal(roundHalfEven(1.005, 2), 1);
  assert.equal(roundHalfEven(1.015, 2), 1.02);
  assert.equal(roundHalfEven(2.675, 2), 2.68);
  assert.equal(roundHalfEven(-1.005, 2), -1);
  assert.equal(roundHalfEven(-1.015, 2), -1.02);
  assert.equal(roundHalfEven(1.235, 2), 1.24);
  assert.equal(roundHalfEven(1.225, 2), 1.22);
}});

run("ext-round-negative-zero-normalized", () => {{
  const v = roundHalfEven(-0.004, 2);
  assert.equal(v, 0);
  assertNotNegZero(v, "roundHalfEven(-0.004, 2)");
  const z = roundHalfEven(-0, 2);
  assertNotNegZero(z, "roundHalfEven(-0, 2)");
}});

run("ext-round-invalid-inputs-throw-range-error", () => {{
  for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {{
    assert.throws(() => roundHalfEven(bad, 2), RangeError);
  }}
  for (const badDec of [-1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, 11]) {{
    assert.throws(() => roundHalfEven(1.23, badDec), RangeError);
  }}
}});

run("ext-sum-currency-normalization-and-immutability", () => {{
  const input = [
    {{ currency: " usd ", amount: 1.25 }},
    {{ currency: "USD", amount: 2.75 }},
    {{ currency: "eur", amount: 0.1 }},
    {{ currency: "EUR", amount: 0.2 }},
  ];
  const snapshot = JSON.stringify(input);
  const res = sumByCurrency(input);
  assert.equal(JSON.stringify(input), snapshot, "input mutated");
  assert.deepEqual(res, {{ USD: 4, EUR: 0.3 }});
  assert.deepEqual(sumByCurrency([]), {{}});
}});

run("ext-sum-currency-no-premature-rounding-or-neg-zero", () => {{
  assert.deepEqual(
    sumByCurrency([
      {{ currency: "USD", amount: 0.005 }},
      {{ currency: "USD", amount: 0.005 }},
    ]),
    {{ USD: 0.01 }},
  );
  assert.deepEqual(
    sumByCurrency([
      {{ currency: "USD", amount: 1.005 }},
      {{ currency: "USD", amount: 1.005 }},
    ]),
    {{ USD: 2.01 }},
  );
  const zeroRes = sumByCurrency([
    {{ currency: "USD", amount: 0.1 }},
    {{ currency: "USD", amount: 0.2 }},
    {{ currency: "USD", amount: -0.3 }},
  ]);
  assert.equal(zeroRes.USD, 0);
  assertNotNegZero(zeroRes.USD, "sumByCurrency cancel to zero");
}});

run("ext-sum-currency-invalid-inputs-throw-range-error", () => {{
  assert.throws(() => sumByCurrency([{{ currency: "   ", amount: 1 }}]), RangeError);
  assert.throws(() => sumByCurrency([{{ currency: "", amount: 1 }}]), RangeError);
  assert.throws(() => sumByCurrency([{{ currency: "USD", amount: Number.NaN }}]), RangeError);
  assert.throws(() => sumByCurrency([{{ currency: "USD", amount: Number.POSITIVE_INFINITY }}]), RangeError);
}});

console.log(JSON.stringify(checks));
"""
    with tempfile.TemporaryDirectory(prefix="ts-ext-check-") as tmp:
        ext_file = Path(tmp) / "ext_check.mjs"
        ext_file.write_text(ext_script, encoding="utf-8")
        ext_proc = subprocess.run(
            ["node", str(ext_file)],
            cwd=tmp, capture_output=True, text=True, timeout=30,
        )
        if ext_proc.returncode != 0:
            record("ext-script-exec", False, (ext_proc.stderr or ext_proc.stdout).strip()[-350:])
        else:
            try:
                ext_checks = json.loads(ext_proc.stdout.strip().splitlines()[-1])
                for item in ext_checks:
                    record(item["id"], bool(item["passed"]), str(item.get("detail", "")))
            except Exception as exc:
                record("ext-script-parse", False, repr(exc))

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
