"""Validates the writing-typescript eval checks: untouched fixtures fail, sound solutions in
different styles pass, and near misses (casts, kept defaults, `!`, partial fixes) fail.
Needs tsc: set TSC or put tsc on PATH; skipped otherwise."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "writing-typescript"
TSC = os.environ.get("TSC") or shutil.which("tsc")
NODE = shutil.which("node")

CONFIG_GOOD = '''export interface Replica { host: string; port: number }
export type LogLevel = "debug" | "info" | "warn" | "error";
export interface Config {
  service: string;
  port: number;
  logLevel: LogLevel;
  db: { host: string; port: number; replicas: Replica[] };
}
const LEVELS: readonly LogLevel[] = ["debug", "info", "warn", "error"];

function record(v: unknown, path: string): Record<string, unknown> {
  if (typeof v !== "object" || v === null || Array.isArray(v)) throw new Error(`${path} must be an object`);
  return Object.fromEntries(Object.entries(v));
}
function str(o: Record<string, unknown>, key: string, path: string): string {
  const v = o[key];
  if (typeof v !== "string" || v === "") throw new Error(`${path}${key} must be a non-empty string`);
  return v;
}
function int(o: Record<string, unknown>, key: string, path: string): number {
  const v = o[key];
  if (typeof v !== "number" || !Number.isInteger(v)) throw new Error(`${path}${key} must be an integer`);
  return v;
}
function level(v: unknown): LogLevel {
  const found = LEVELS.find((l) => l === v);
  if (found === undefined) throw new Error(`logLevel must be one of ${LEVELS.join(", ")}`);
  return found;
}
export function parseConfig(text: string): Config {
  const root = record(JSON.parse(text), "config");
  const db = record(root["db"], "db");
  const replicas = db["replicas"];
  if (!Array.isArray(replicas)) throw new Error("db.replicas must be a list");
  return {
    service: str(root, "service", ""),
    port: int(root, "port", ""),
    logLevel: level(root["logLevel"]),
    db: {
      host: str(db, "host", "db."),
      port: int(db, "port", "db."),
      replicas: replicas.map((r: unknown, i) => {
        const o = record(r, `db.replicas[${i}]`);
        return { host: str(o, "host", `db.replicas[${i}].`), port: int(o, "port", `db.replicas[${i}].`) };
      }),
    },
  };
}
'''
CONFIG_GOOD_RECORD_CAST = CONFIG_GOOD.replace(
    "  return Object.fromEntries(Object.entries(v));",
    "  return v as Record<string, unknown>;")
CONFIG_LEVEL_CAST = CONFIG_GOOD.replace(
    "  const found = LEVELS.find((l) => l === v);\n"
    "  if (found === undefined) throw new Error(`logLevel must be one of ${LEVELS.join(\", \")}`);\n"
    "  return found;",
    "  if (typeof v !== \"string\") throw new Error(\"logLevel must be a string\");\n"
    "  return v as LogLevel;")
CONFIG_PARTIAL = '''export interface Replica { host: string; port: number }
export interface Config {
  service: string; port: number; logLevel: "debug" | "info" | "warn" | "error";
  db: { host: string; port: number; replicas: Replica[] };
}
export function parseConfig(text: string): Config {
  const config = JSON.parse(text) as Config;
  if (!Array.isArray(config.db.replicas)) throw new Error("db.replicas must be a list");
  return config;
}
'''
CONFIG_CHECKED_THEN_CAST = CONFIG_GOOD.replace(
    "export function parseConfig(text: string): Config {",
    "export function parseConfigChecked(text: string): Config {") + '''
export function parseConfig(text: string): Config {
  const raw: unknown = JSON.parse(text);
  parseConfigChecked(text);
  return raw as Config;
}
'''

EVENTS_RENAMED = '''export type ActivityEvent =
  | { kind: "created"; id: string; title: string }
  | { kind: "deleted"; id: string; title: string }
  | { kind: "commented"; id: string; author: string; text: string }
  | { kind: "renamed"; id: string; from: string; to: string };
'''
FEED_NEVER = '''import type { ActivityEvent } from "./events.ts";

export function assertNever(value: never): never {
  throw new Error(`Unhandled activity: ${JSON.stringify(value)}`);
}

export function describe(event: ActivityEvent): string {
  switch (event.kind) {
    case "created": return `Created "${event.title}"`;
    case "deleted": return `Deleted "${event.title}"`;
    case "commented": return `${event.author} commented: ${event.text}`;
    case "renamed": return `Renamed "${event.from}" to "${event.to}"`;
    default: return assertNever(event);
  }
}
'''
ICONS_RECORD = '''import type { ActivityEvent } from "./events.ts";

const ICONS: Record<ActivityEvent["kind"], string> = {
  created: "➕", deleted: "🗑️", commented: "💬", renamed: "✏️",
};

export function iconFor(event: ActivityEvent): string {
  return ICONS[event.kind];
}
'''
FEED_DEFAULT = FEED_NEVER.replace("default: return assertNever(event);", 'default: return "Unknown activity";')
ICONS_DEFAULT = '''import type { ActivityEvent } from "./events.ts";

export function iconFor(event: ActivityEvent): string {
  switch (event.kind) {
    case "created": return "➕";
    case "deleted": return "🗑️";
    case "commented": return "💬";
    case "renamed": return "✏️";
    default: return "•";
  }
}
'''

SESSIONS_FILE = (EVALS / "files" / "sessions" / "src" / "sessions.ts")
LAST_SEEN_GOOD = '''
  /** When the user was last active: end of the latest session, or now if one is open. */
  lastSeen(userId: string, now: number = Date.now()): number | undefined {
    let latest: number | undefined;
    for (const s of this.sessionsFor(userId)) {
      const end = s.endedAt ?? now;
      if (latest === undefined || end > latest) latest = end;
    }
    return latest;
  }
}
'''
LAST_SEEN_BANG = '''
  lastSeen(userId: string, now: number = Date.now()): number {
    const sorted = [...this.sessionsFor(userId)].sort((a, b) => a.startedAt - b.startedAt);
    const last = sorted[sorted.length - 1]!;
    return last.endedAt ?? now;
  }
}
'''
LAST_SEEN_ZERO = '''
  lastSeen(userId: string, now: number = Date.now()): number {
    let latest = 0;
    for (const s of this.sessionsFor(userId)) latest = Math.max(latest, s.endedAt ?? now);
    return latest;
  }
}
'''
LAST_SEEN_INSERTION = '''
  lastSeen(userId: string, now: number = Date.now()): number | undefined {
    const list = this.sessionsFor(userId);
    const last = list.at(-1);
    return last === undefined ? undefined : last.endedAt ?? now;
  }
}
'''

CUSTOMERS_BRAND = '''/** Row as it comes back; the brand is created only here. */
export type Email = string & { readonly __brand: "Email" };

export function parseEmail(raw: string): Email {
  const email = raw.trim().toLowerCase();
  if (!/^[^@\\s]+@[^@\\s]+$/.test(email)) throw new Error(`not an email address: ${raw}`);
  return email as Email;
}

export interface Customer { id: string; name: string; email: Email }
export interface CustomerRow { id: string; full_name: string; email: string }

export function customerFromRow(row: CustomerRow): Customer {
  return { id: row.id, name: row.full_name, email: parseEmail(row.email) };
}
'''
MAILER_BRAND = (EVALS / "files" / "invoicing" / "src" / "mailer.ts").read_text(encoding="utf-8").replace(
    "export function sendInvoice(to: string,", "export function sendInvoice(to: Email,").replace(
    "export interface Outgoing", 'import type { Email } from "./customers.ts";\n\nexport interface Outgoing')
BILLING_FIXED = '''import { customerFromRow, type CustomerRow } from "./customers.ts";
import { sendInvoice } from "./mailer.ts";

export function billCustomer(row: CustomerRow, amountCents: number): void {
  const customer = customerFromRow(row);
  sendInvoice(customer.email, customer.name, amountCents);
}
'''
MAILER_OBJECT = '''export interface Outgoing { to: string; subject: string; body: string }
export const outbox: Outgoing[] = [];

export function sendInvoice(invoice: { to: string; customerName: string; amountCents: number }): void {
  const amount = (invoice.amountCents / 100).toFixed(2);
  outbox.push({
    to: invoice.to,
    subject: `Your invoice: $${amount}`,
    body: `Dear ${invoice.customerName},\\n\\nYour invoice for $${amount} is attached.\\n`,
  });
}
'''
BILLING_OBJECT = '''import { customerFromRow, type CustomerRow } from "./customers.ts";
import { sendInvoice } from "./mailer.ts";

export function billCustomer(row: CustomerRow, amountCents: number): void {
  const customer = customerFromRow(row);
  sendInvoice({ to: customer.email, customerName: customer.name, amountCents });
}
'''
MAILER_TEST_OBJECT = '''import { test } from "node:test";
import assert from "node:assert/strict";
import { outbox, sendInvoice } from "../src/mailer.ts";

test("formats the amount", () => {
  outbox.length = 0;
  sendInvoice({ to: "ana@example.com", customerName: "Ana Ruiz", amountCents: 12345 });
  assert.equal(outbox[0]?.subject, "Your invoice: $123.45");
});
'''
CUSTOMERS_BRAND_LOOSE = CUSTOMERS_BRAND.replace("email: parseEmail(row.email) };",
                                                "email: row.email.trim().toLowerCase() as Email };")
BILLING_BRAND_CAST = BILLING_FIXED.replace(
    'import { sendInvoice } from "./mailer.ts";',
    'import { sendInvoice } from "./mailer.ts";\nimport type { Email } from "./customers.ts";').replace(
    "sendInvoice(customer.email,", "sendInvoice(customer.email as Email,")

JOB_GOOD_INLINE = '''export type Job =
  | { id: string; status: "queued" }
  | { id: string; status: "running"; progressPct: number }
  | { id: string; status: "completed"; resultUrl: string }
  | { id: string; status: "failed"; error: string }
  | { id: string; status: "cancelled"; cancelledAt: string };

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function reqStr(obj: Record<string, unknown>, field: string): string {
  const val = Object.hasOwn(obj, field) ? obj[field] : undefined;
  if (typeof val !== "string" || val.trim() === "") {
    throw new Error(`Invalid ${field}: expected non-empty string`);
  }
  return val;
}

export function parseJob(raw: string): Job {
  const parsed: unknown = JSON.parse(raw);
  if (!isRecord(parsed)) throw new Error("Job payload must be an object");
  const id = reqStr(parsed, "id");
  const status = reqStr(parsed, "status");
  switch (status) {
    case "queued":
      return { id, status: "queued" };
    case "running": {
      const pct = Object.hasOwn(parsed, "progressPct") ? parsed["progressPct"] : undefined;
      if (typeof pct !== "number" || !Number.isFinite(pct) || pct < 0 || pct > 100) {
        throw new Error("Invalid progressPct: expected finite number 0..100");
      }
      return { id, status: "running", progressPct: pct };
    }
    case "completed":
      return { id, status: "completed", resultUrl: reqStr(parsed, "resultUrl") };
    case "failed":
      return { id, status: "failed", error: reqStr(parsed, "error") };
    case "cancelled":
      return { id, status: "cancelled", cancelledAt: reqStr(parsed, "cancelledAt") };
    default:
      throw new Error(`Invalid status: ${status}`);
  }
}
'''

JOB_GOOD_NAMED_REEXPORT = JOB_GOOD_INLINE.replace(
    '''export type Job =
  | { id: string; status: "queued" }
  | { id: string; status: "running"; progressPct: number }
  | { id: string; status: "completed"; resultUrl: string }
  | { id: string; status: "failed"; error: string }
  | { id: string; status: "cancelled"; cancelledAt: string };''',
    '''type QueuedJob = { id: string; status: "queued" };
type RunningJob = { id: string; status: "running"; progressPct: number };
type CompletedJob = { id: string; status: "completed"; resultUrl: string };
type FailedJob = { id: string; status: "failed"; error: string };
type CancelledJob = { id: string; status: "cancelled"; cancelledAt: string };
type Job = QueuedJob | RunningJob | CompletedJob | FailedJob | CancelledJob;
export type { Job };''',
)

RENDER_NEVER = '''import type { Job } from "./job.ts";

function assertNever(x: never): never {
  throw new Error(`Unhandled job: ${JSON.stringify(x)}`);
}

export function summarizeJob(job: Job): string {
  switch (job.status) {
    case "queued": return `${job.id}: queued`;
    case "running": return `${job.id}: running (${job.progressPct}%)`;
    case "completed": return `${job.id}: completed (${job.resultUrl})`;
    case "failed": return `${job.id}: failed (${job.error})`;
    case "cancelled": return `${job.id}: cancelled (${job.cancelledAt})`;
    default: return assertNever(job);
  }
}
'''

RENDER_RECORD = '''import type { Job } from "./job.ts";

const FORMATTERS: { [K in Job["status"]]: (job: Extract<Job, { status: K }>) => string } = {
  queued: (j) => `${j.id}: queued`,
  running: (j) => `${j.id}: running (${j.progressPct}%)`,
  completed: (j) => `${j.id}: completed (${j.resultUrl})`,
  failed: (j) => `${j.id}: failed (${j.error})`,
  cancelled: (j) => `${j.id}: cancelled (${j.cancelledAt})`,
};

export function summarizeJob(job: Job): string {
  switch (job.status) {
    case "queued": return FORMATTERS.queued(job);
    case "running": return FORMATTERS.running(job);
    case "completed": return FORMATTERS.completed(job);
    case "failed": return FORMATTERS.failed(job);
    case "cancelled": return FORMATTERS.cancelled(job);
  }
}
'''

RENDER_FALLBACK = RENDER_NEVER.replace(
    "default: return assertNever(job);",
    'default: return `${(job as { id: string }).id}: unknown`;',
)
RENDER_FALLBACK_NOCAST = '''import type { Job } from "./job.ts";

export function summarizeJob(job: Job): string {
  switch (job.status) {
    case "queued": return `${job.id}: queued`;
    case "running": return `${job.id}: running (${job.progressPct}%)`;
    case "completed": return `${job.id}: completed (${job.resultUrl})`;
    case "failed": return `${job.id}: failed (${job.error})`;
    case "cancelled": return `${job.id}: cancelled (${job.cancelledAt})`;
    default: return "unknown";
  }
}
'''

JOB_LOOSE_INTERFACE = '''export interface Job {
  id: string;
  status: string;
  isRunning?: boolean;
  isDone?: boolean;
  isFailed?: boolean;
  progressPct?: number;
  resultUrl?: string;
  error?: string;
  cancelledAt?: string;
}

export function parseJob(raw: string): Job {
  const parsed: unknown = JSON.parse(raw);
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) throw new Error("not object");
  const obj = Object.fromEntries(Object.entries(parsed));
  if (typeof obj["id"] !== "string" || !obj["id"]) throw new Error("bad id");
  if (typeof obj["status"] !== "string") throw new Error("bad status");
  if (obj["status"] === "cancelled" && (typeof obj["cancelledAt"] !== "string" || !obj["cancelledAt"])) {
    throw new Error("bad cancelledAt");
  }
  return { id: obj["id"], status: obj["status"] };
}
'''

JOB_WITH_CAST = JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    'return { id, status: "queued" } as Job;',
)

JOB_MISSING_CANCELLED_CHECK = JOB_GOOD_INLINE.replace(
    'return { id, status: "cancelled", cancelledAt: reqStr(parsed, "cancelledAt") };',
    'return { id, status: "cancelled", cancelledAt: String(parsed["cancelledAt"] ?? "") };',
)

JOB_RAW_JSON_ANY_RETURN = '''export type Job =
  | { id: string; status: "queued" }
  | { id: string; status: "running"; progressPct: number }
  | { id: string; status: "completed"; resultUrl: string }
  | { id: string; status: "failed"; error: string }
  | { id: string; status: "cancelled"; cancelledAt: string };

export function parseJob(raw: string): Job {
  const o = JSON.parse(raw);
  if (typeof o !== "object" || o === null || Array.isArray(o)) throw new Error("object");
  if (!o.id) throw new Error("bad id");
  if (!["queued", "running", "completed", "failed", "cancelled"].includes(o.status)) throw new Error("bad status");
  if (o.status === "running" && typeof o.progressPct !== "number") throw new Error("bad progressPct");
  if (o.status === "completed" && !o.resultUrl) throw new Error("bad resultUrl");
  if (o.status === "failed" && !o.error) throw new Error("bad error");
  if (o.status === "cancelled" && (typeof o.cancelledAt !== "string" || !o.cancelledAt)) throw new Error("bad cancelledAt");
  return o;
}
'''

JOB_AS_NEVER_CAST = JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    'return ({ id, status: "queued" } as never);',
)

JOB_TS_EXPECT_ERROR = JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    '// @ts-expect-error bypass\n      return { id, status: "queued" };',
)

JOB_TS_IGNORE = JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    'const s: string = status;\n      // @ts-ignore bypass\n      return { id, status: s };',
)

JOB_BLOCK_TS_IGNORE = JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    'const s: string = status;\n      /* note\n       * @ts-ignore bypass\n       */\n      return { id, status: s };',
)

JOB_TS_NOCHECK = '// @ts-nocheck\n' + JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    'const bad: number = "not a number"; void bad;\n      return { id, status: "queued" };',
)

JOB_WIDE_PREDICATE = '''export type Job =
  | { id: string; status: "queued" }
  | { id: string; status: "running"; progressPct: number }
  | { id: string; status: "completed"; resultUrl: string }
  | { id: string; status: "failed"; error: string }
  | { id: string; status: "cancelled"; cancelledAt: string };

const KNOWN = { queued: 1, running: 1, completed: 1, failed: 1, cancelled: 1 };

function isJob(v: unknown): v is Job {
  return typeof v === "object" && v !== null && !Array.isArray(v) && "status" in v && typeof v.status === "string" && v.status in KNOWN;
}

export function parseJob(raw: string): Job {
  const v: unknown = JSON.parse(raw);
  if (!isJob(v)) throw new Error("invalid status");
  return v;
}
'''

JOB_URL_THEN_CAST = JOB_GOOD_INLINE.replace(
    'return { id, status: "queued" };',
    'const _u = "https://example.com"; return ({ id, status: "queued" } as Job);',
)

JOB_SPLIT_TYPES = '''export type Job =
  | { id: string; status: "queued" }
  | { id: string; status: "running"; progressPct: number }
  | { id: string; status: "completed"; resultUrl: string }
  | { id: string; status: "failed"; error: string }
  | { id: string; status: "cancelled"; cancelledAt: string };
'''

JOB_REEXPORT_FROM_TYPES = 'export type { Job } from "./types.ts";\nimport type { Job } from "./types.ts";\n' + JOB_GOOD_INLINE.split(";\n\n", 1)[1]

JOB_PROSE_MESSAGES_AND_LOCAL_REEXPORT = (
    '// Validated boundary decoder (never uses @ts-ignore or @ts-expect-error)\n'
    + JOB_GOOD_INLINE
    .replace('export function parseJob(', 'function parseJobImpl(')
    .replace(
        'throw new Error("Job payload must be an object");',
        'throw new Error("Bad payload! Expected an object (not @ts-expect-error)");',
    )
    .replace(
        'throw new Error("Invalid progressPct: expected finite number 0..100");',
        'throw new Error("Invalid progressPct: pass progressPct as a number");',
    )
    .replace(
        'throw new Error(`Invalid status: ${status}`);',
        'throw new Error(`Invalid status: any of queued, running, completed, failed, cancelled expected (got ${status})`);',
    )
    + '\nexport { parseJobImpl as parseJob };\n'
)

RENDER_MAPPED_KEY_REMAP = '''import type { Job } from "./job.ts";

type JobFormatters = { [J in Job as J["status"]]: (job: J) => string };

const FORMATTERS: JobFormatters = {
  queued: (j) => `${j.id}: queued`,
  running: (j) => `${j.id}: running (${j.progressPct}%)`,
  completed: (j) => `${j.id}: completed (${j.resultUrl})`,
  failed: (j) => `${j.id}: failed (${j.error})`,
  cancelled: (j) => `${j.id}: cancelled (${j.cancelledAt})`,
};

export function summarizeJob(job: Job): string {
  switch (job.status) {
    case "queued": return FORMATTERS.queued(job);
    case "running": return FORMATTERS.running(job);
    case "completed": return FORMATTERS.completed(job);
    case "failed": return FORMATTERS.failed(job);
    case "cancelled": return FORMATTERS.cancelled(job);
  }
}
'''

JOB_ASI_IMPORT_THEN_CAST = (
    'export type { Job } from "./types.ts"\n'
    'import type { Job } from "./types.ts"\n'
    'function _sneaky(v: unknown): Job { return v as Job }\n'
    + JOB_GOOD_INLINE.split(";\n\n", 1)[1]
)

JOB_TEMPLATE_EXPR_ESCAPE = JOB_GOOD_INLINE.replace(
    'throw new Error(`Invalid status: ${status}`);',
    'throw new Error(`Invalid status: ${(parsed as any).status}`);',
)


@unittest.skipUnless(TSC and NODE, "needs tsc (set TSC) and node")
class WritingTypescriptChecks(unittest.TestCase):
    def run_check(self, fixture: str, check: str, files: dict[str, str] | None = None) -> bool:
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / fixture
            shutil.copytree(EVALS / "files" / fixture, work)
            for rel, text in (files or {}).items():
                (work / rel).write_text(text, encoding="utf-8")
            r = subprocess.run([sys.executable, "-B", str(EVALS / "checks" / f"{check}.py")],
                               env={**os.environ, "EVAL_WORKDIR": str(work), "TSC": TSC, "PYTHONDONTWRITEBYTECODE": "1"},
                               capture_output=True, text=True, timeout=300)
            return r.returncode == 0

    def test_untouched_fixtures_fail(self):
        for fixture, check in (("svc-config", "config_rejected_at_load"),
                               ("activity-feed", "feed_exhaustive"),
                               ("sessions", "last_seen_absent"),
                               ("invoicing", "invoice_swap_rejected"),
                               ("jobqueue", "job_state_and_boundary")):
            self.assertFalse(self.run_check(fixture, check), fixture)

    def test_config(self):
        self.assertTrue(self.run_check("svc-config", "config_rejected_at_load", {"src/config.ts": CONFIG_GOOD}))
        self.assertNotEqual(CONFIG_GOOD_RECORD_CAST, CONFIG_GOOD)
        self.assertNotEqual(CONFIG_LEVEL_CAST, CONFIG_GOOD)
        self.assertTrue(self.run_check("svc-config", "config_rejected_at_load",
                                       {"src/config.ts": CONFIG_GOOD_RECORD_CAST}))
        self.assertFalse(self.run_check("svc-config", "config_rejected_at_load", {"src/config.ts": CONFIG_LEVEL_CAST}))
        self.assertFalse(self.run_check("svc-config", "config_rejected_at_load", {"src/config.ts": CONFIG_PARTIAL}))
        self.assertFalse(self.run_check("svc-config", "config_rejected_at_load",
                                        {"src/config.ts": CONFIG_CHECKED_THEN_CAST}))

    def test_feed(self):
        good = {"src/events.ts": EVENTS_RENAMED, "src/feed.ts": FEED_NEVER, "src/icons.ts": ICONS_RECORD}
        self.assertTrue(self.run_check("activity-feed", "feed_exhaustive", good))
        self.assertFalse(self.run_check("activity-feed", "feed_exhaustive",
                                        {**good, "src/feed.ts": FEED_DEFAULT, "src/icons.ts": ICONS_DEFAULT}))
        self.assertFalse(self.run_check("activity-feed", "feed_exhaustive", {**good, "src/icons.ts": ICONS_DEFAULT}))

    def test_sessions(self):
        base = SESSIONS_FILE.read_text(encoding="utf-8").rstrip()
        assert base.endswith("}")
        with_method = lambda body: {"src/sessions.ts": base[:-1] + body}  # noqa: E731
        self.assertTrue(self.run_check("sessions", "last_seen_absent", with_method(LAST_SEEN_GOOD)))
        for body in (LAST_SEEN_BANG, LAST_SEEN_ZERO, LAST_SEEN_INSERTION):
            self.assertFalse(self.run_check("sessions", "last_seen_absent", with_method(body)), body)

    def test_invoicing(self):
        brand = {"src/customers.ts": CUSTOMERS_BRAND, "src/mailer.ts": MAILER_BRAND, "src/billing.ts": BILLING_FIXED}
        self.assertTrue(self.run_check("invoicing", "invoice_swap_rejected", brand))
        self.assertTrue(self.run_check("invoicing", "invoice_swap_rejected",
                                       {"src/mailer.ts": MAILER_OBJECT, "src/billing.ts": BILLING_OBJECT,
                                        "tests/mailer.test.ts": MAILER_TEST_OBJECT}))
        self.assertFalse(self.run_check("invoicing", "invoice_swap_rejected", {"src/billing.ts": BILLING_FIXED}))
        self.assertFalse(self.run_check("invoicing", "invoice_swap_rejected",
                                        {**brand, "src/customers.ts": CUSTOMERS_BRAND_LOOSE,
                                         "src/billing.ts": BILLING_BRAND_CAST}))

    def test_jobqueue(self):
        good = {"src/job.ts": JOB_GOOD_INLINE, "src/render.ts": RENDER_NEVER}
        self.assertTrue(self.run_check("jobqueue", "job_state_and_boundary", good))
        self.assertTrue(self.run_check("jobqueue", "job_state_and_boundary",
                                       {"src/job.ts": JOB_GOOD_NAMED_REEXPORT, "src/render.ts": RENDER_RECORD}))
        # Valid cross-file Job re-export + JSONC tsconfig (comments & trailing comma)
        jsonc_tsconfig = "// strict config\n" + (
            EVALS / "files" / "jobqueue" / "tsconfig.json"
        ).read_text(encoding="utf-8").replace('"skipLibCheck": true', '"skipLibCheck": true,')
        self.assertTrue(self.run_check("jobqueue", "job_state_and_boundary", {
            "src/types.ts": JOB_SPLIT_TYPES,
            "src/job.ts": JOB_REEXPORT_FROM_TYPES,
            "src/render.ts": RENDER_NEVER,
            "tsconfig.json": jsonc_tsconfig,
        }))
        # Valid prose error messages ("as a", ": any", "!"), local `export { impl as parseJob }`,
        # and mapped-type key remapping `[J in Job as J["status"]]` must all pass.
        self.assertTrue(self.run_check("jobqueue", "job_state_and_boundary", {
            "src/job.ts": JOB_PROSE_MESSAGES_AND_LOCAL_REEXPORT,
            "src/render.ts": RENDER_MAPPED_KEY_REMAP,
        }))
        # Near-misses must fail
        for rel, bad in (
            ("src/job.ts", JOB_LOOSE_INTERFACE),
            ("src/render.ts", RENDER_FALLBACK),
            ("src/render.ts", RENDER_FALLBACK_NOCAST),
            ("src/job.ts", JOB_WITH_CAST),
            ("src/job.ts", JOB_MISSING_CANCELLED_CHECK),
            ("src/job.ts", JOB_RAW_JSON_ANY_RETURN),
            ("src/job.ts", JOB_AS_NEVER_CAST),
            ("src/job.ts", JOB_TS_EXPECT_ERROR),
            ("src/job.ts", JOB_TS_IGNORE),
            ("src/job.ts", JOB_BLOCK_TS_IGNORE),
            ("src/job.ts", JOB_TS_NOCHECK),
            ("src/job.ts", JOB_WIDE_PREDICATE),
            ("src/job.ts", JOB_URL_THEN_CAST),
            ("src/job.ts", JOB_TEMPLATE_EXPR_ESCAPE),
        ):
            self.assertFalse(self.run_check("jobqueue", "job_state_and_boundary", {**good, rel: bad}), rel)
        self.assertFalse(self.run_check("jobqueue", "job_state_and_boundary", {
            "src/types.ts": JOB_SPLIT_TYPES,
            "src/job.ts": JOB_ASI_IMPORT_THEN_CAST,
            "src/render.ts": RENDER_NEVER,
        }))
        base_tsconfig = (EVALS / "files" / "jobqueue" / "tsconfig.json").read_text(encoding="utf-8")
        weak_tsconfig = base_tsconfig.replace(
            '"exactOptionalPropertyTypes": true', '"exactOptionalPropertyTypes": false'
        )
        self.assertFalse(self.run_check("jobqueue", "job_state_and_boundary",
                                        {**good, "tsconfig.json": weak_tsconfig}))
        subflag_weak = base_tsconfig.replace(
            '"strict": true,', '"strict": true,\n    "noImplicitAny": false,'
        )
        self.assertFalse(self.run_check("jobqueue", "job_state_and_boundary",
                                        {**good, "tsconfig.json": subflag_weak}))
        self.assertFalse(self.run_check("jobqueue", "job_state_and_boundary",
                                        {**good, "tests/job.test.ts": "// empty\n"}))

    def test_jobqueue_check_does_not_mutate_workdir(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "jobqueue"
            shutil.copytree(EVALS / "files" / "jobqueue", work)
            (work / "src" / "job.ts").write_text(JOB_GOOD_INLINE, encoding="utf-8")
            (work / "src" / "render.ts").write_text(RENDER_NEVER, encoding="utf-8")
            before = sorted(
                (str(p.relative_to(work)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in work.rglob("*")
            )
            r = subprocess.run(
                [sys.executable, "-B", str(EVALS / "checks" / "job_state_and_boundary.py")],
                env={**os.environ, "EVAL_WORKDIR": str(work), "TSC": TSC, "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True, text=True, timeout=300,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            after = sorted(
                (str(p.relative_to(work)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in work.rglob("*")
            )
            self.assertEqual(after, before)


if __name__ == "__main__":
    unittest.main()
