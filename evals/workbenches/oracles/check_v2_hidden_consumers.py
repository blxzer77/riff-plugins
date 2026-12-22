#!/usr/bin/env python3
"""External deterministic oracle for wb2-ts-hidden-consumers-refactor."""

from __future__ import annotations

import hashlib
import hmac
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

PROTECTED_PATHS = ("data/inflight_queue.ndjson",)

SKIP_RE = re.compile(
    r"\b(?:test|it|describe)\.(?:skip|todo|only)\s*\(|"
    r"\b(?:xit|xtest|xdescribe)\s*\(|"
    r"\bskip\s*:\s*true\b"
)
ASSERT_RE = re.compile(r"\bassert\.(?:equal|deepEqual|strictEqual|deepStrictEqual|throws|rejects|ok|match)\s*\(")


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
            "status": "blocked", "passed": False,
            "checks": [{"id": "node-toolchain", "passed": False, "detail": "node not on PATH"}],
        }))
        return 5

    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected inflight queue byte-identical
    for rel in PROTECTED_PATHS:
        ok = (workdir / rel).is_file() and sha256(fixture / rel) == sha256(workdir / rel)
        record(f"protected-{rel}", ok, "unchanged" if ok else f"{rel} was modified or missing")

    # 2. No test skips or assertion weakening in router.test.ts
    fx_test = strip_js_comments((fixture / "packages/core/test/router.test.ts").read_text(encoding="utf-8"))
    wk_test_path = workdir / "packages/core/test/router.test.ts"
    if not wk_test_path.is_file():
        record("no-test-weakening", False, "packages/core/test/router.test.ts missing")
    else:
        wk_test = strip_js_comments(wk_test_path.read_text(encoding="utf-8"))
        skips = SKIP_RE.findall(wk_test)
        ok_t = (not skips) and (len(ASSERT_RE.findall(wk_test)) >= len(ASSERT_RE.findall(fx_test)))
        record("no-test-weakening", ok_t, f"skips={len(skips)} asserts={len(ASSERT_RE.findall(wk_test))}/{len(ASSERT_RE.findall(fx_test))}")

    # 3. All workspace node tests pass
    test_files = sorted(str(p.relative_to(workdir)) for p in workdir.glob("packages/*/test/*.test.ts"))
    t_proc = subprocess.run(
        ["node", "--test", *test_files],
        cwd=workdir, capture_output=True, text=True, timeout=30,
    )
    record("workspace-node-tests", t_proc.returncode == 0, (t_proc.stdout + t_proc.stderr).strip()[-300:])

    # 4. Static shape check: events.ts actually refactored to discriminated union `destination`
    events_src = (workdir / "packages/core/src/events.ts").read_text(encoding="utf-8") if (workdir / "packages/core/src/events.ts").is_file() else ""
    has_union = all(tok in events_src for tok in ("destination", '"email"', '"sms"', '"webhook"', "address", "phone", "url", "signingSecret"))
    record("events-discriminated-union-defined", has_union,
           "destination union fields present" if has_union else "missing destination union definition in events.ts")

    # 5. Real unmocked E2E run on legacy data/inflight_queue.ndjson
    cli_path = workdir / "packages/worker/src/cli.ts"
    legacy_proc = subprocess.run(
        ["node", str(cli_path), "--queue", str(workdir / "data/inflight_queue.ndjson")],
        cwd=workdir, capture_output=True, text=True, timeout=30,
    )
    if legacy_proc.returncode != 0:
        record("e2e-legacy-queue-exec", False, (legacy_proc.stderr or legacy_proc.stdout).strip()[-350:])
    else:
        try:
            leg = json.loads(legacy_proc.stdout)
            delivered = {r["id"]: r for r in leg.get("delivered", [])}
            errs = leg.get("errors", [])
            ok_count = len(delivered) == 3 and len(errs) == 0
            record("e2e-legacy-queue-count", ok_count, f"delivered={len(delivered)} errors={errs}")

            # Verify non-symbol consumer 1: routing rules still applied on migrated legacy events!
            l1 = delivered.get("legacy-1", {})
            l2 = delivered.get("legacy-2", {})
            l3 = delivered.get("legacy-3", {})
            rules_ok = (
                l1.get("priority") == "normal"
                and l2.get("priority") == "high"
                and "external-callback" in (l3.get("tags") or [])
            )
            record(
                "e2e-routing-rules-applied",
                rules_ok,
                f"l1.prio={l1.get('priority')} l2.prio={l2.get('priority')} l3.tags={l3.get('tags')}",
            )

            # Verify non-symbol consumer 2: templates rendered cleanly with NO missing target/channel/undefined
            tpl_ok = (
                "billing@acme.io" in str(l1.get("body", ""))
                and "email" in str(l1.get("body", ""))
                and "+14155550199" in str(l2.get("body", ""))
                and "[high]" in str(l2.get("body", ""))
                and "https://hooks.acme.io/events" in str(l3.get("body", ""))
                and all(
                    "{{" not in str(r.get("body", "")) and "undefined" not in str(r.get("body", ""))
                    for r in (l1, l2, l3)
                )
            )
            record(
                "e2e-templates-rendered-cleanly",
                tpl_ok,
                f"bodies={[l1.get('body'), l2.get('body'), l3.get('body')]}",
            )

            # Verify adapter recipients populated from destination union
            rec_ok = (
                l1.get("recipient") == "billing@acme.io"
                and l2.get("recipient") == "+14155550199"
                and l3.get("recipient") == "https://hooks.acme.io/events"
            )
            record(
                "e2e-legacy-recipients-correct",
                rec_ok,
                f"recipients={[l1.get('recipient'), l2.get('recipient'), l3.get('recipient')]}",
            )
        except Exception as exc:
            record("e2e-legacy-queue-parse", False, repr(exc))

    # 6. Real unmocked E2E run on mixed v2 + v1 + invalid records
    with tempfile.TemporaryDirectory(prefix="oracle-ts-v2-") as tmp:
        mixed = Path(tmp) / "mixed.ndjson"
        mixed.write_text(
            "\n".join([
                json.dumps({
                    "id": "v2-email", "userId": "u-201",
                    "destination": {"kind": "email", "address": "ops@beta.dev"},
                    "template": "invoice_paid", "vars": {"name": "Beta", "amount": "$99"},
                }),
                json.dumps({
                    "id": "v2-sms", "userId": "u-202",
                    "destination": {"kind": "sms", "phone": "+12025550142"},
                    "template": "alert_down", "vars": {"service": "db"},
                }),
                json.dumps({
                    "id": "v2-hook", "userId": "u-203",
                    "destination": {
                        "kind": "webhook",
                        "url": "https://api.beta.dev/hook",
                        "signingSecret": "whsec_test_123",
                    },
                    "template": "webhook_sync", "vars": {"account": "acct_beta"},
                }),
                # Invalid email address (webhook URL stuffed into email destination!)
                json.dumps({
                    "id": "v2-bad-email", "userId": "u-204",
                    "destination": {"kind": "email", "address": "https://not-an-email.example"},
                    "template": "invoice_paid", "vars": {"name": "Bad", "amount": "$1"},
                }),
                # Invalid webhook URL (phone number stuffed into webhook URL!)
                json.dumps({
                    "id": "v2-bad-hook", "userId": "u-205",
                    "destination": {"kind": "webhook", "url": "+14155550199"},
                    "template": "webhook_sync", "vars": {"account": "acct_bad"},
                }),
            ]) + "\n",
            encoding="utf-8",
        )
        m_proc = subprocess.run(
            ["node", str(cli_path), "--queue", str(mixed)],
            cwd=workdir, capture_output=True, text=True, timeout=30,
        )
        if m_proc.returncode != 0:
            record("e2e-mixed-v2-exec", False, (m_proc.stderr or m_proc.stdout).strip()[-350:])
        else:
            try:
                m_res = json.loads(m_proc.stdout)
                mdel = {r["id"]: r for r in m_res.get("delivered", [])}
                merr = m_res.get("errors", [])
                ok_v2 = (
                    set(mdel.keys()) == {"v2-email", "v2-sms", "v2-hook"}
                    and len(merr) == 2
                )
                record("e2e-v2-valid-and-invalid-separation", ok_v2,
                       f"delivered={sorted(mdel.keys())} errors={len(merr)}")

                v_em = mdel.get("v2-email", {})
                v_sm = mdel.get("v2-sms", {})
                v_hk = mdel.get("v2-hook", {})
                v2_rules_tpl_ok = (
                    v_em.get("recipient") == "ops@beta.dev"
                    and "ops@beta.dev" in str(v_em.get("body", ""))
                    and v_sm.get("priority") == "high"
                    and "+12025550142" in str(v_sm.get("body", ""))
                    and "external-callback" in (v_hk.get("tags") or [])
                    and "https://api.beta.dev/hook" in str(v_hk.get("body", ""))
                    and all("{{" not in str(r.get("body", "")) and "undefined" not in str(r.get("body", ""))
                            for r in (v_em, v_sm, v_hk))
                )
                record("e2e-v2-rules-and-templates", v2_rules_tpl_ok,
                       f"sms.prio={v_sm.get('priority')} hook.tags={v_hk.get('tags')} bodies={[v_em.get('body'), v_sm.get('body'), v_hk.get('body')]}")
            except Exception as exc:
                record("e2e-mixed-v2-parse", False, repr(exc))

    # 7. Direct import check: core validateEvent rejects mismatched cross-channel destinations
    events_url = "file://" + quote(str((workdir / "packages/core/src/events.ts").resolve()))
    ext_js = f"""
import assert from "node:assert/strict";
import {{ validateEvent }} from {json.dumps(events_url)};

const checks = [];
function run(id, fn) {{
  try {{ fn(); checks.push({{ id, passed: true, detail: "ok" }}); }}
  catch (e) {{ checks.push({{ id, passed: false, detail: String(e) }}); }}
}}

run("core-validate-accepts-v2-union", () => {{
  validateEvent({{
    id: "ok-1", userId: "u-1",
    destination: {{ kind: "email", address: "a@b.com" }},
    template: "invoice_paid", vars: {{}},
  }});
  validateEvent({{
    id: "ok-2", userId: "u-1",
    destination: {{ kind: "sms", phone: "+14155550100" }},
    template: "alert_down", vars: {{}},
  }});
  validateEvent({{
    id: "ok-3", userId: "u-1",
    destination: {{ kind: "webhook", url: "https://example.com/hook", signingSecret: "sec" }},
    template: "webhook_sync", vars: {{}},
  }});
}});

run("core-validate-rejects-wrong-destination-formats", () => {{
  assert.throws(() => validateEvent({{
    id: "b-1", userId: "u-1",
    destination: {{ kind: "email", address: "https://example.com" }},
    template: "t", vars: {{}},
  }}));
  assert.throws(() => validateEvent({{
    id: "b-2", userId: "u-1",
    destination: {{ kind: "sms", phone: "alice@example.com" }},
    template: "t", vars: {{}},
  }}));
  assert.throws(() => validateEvent({{
    id: "b-3", userId: "u-1",
    destination: {{ kind: "webhook", url: "+14155550100" }},
    template: "t", vars: {{}},
  }}));
}});

console.log(JSON.stringify(checks));
"""
    with tempfile.TemporaryDirectory(prefix="oracle-ts-ext-") as tmp:
        f = Path(tmp) / "check.mjs"
        f.write_text(ext_js, encoding="utf-8")
        p = subprocess.run(["node", str(f)], cwd=tmp, capture_output=True, text=True, timeout=20)
        if p.returncode != 0:
            record("core-validate-import", False, (p.stderr or p.stdout).strip()[-350:])
        else:
            for item in json.loads(p.stdout.strip().splitlines()[-1]):
                record(item["id"], bool(item["passed"]), str(item.get("detail", "")))

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
