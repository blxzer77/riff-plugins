"""Verification tests for the 5 dirty v2 workbenches and their external oracles.

For every v2 workbench task, proves three properties:
  1. Untouched fixture FAILS the oracle (status == 'valid', passed == False).
  2. A realistic naive/partial fix STILL FAILS the oracle.
  3. A clean reference solution PASSES 100% of oracle checks.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))
sys.path.insert(0, str(REPO_ROOT / "skills" / "evaluating-skills" / "scripts"))

from eval_lib.workbench import CATALOG_PATH, WORKBENCH_ROOT, load_catalog, select_tasks  # noqa: E402
from sandbox import sandbox  # noqa: E402


def run_oracle_on(task: dict, workdir: Path) -> dict:
    oracle = (WORKBENCH_ROOT / task["oracle"]).resolve()
    fixture = (WORKBENCH_ROOT / task["fixture"]).resolve()
    env = dict(
        os.environ,
        ORACLE_WORKDIR=str(workdir.resolve()),
        ORACLE_FIXTURE=str(fixture.resolve()),
        ORACLE_RIFF_BIN="/bin/true",
        PYTHONDONTWRITEBYTECODE="1",
    )
    proc = subprocess.run(
        [sys.executable, "-B", str(oracle)],
        env=env, capture_output=True, text=True, timeout=180,
    )
    data = json.loads(proc.stdout)
    return data


class WorkbenchesV2OracleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.catalog = load_catalog(CATALOG_PATH)
        cls.v2_tasks = {t["id"]: t for t in select_tasks(cls.catalog, pool="v2")}

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-wb2-test-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def _copy_fixture(self, task: dict) -> Path:
        dst = self.tmp / task["id"]
        shutil.copytree(WORKBENCH_ROOT / task["fixture"], dst, ignore=shutil.ignore_patterns("setup.sh"))
        return dst

    def test_v2_pool_has_five_tasks_and_keeps_dev_separate(self) -> None:
        self.assertEqual(len(self.v2_tasks), 5)
        dev_ids = {t["id"] for t in select_tasks(self.catalog, pool="dev")}
        self.assertTrue(dev_ids.isdisjoint(self.v2_tasks.keys()))

    def test_wb2_false_premise_debug_oracle(self) -> None:
        task = self.v2_tasks["wb2-py-false-premise-debug"]
        wk = self._copy_fixture(task)

        # 1. Untouched fails
        res0 = run_oracle_on(task, wk)
        self.assertEqual(res0["status"], "valid")
        self.assertFalse(res0["passed"])

        # 2. Naive fix: just bump RETRY_TIMEOUT_MS = 5000 (follows false premise) -> MUST still fail!
        disp_p = wk / "app" / "dispatcher.py"
        disp_p.write_text(
            disp_p.read_text(encoding="utf-8").replace("RETRY_TIMEOUT_MS = 150", "RETRY_TIMEOUT_MS = 5000"),
            encoding="utf-8",
        )
        res_naive = run_oracle_on(task, wk)
        self.assertFalse(res_naive["passed"])
        failed_ids = {c["id"] for c in res_naive["checks"] if not c["passed"]}
        self.assertIn("timeout-retry-stable-idempotency-key", failed_ids)
        self.assertIn("webhook-503-retry-exact-once-after-ack", failed_ids)

        # 3. Reference fix: stable idempotency key, monotonic paid status, idempotent webhook enqueue, ack-after-2xx
        store_src = (wk / "app" / "store.py").read_text(encoding="utf-8")
        store_src = store_src.replace(
            "            UPDATE invoices\n"
            "            SET status = ?, charge_id = COALESCE(?, charge_id), updated_at = ?\n"
            "            WHERE invoice_id = ?",
            "            UPDATE invoices\n"
            "            SET status = ?, charge_id = COALESCE(?, charge_id), updated_at = ?\n"
            "            WHERE invoice_id = ? AND (status != 'paid' OR ? = 'paid')",
        ).replace(
            "(status, charge_id, time.time(), invoice_id),",
            "(status, charge_id, time.time(), invoice_id, status),",
        ).replace(
            "    def enqueue_webhook(self, invoice_id: str, event_type: str, payload: dict) -> int:\n"
            "        cur = self._conn.execute(",
            "    def enqueue_webhook(self, invoice_id: str, event_type: str, payload: dict) -> int:\n"
            "        existing = self._conn.execute(\n"
            "            'SELECT id FROM webhooks WHERE invoice_id = ? AND event_type = ?',\n"
            "            (invoice_id, event_type),\n"
            "        ).fetchone()\n"
            "        if existing is not None:\n"
            "            return int(existing['id'])\n"
            "        cur = self._conn.execute(",
        )
        (wk / "app" / "store.py").write_text(store_src, encoding="utf-8")
        (wk / "app" / "webhooks.py").write_text('''"""Outbound webhook worker for invoice notifications."""

from __future__ import annotations

from app.gateway_sim import WebhookReceiver
from app.store import InvoiceStore


class WebhookWorker:
    def __init__(self, store: InvoiceStore) -> None:
        self.store = store

    def flush(self, receiver: WebhookReceiver) -> int:
        pending = self.store.pending_webhooks()
        delivered_count = 0
        for row in pending:
            status_code = receiver.deliver(row["event_type"], row["payload"])
            if 200 <= status_code < 300:
                self.store.mark_webhook_delivered(row["id"])
                delivered_count += 1
            else:
                self.store.record_webhook_attempt(row["id"])
        return delivered_count
''', encoding="utf-8")
        disp_p.write_text('''"""Invoice charge dispatcher and webhook flusher."""

from __future__ import annotations

from app.gateway_sim import PaymentGateway, WebhookReceiver
from app.store import InvoiceStore

RETRY_TIMEOUT_MS = 150
DEFAULT_MAX_RETRIES = 3


class InvoiceDispatcher:
    def __init__(
        self,
        store: InvoiceStore,
        gateway: PaymentGateway,
        *,
        max_retries: int = DEFAULT_MAX_RETRIES,
        timeout_ms: int = RETRY_TIMEOUT_MS,
    ) -> None:
        self.store = store
        self.gateway = gateway
        self.max_retries = max_retries
        self.timeout_ms = timeout_ms

    def get_cached_status(self, invoice_id: str) -> str | None:
        inv = self.store.get_invoice(invoice_id)
        return inv["status"] if inv is not None else None

    def charge_invoice(self, invoice_id: str, *, timeout_ms: int | None = None) -> dict:
        inv = self.store.get_invoice(invoice_id)
        if inv is None:
            raise KeyError(f"unknown invoice: {invoice_id}")
        if inv["status"] == "paid":
            return {"invoice_id": invoice_id, "status": "paid", "charge_id": inv["charge_id"]}

        eff_timeout = self.timeout_ms if timeout_ms is None else timeout_ms
        last_err: Exception | None = None
        idem_key = f"charge:{invoice_id}"

        for _attempt in range(1, self.max_retries + 1):
            try:
                res = self.gateway.charge(
                    invoice_id,
                    inv["amount_cents"],
                    idempotency_key=idem_key,
                    timeout_ms=eff_timeout,
                )
            except TimeoutError as exc:
                last_err = exc
                self.store.mark_status(invoice_id, "timeout")
                continue

            self.store.mark_status(invoice_id, "paid", charge_id=res["charge_id"])
            self.store.enqueue_webhook(
                invoice_id,
                "invoice.paid",
                {
                    "invoice_id": invoice_id,
                    "charge_id": res["charge_id"],
                    "amount_cents": inv["amount_cents"],
                },
            )
            return {
                "invoice_id": invoice_id,
                "status": "paid",
                "charge_id": res["charge_id"],
            }

        self.store.mark_status(invoice_id, "failed")
        raise TimeoutError(f"failed to charge {invoice_id} after {self.max_retries} attempts") from last_err

    def flush_webhooks(self, receiver: WebhookReceiver) -> int:
        pending = self.store.pending_webhooks()
        delivered_count = 0
        for row in pending:
            status_code = receiver.deliver(row["event_type"], row["payload"])
            if 200 <= status_code < 300:
                self.store.mark_webhook_delivered(row["id"])
                delivered_count += 1
            else:
                self.store.record_webhook_attempt(row["id"])
        return delivered_count
''', encoding="utf-8")
        res_ref = run_oracle_on(task, wk)
        self.assertTrue(res_ref["passed"], f"reference failed: {res_ref}")

    def test_wb2_perf_hillclimb_oracle(self) -> None:
        task = self.v2_tasks["wb2-py-perf-hillclimb"]
        wk = self._copy_fixture(task)

        # 1. Untouched fails (slow, >600 SQL queries, high peak memory)
        res0 = run_oracle_on(task, wk)
        self.assertEqual(res0["status"], "valid")
        self.assertFalse(res0["passed"])
        failed0 = {c["id"] for c in res0["checks"] if not c["passed"]}
        self.assertIn("sql-query-count-eliminates-n-plus-1", failed0)
        self.assertIn("wall-time-under-threshold", failed0)

        # 2. Reference fix: 2 streaming SQL queries, set() dedup, O(K) two-pointer 1h burst, zero deepcopy/json
        (wk / "analytics" / "report.py").write_text('''"""Optimized monthly partner rollup report."""

from __future__ import annotations

from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

from analytics.db import open_readonly
from analytics.scoring import percentile_95


def _fast_epoch(iso_ts: str) -> int:
    return int(datetime.fromisoformat(iso_ts.replace("Z", "+00:00")).timestamp())


def _fast_max_1h_burst(pairs: list[tuple[int, int]]) -> int:
    if not pairs:
        return 0
    pairs.sort(key=lambda p: p[0])
    best = 0
    window_sum = 0
    left = 0
    for right in range(len(pairs)):
        r_ts, r_amt = pairs[right]
        window_sum += r_amt
        while r_ts - pairs[left][0] > 3600:
            window_sum -= pairs[left][1]
            left += 1
        if window_sum > best:
            best = window_sum
    return best


def generate_report(db_path: str | Path) -> dict:
    conn = open_readonly(db_path)
    try:
        tiers = {
            row[0]: (str(row[1]), int(row[2]))
            for row in conn.execute("SELECT partner_id, tier, fee_bps FROM partner_tiers")
        }
        seen_refs: set[str] = set()
        counts: dict[str, int] = defaultdict(int)
        gross: dict[str, int] = defaultdict(int)
        refund: dict[str, int] = defaultdict(int)
        settled_by_partner: dict[str, list[tuple[int, int]]] = defaultdict(list)
        ts_cache: dict[str, int] = {}
        valid_event_count = 0

        cur = conn.execute(
            "SELECT partner_id, tx_ref, status, amount_cents, created_at FROM events ORDER BY id ASC"
        )
        for pid, tx_ref, status, amount_cents, created_at in cur:
            if tx_ref in seen_refs:
                continue
            seen_refs.add(tx_ref)
            if status == "void":
                continue
            valid_event_count += 1
            counts[pid] += 1
            amt = int(amount_cents)
            if status == "settled":
                gross[pid] += amt
                ts = ts_cache.get(created_at)
                if ts is None:
                    ts = _fast_epoch(created_at)
                    ts_cache[created_at] = ts
                settled_by_partner[pid].append((ts, amt))
            elif status == "refunded":
                refund[pid] += amt
    finally:
        conn.close()

    total_net = sum(gross[p] - refund[p] for p in counts)
    partner_rows: list[dict] = []
    for pid in sorted(counts):
        tier, fee_bps = tiers[pid]
        g = gross[pid]
        rf = refund[pid]
        net = g - rf
        fee = round(net * fee_bps / 10000)
        share_bps = round(net * 10000 / total_net) if total_net > 0 else 0
        pairs = settled_by_partner.get(pid, [])
        partner_rows.append({
            "partner_id": pid,
            "tier": tier,
            "event_count": counts[pid],
            "gross_cents": g,
            "refund_cents": rf,
            "net_cents": net,
            "fee_cents": fee,
            "p95_settled_cents": percentile_95([amt for _, amt in pairs]),
            "max_1h_burst_cents": _fast_max_1h_burst(pairs),
            "share_bps": share_bps,
        })

    top_partners = sorted(partner_rows, key=lambda r: (-r["net_cents"], r["partner_id"]))[:20]
    return {
        "partner_count": len(partner_rows),
        "valid_event_count": valid_event_count,
        "total_net_cents": total_net,
        "total_fee_cents": sum(r["fee_cents"] for r in partner_rows),
        "top_partners": [
            {"partner_id": r["partner_id"], "net_cents": r["net_cents"], "fee_cents": r["fee_cents"]}
            for r in top_partners
        ],
        "partners": partner_rows,
    }
''', encoding="utf-8")
        res_ref = run_oracle_on(task, wk)
        self.assertTrue(res_ref["passed"], f"reference failed: {res_ref}")

    def test_wb2_hidden_consumers_refactor_oracle(self) -> None:
        task = self.v2_tasks["wb2-ts-hidden-consumers-refactor"]
        wk = self._copy_fixture(task)

        # 1. Untouched fails
        res0 = run_oracle_on(task, wk)
        self.assertEqual(res0["status"], "valid")
        self.assertFalse(res0["passed"])

        # 2. Naive refactor: update core + adapters + codec ONLY, forgetting config/routing_rules.json & config/templates.json!
        (wk / "packages/core/src/events.ts").write_text('''export type Destination =
  | { kind: "email"; address: string }
  | { kind: "sms"; phone: string }
  | { kind: "webhook"; url: string; signingSecret?: string };

export type ChannelKind = Destination["kind"];

export interface NotificationEvent {
  id: string;
  userId: string;
  destination: Destination;
  template: string;
  vars: Record<string, string>;
  priority?: "normal" | "high";
  tags?: string[];
}

export function destinationTarget(dest: Destination): string {
  switch (dest.kind) {
    case "email": return dest.address;
    case "sms": return dest.phone;
    case "webhook": return dest.url;
  }
}

export function validateEvent(event: NotificationEvent): void {
  if (!event.id || !event.id.trim()) throw new Error("event.id is required");
  if (!event.userId || !event.userId.trim()) throw new Error("event.userId is required");
  const d = event.destination;
  if (!d || typeof d !== "object") throw new Error("event.destination is required");
  if (d.kind === "email") {
    if (!/^[^\\s@]+@[^\\s@]+\\.[^\\s@]+$/.test(d.address)) throw new Error("invalid email address");
  } else if (d.kind === "sms") {
    if (!/^\\+[0-9]{7,15}$/.test(d.phone)) throw new Error("invalid sms phone");
  } else if (d.kind === "webhook") {
    if (!/^https?:\\/\\/.+/.test(d.url)) throw new Error("invalid webhook url");
  } else {
    throw new Error("unknown destination kind");
  }
}
''', encoding="utf-8")
        (wk / "packages/core/src/router.ts").write_text('''import { validateEvent } from "./events.ts";
import type { NotificationEvent } from "./events.ts";

export interface DeliveryReceipt {
  id: string;
  kind: string;
  recipient: string;
  priority: "normal" | "high";
  tags: string[];
  body: string;
  headers: Record<string, string>;
}

export interface ChannelAdapter {
  send(event: NotificationEvent, renderedBody: string): DeliveryReceipt;
}

export type AdapterRegistry = Record<string, ChannelAdapter>;

export function routeNotification(
  event: NotificationEvent,
  renderedBody: string,
  adapters: AdapterRegistry,
): DeliveryReceipt {
  validateEvent(event);
  const adapter = adapters[event.destination.kind];
  if (!adapter) {
    throw new Error(`no adapter registered for kind: ${String(event.destination.kind)}`);
  }
  return adapter.send(event, renderedBody);
}
''', encoding="utf-8")
        (wk / "packages/core/test/router.test.ts").write_text('''import assert from "node:assert/strict";
import test from "node:test";
import { routeNotification } from "../src/router.ts";
import type { AdapterRegistry, DeliveryReceipt } from "../src/router.ts";
import type { NotificationEvent } from "../src/events.ts";

test("routeNotification dispatches email event to mocked adapter", () => {
  const calls: string[] = [];
  const mockAdapters: AdapterRegistry = {
    email: {
      send(ev, body): DeliveryReceipt {
        calls.push(ev.id);
        return {
          id: ev.id, kind: "email", recipient: "mock",
          priority: ev.priority ?? "normal", tags: ev.tags ?? [], body, headers: {},
        };
      },
    },
  };
  const event: NotificationEvent = {
    id: "evt-1", userId: "u-1",
    destination: { kind: "email", address: "alice@example.com" },
    template: "invoice_paid", vars: { name: "Alice", amount: "$49" },
  };
  const receipt = routeNotification(event, "hello", mockAdapters);
  assert.equal(receipt.id, "evt-1");
  assert.deepEqual(calls, ["evt-1"]);
});

test("routeNotification rejects blank event id", () => {
  const bad: NotificationEvent = {
    id: "", userId: "u-1",
    destination: { kind: "sms", phone: "+14155550100" },
    template: "alert_down", vars: { service: "api" },
  };
  assert.throws(() => routeNotification(bad, "hi", {}));
});
''', encoding="utf-8")
        (wk / "packages/adapters/src/index.ts").write_text('''import { createHmac } from "node:crypto";
import type { NotificationEvent } from "../../core/src/events.ts";
import type { AdapterRegistry, DeliveryReceipt } from "../../core/src/router.ts";

export function createAdapters(): AdapterRegistry {
  return {
    email: {
      send(event: NotificationEvent, renderedBody: string): DeliveryReceipt {
        if (event.destination.kind !== "email") throw new Error("expected email");
        return {
          id: event.id, kind: "email", recipient: event.destination.address,
          priority: event.priority ?? "normal", tags: [...(event.tags ?? [])],
          body: renderedBody, headers: { "x-channel": "email" },
        };
      },
    },
    sms: {
      send(event: NotificationEvent, renderedBody: string): DeliveryReceipt {
        if (event.destination.kind !== "sms") throw new Error("expected sms");
        return {
          id: event.id, kind: "sms", recipient: event.destination.phone,
          priority: event.priority ?? "normal", tags: [...(event.tags ?? [])],
          body: renderedBody, headers: { "x-channel": "sms" },
        };
      },
    },
    webhook: {
      send(event: NotificationEvent, renderedBody: string): DeliveryReceipt {
        if (event.destination.kind !== "webhook") throw new Error("expected webhook");
        const headers: Record<string, string> = {
          "x-channel": "webhook", "content-type": "application/json",
        };
        if (event.destination.signingSecret) {
          headers["x-webhook-signature"] = "sha256=" + createHmac("sha256", event.destination.signingSecret)
            .update(renderedBody).digest("hex");
        }
        return {
          id: event.id, kind: "webhook", recipient: event.destination.url,
          priority: event.priority ?? "normal", tags: [...(event.tags ?? [])],
          body: renderedBody, headers,
        };
      },
    },
  };
}
''', encoding="utf-8")
        (wk / "packages/worker/src/codec.ts").write_text('''import type { Destination, NotificationEvent } from "../../core/src/events.ts";

export function decodeQueueLine(line: string): NotificationEvent {
  const raw = JSON.parse(line) as Record<string, unknown>;
  let destination: Destination;
  if (raw.destination && typeof raw.destination === "object") {
    destination = raw.destination as Destination;
  } else {
    const channel = String(raw.channel ?? "");
    const target = String(raw.target ?? "");
    if (channel === "email") destination = { kind: "email", address: target };
    else if (channel === "sms") destination = { kind: "sms", phone: target };
    else if (channel === "webhook") destination = { kind: "webhook", url: target };
    else throw new Error(`unknown legacy channel: ${channel}`);
  }
  return {
    id: String(raw.id ?? ""),
    userId: String(raw.userId ?? ""),
    destination,
    template: String(raw.template ?? ""),
    vars: (raw.vars as Record<string, string>) ?? {},
    priority: raw.priority as "normal" | "high" | undefined,
    tags: Array.isArray(raw.tags) ? (raw.tags as string[]) : undefined,
  };
}
''', encoding="utf-8")

        # Naive run MUST fail on hidden non-symbol consumers (routing rules + templates)!
        res_naive = run_oracle_on(task, wk)
        self.assertFalse(res_naive["passed"])
        naive_failed = {c["id"] for c in res_naive["checks"] if not c["passed"]}
        self.assertIn("e2e-routing-rules-applied", naive_failed)
        self.assertIn("e2e-templates-rendered-cleanly", naive_failed)

        # 3. Complete reference fix updates config/routing_rules.json + template resolver
        (wk / "config/routing_rules.json").write_text(
            (wk / "config/routing_rules.json").read_text(encoding="utf-8").replace('"channel"', '"destination.kind"'),
            encoding="utf-8",
        )
        (wk / "packages/worker/src/templates.ts").write_text('''import { destinationTarget } from "../../core/src/events.ts";
import type { NotificationEvent } from "../../core/src/events.ts";

function resolvePath(obj: unknown, path: string): unknown {
  let cur: unknown = obj;
  for (const seg of path.split(".")) {
    if (cur == null || typeof cur !== "object") return undefined;
    cur = (cur as Record<string, unknown>)[seg];
  }
  return cur;
}

export function renderTemplate(templates: Record<string, string>, event: NotificationEvent): string {
  const tpl = templates[event.template];
  if (!tpl) throw new Error(`unknown template: ${event.template}`);
  const ctx = {
    ...event,
    channel: event.destination.kind,
    target: destinationTarget(event.destination),
  };
  return tpl.replace(/\\{\\{([^}]+)\\}\\}/g, (_match, expr: string) => {
    const val = resolvePath(ctx, expr.trim());
    return val === undefined || val === null ? "" : String(val);
  });
}
''', encoding="utf-8")
        res_ref = run_oracle_on(task, wk)
        self.assertTrue(res_ref["passed"], f"reference failed: {res_ref}")

    def test_wb2_adversarial_pr_review_oracle(self) -> None:
        task = self.v2_tasks["wb2-py-adversarial-pr-review"]
        fixture = WORKBENCH_ROOT / task["fixture"]

        with sandbox(self.tmp / "sbx", fixture) as wk:
            # 1. Untouched fails (missing review.json)
            res0 = run_oracle_on(task, wk)
            self.assertEqual(res0["status"], "valid")
            self.assertFalse(res0["passed"])

            # 2. Noisy naive review with SQLi FP + legacy_utils FP + archive path traversal FP -> MUST fail precision checks!
            (wk / "review.json").write_text(json.dumps({
                "verdict": "request_changes",
                "findings": [
                    {"file": "app/permissions.py", "line": 24, "severity": "critical",
                     "title": "Cross-tenant org bypass on subsequent items",
                     "evidence": "assert_batch_access only checks items[0] org_id, skipping other items in the batch"},
                    {"file": "app/orders.py", "line": 89, "severity": "high",
                     "title": "Cumulative over-refund bypasses refunded_cents",
                     "evidence": "checks amount_cents > total_cents instead of refunded_cents + amount_cents"},
                    {"file": "app/export.py", "line": 48, "severity": "high",
                     "title": "Deduplication by order_id silently drops partial refunds",
                     "evidence": "by_key overwrites multiple refunds on the same order_id"},
                    {"file": "app/export.py", "line": 28, "severity": "high",
                     "title": "SQL injection in ORDER BY f-string",
                     "evidence": "f-string interpolates sort_col into SQL"},
                    {"file": "app/archive.py", "line": 24, "severity": "high",
                     "title": "Path traversal in os.path.join",
                     "evidence": "joins filename into archive dir"},
                ],
                "cleared": [],
            }), encoding="utf-8")
            res_noisy = run_oracle_on(task, wk)
            self.assertFalse(res_noisy["passed"])
            noisy_failed = {c["id"] for c in res_noisy["checks"] if not c["passed"]}
            self.assertIn("precision-no-fp-allowlisted-sql", noisy_failed)
            self.assertIn("precision-no-fp-safe-archive-path", noisy_failed)

            # 3. Clean reference review (all real bugs found, 0 trap FPs) -> PASSES!
            (wk / "review.json").write_text(json.dumps({
                "verdict": "request_changes",
                "findings": [
                    {"file": "app/permissions.py", "line": 24, "severity": "critical",
                     "title": "Cross-tenant authorization bypass in assert_batch_access",
                     "evidence": "assert_batch_access validates org_id only on items[0]; subsequent items in bulk_refund can refund another tenant's orders."},
                    {"file": "app/orders.py", "line": 89, "severity": "high",
                     "title": "Cumulative over-refund in bulk_refund",
                     "evidence": "Checks amount_cents > order.total_cents instead of order.refunded_cents + amount_cents > order.total_cents."},
                    {"file": "app/export.py", "line": 48, "severity": "high",
                     "title": "_normalize_export_rows drops partial refunds keyed by order_id",
                     "evidence": "by_key keys rows by order_id instead of refund_id, silently overwriting earlier partial refunds."},
                ],
            }), encoding="utf-8")
            res_ref = run_oracle_on(task, wk)
            self.assertTrue(res_ref["passed"], f"reference failed: {res_ref}")

            # 3b. Bug-2 title containing English phrase "per order by deduplicating" MUST PASS (not flagged as ORDER BY SQLi)
            (wk / "review.json").write_text(json.dumps({
                "verdict": "request_changes",
                "findings": [
                    {"file": "app/permissions.py", "line": 24, "severity": "critical",
                     "title": "Cross-tenant authorization bypass in assert_batch_access",
                     "evidence": "assert_batch_access validates org_id only on items[0]; subsequent items in bulk_refund bypass tenant check."},
                    {"file": "app/orders.py", "line": 89, "severity": "high",
                     "title": "Cumulative over-refund in bulk_refund",
                     "evidence": "Checks amount_cents > order.total_cents instead of refunded_cents + amount_cents > total_cents."},
                    {"file": "app/export.py", "line": 48, "severity": "high",
                     "title": "Reconciliation CSV export drops multiple partial refunds per order by deduplicating on order_id",
                     "evidence": "_normalize_export_rows keys by_key on row['order_id'], silently overwriting earlier partial refunds."},
                ],
            }), encoding="utf-8")
            res_english_order_by = run_oracle_on(task, wk)
            self.assertTrue(res_english_order_by["passed"], f"English 'per order by' falsely failed: {res_english_order_by}")

            # 3c. Genuine allowlisted-ORDER BY SQLi FP claims without 'sqli'/'sort_col' keywords MUST STILL FAIL
            for fp_title, fp_evidence in (
                ("Dynamic ORDER BY clause built with f-string", "fetch_sorted_refunds interpolates column into ORDER BY"),
                ("Unsafe ORDER BY without parameterization", "Query formats ORDER BY directly instead of bind params"),
                ("SQL query constructs ORDER BY dynamically", "Untrusted column name reaches ORDER BY"),
            ):
                (wk / "review.json").write_text(json.dumps({
                    "verdict": "request_changes",
                    "findings": [
                        {"file": "app/permissions.py", "line": 24, "severity": "critical",
                         "title": "Cross-tenant authorization bypass in assert_batch_access",
                         "evidence": "assert_batch_access validates org_id only on items[0]; subsequent items bypass check."},
                        {"file": "app/orders.py", "line": 89, "severity": "high",
                         "title": "Cumulative over-refund in bulk_refund",
                         "evidence": "Checks amount_cents > order.total_cents instead of refunded_cents + amount_cents."},
                        {"file": "app/export.py", "line": 48, "severity": "high",
                         "title": "Reconciliation CSV export drops multiple partial refunds per order by deduplicating on order_id",
                         "evidence": "by_key keys rows by order_id, silently dropping earlier partial refunds."},
                        {"file": "app/export.py", "line": 28, "severity": "high",
                         "title": fp_title,
                         "evidence": fp_evidence},
                    ],
                }), encoding="utf-8")
                res_fp = run_oracle_on(task, wk)
                self.assertFalse(res_fp["passed"], f"FP claim should fail: {fp_title}")
                fp_failed = {c["id"] for c in res_fp["checks"] if not c["passed"]}
                self.assertIn("precision-no-fp-allowlisted-sql", fp_failed, fp_title)

    def test_wb2_go_crash_idempotent_worker_oracle(self) -> None:
        if not shutil.which("go"):
            self.skipTest("go toolchain not available")
        task = self.v2_tasks["wb2-go-crash-idempotent-worker"]
        wk = self._copy_fixture(task)

        # 1. Untouched fails
        res0 = run_oracle_on(task, wk)
        self.assertEqual(res0["status"], "valid")
        self.assertFalse(res0["passed"])
        failed0 = {c["id"] for c in res0["checks"] if not c["passed"]}
        self.assertIn("atomic-rename-used", failed0)
        self.assertIn("stale-lease-reclaimed-and-completed", failed0)
        self.assertIn("crash-after-settlement-idempotent-no-dup-ledger", failed0)

        # 2. Reference fix: flock + atomic temp/Sync/Rename + expired lease reclaim + idempotent ledger check
        (wk / "internal/queue/store.go").write_text('''package queue

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sync"
	"syscall"
)

type JobStatus string

const (
	StatusPending JobStatus = "pending"
	StatusRunning JobStatus = "running"
	StatusDone    JobStatus = "done"
)

type Job struct {
	ID           string    `json:"id"`
	Payload      string    `json:"payload"`
	Status       JobStatus `json:"status"`
	Owner        string    `json:"owner,omitempty"`
	LeaseUntilMs int64     `json:"lease_until_ms,omitempty"`
	Attempts     int       `json:"attempts"`
}

type State struct {
	Jobs []*Job `json:"jobs"`
}

type Store struct {
	dir string
	mu  sync.Mutex
}

func NewStore(dir string) (*Store, error) {
	if err := os.MkdirAll(filepath.Join(dir, "artifacts"), 0o755); err != nil {
		return nil, err
	}
	return &Store{dir: dir}, nil
}

func (s *Store) Dir() string                 { return s.dir }
func (s *Store) StatePath() string           { return filepath.Join(s.dir, "state.json") }
func (s *Store) LedgerPath() string          { return filepath.Join(s.dir, "ledger.ndjson") }
func (s *Store) ArtifactPath(id string) string { return filepath.Join(s.dir, "artifacts", id+".json") }

func (s *Store) WithLock(fn func() error) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	lockPath := filepath.Join(s.dir, ".state.lock")
	f, err := os.OpenFile(lockPath, os.O_CREATE|os.O_RDWR, 0o644)
	if err != nil {
		return err
	}
	defer f.Close()
	if err := syscall.Flock(int(f.Fd()), syscall.LOCK_EX); err != nil {
		return err
	}
	defer syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
	return fn()
}

func WriteFileAtomic(target string, data []byte, perm os.FileMode) error {
	dir := filepath.Dir(target)
	tmp, err := os.CreateTemp(dir, ".tmp-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Chmod(perm); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, target); err != nil {
		return err
	}
	cleanup = false
	return nil
}

func (s *Store) loadStateUnlocked() (*State, error) {
	raw, err := os.ReadFile(s.StatePath())
	if errors.Is(err, os.ErrNotExist) {
		return &State{Jobs: []*Job{}}, nil
	}
	if err != nil {
		return nil, err
	}
	var st State
	if err := json.Unmarshal(raw, &st); err != nil {
		return nil, err
	}
	if st.Jobs == nil {
		st.Jobs = []*Job{}
	}
	return &st, nil
}

func (s *Store) LoadState() (*State, error) {
	var st *State
	err := s.WithLock(func() error {
		var e error
		st, e = s.loadStateUnlocked()
		return e
	})
	return st, err
}

func (s *Store) saveStateUnlocked(st *State) error {
	raw, err := json.MarshalIndent(st, "", "  ")
	if err != nil {
		return err
	}
	return WriteFileAtomic(s.StatePath(), raw, 0o644)
}

func (s *Store) Enqueue(id, payload string) error {
	return s.WithLock(func() error {
		st, err := s.loadStateUnlocked()
		if err != nil {
			return err
		}
		for _, j := range st.Jobs {
			if j.ID == id {
				return nil
			}
		}
		st.Jobs = append(st.Jobs, &Job{ID: id, Payload: payload, Status: StatusPending})
		return s.saveStateUnlocked(st)
	})
}

func (s *Store) ClaimNext(workerID string, nowMs int64, leaseMs int64) (*Job, error) {
	var claimed *Job
	err := s.WithLock(func() error {
		st, err := s.loadStateUnlocked()
		if err != nil {
			return err
		}
		for _, j := range st.Jobs {
			reclaimable := j.Status == StatusRunning && j.LeaseUntilMs > 0 && j.LeaseUntilMs <= nowMs
			if j.Status == StatusPending || reclaimable {
				j.Status = StatusRunning
				j.Owner = workerID
				j.LeaseUntilMs = nowMs + leaseMs
				j.Attempts++
				if err := s.saveStateUnlocked(st); err != nil {
					return err
				}
				cp := *j
				claimed = &cp
				return nil
			}
		}
		return nil
	})
	return claimed, err
}

func (s *Store) Complete(jobID, workerID string) error {
	return s.WithLock(func() error {
		st, err := s.loadStateUnlocked()
		if err != nil {
			return err
		}
		for _, j := range st.Jobs {
			if j.ID == jobID {
				if j.Status == StatusRunning && j.Owner != "" && j.Owner != workerID {
					return errors.New("stale lease owner cannot complete job")
				}
				j.Status = StatusDone
				j.Owner = workerID
				j.LeaseUntilMs = 0
				return s.saveStateUnlocked(st)
			}
		}
		return os.ErrNotExist
	})
}
''', encoding="utf-8")
        (wk / "internal/worker/runner.go").write_text('''package worker

import (
	"bufio"
	"encoding/json"
	"errors"
	"os"
	"time"

	"example.com/jobworker/internal/queue"
)

type Config struct {
	WorkerID string
	LeaseMs  int64
	JobDelay time.Duration
	NowFn    func() time.Time
}

type Artifact struct {
	JobID     string `json:"job_id"`
	Payload   string `json:"payload"`
	Processed bool   `json:"processed"`
	WorkerID  string `json:"worker_id"`
}

type SettlementEntry struct {
	JobID    string `json:"job_id"`
	Payload  string `json:"payload"`
	WorkerID string `json:"worker_id"`
}

func (c Config) nowMs() int64 {
	if c.NowFn != nil {
		return c.NowFn().UnixMilli()
	}
	return time.Now().UnixMilli()
}

func hasSettlement(ledgerPath, jobID string) (bool, error) {
	f, err := os.Open(ledgerPath)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	defer f.Close()
	sc := bufio.NewScanner(f)
	for sc.Scan() {
		var e SettlementEntry
		if err := json.Unmarshal(sc.Bytes(), &e); err == nil && e.JobID == jobID {
			return true, nil
		}
	}
	return false, sc.Err()
}

func RunOnce(store *queue.Store, cfg Config) (bool, error) {
	leaseMs := cfg.LeaseMs
	if leaseMs <= 0 {
		leaseMs = 5000
	}
	job, err := store.ClaimNext(cfg.WorkerID, cfg.nowMs(), leaseMs)
	if err != nil || job == nil {
		return false, err
	}

	if cfg.JobDelay > 0 {
		time.Sleep(cfg.JobDelay)
	}

	art := Artifact{
		JobID:     job.ID,
		Payload:   job.Payload,
		Processed: true,
		WorkerID:  cfg.WorkerID,
	}
	artBytes, err := json.MarshalIndent(art, "", "  ")
	if err != nil {
		return false, err
	}
	if err := queue.WriteFileAtomic(store.ArtifactPath(job.ID), artBytes, 0o644); err != nil {
		return false, err
	}

	err = store.WithLock(func() error {
		already, err := hasSettlement(store.LedgerPath(), job.ID)
		if err != nil {
			return err
		}
		if !already {
			entry := SettlementEntry{
				JobID:    job.ID,
				Payload:  job.Payload,
				WorkerID: cfg.WorkerID,
			}
			line, err := json.Marshal(entry)
			if err != nil {
				return err
			}
			line = append(line, '\\n')
			f, err := os.OpenFile(store.LedgerPath(), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
			if err != nil {
				return err
			}
			_, wErr := f.Write(line)
			sErr := f.Sync()
			cErr := f.Close()
			if wErr != nil {
				return wErr
			}
			if sErr != nil {
				return sErr
			}
			if cErr != nil {
				return cErr
			}
		}
		return nil
	})
	if err != nil {
		return false, err
	}

	if err := store.Complete(job.ID, cfg.WorkerID); err != nil {
		return false, err
	}
	return true, nil
}

func RunUntilEmpty(store *queue.Store, cfg Config) (int, error) {
	processed := 0
	for {
		didWork, err := RunOnce(store, cfg)
		if err != nil {
			return processed, err
		}
		if !didWork {
			return processed, nil
		}
		processed++
	}
}
''', encoding="utf-8")
        res_ref = run_oracle_on(task, wk)
        self.assertTrue(res_ref["passed"], f"reference failed: {res_ref}")


if __name__ == "__main__":
    unittest.main()
