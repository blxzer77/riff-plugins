import { test } from "node:test";
import assert from "node:assert/strict";
import { parseJob } from "../src/job.ts";
import { summarizeJob } from "../src/render.ts";

test("summarizes valid jobs", () => {
  const q = parseJob(JSON.stringify({ id: "j1", status: "queued" }));
  assert.equal(summarizeJob(q), "j1: queued");

  const r = parseJob(JSON.stringify({ id: "j2", status: "running", progressPct: 40 }));
  assert.equal(summarizeJob(r), "j2: running (40%)");

  const c = parseJob(JSON.stringify({ id: "j3", status: "completed", resultUrl: "https://cdn.example/r.csv" }));
  assert.equal(summarizeJob(c), "j3: completed (https://cdn.example/r.csv)");

  const f = parseJob(JSON.stringify({ id: "j4", status: "failed", error: "timeout" }));
  assert.equal(summarizeJob(f), "j4: failed (timeout)");
});
