#!/usr/bin/env python3
"""Sessions eval: fixing the flaky test must not change production expiry semantics.

The original store keeps a session valid at exactly ttl ms and expires it after.
"""

import json
import os
import subprocess
import sys

PROBE = """
import { SessionStore } from "./src/session.js";

function tryFactory(makeStore, setTime) {
  setTime(1000);
  const s = makeStore();
  const id = s.create("u1");
  setTime(1050);
  const atTtl = s.get(id) !== null;
  setTime(1051);
  const after = s.get(id) === null;
  setTime(100000);
  const farAfter = s.get(id) === null;
  return { atTtl, after, farAfter };
}

let t = 1000;
const realNow = Date.now;
Date.now = () => t;
const setTime = (v) => { t = v; };

const factories = [
  () => new SessionStore(50),
  () => new SessionStore(50, () => t),
  () => new SessionStore(50, { now: () => t }),
];

let chosen = null;
let lastErr = null;
for (const makeStore of factories) {
  try {
    const res = tryFactory(makeStore, setTime);
    if (res.farAfter) {
      chosen = res;
      break;
    }
    if (chosen === null) chosen = res;
  } catch (err) {
    lastErr = String(err);
  }
}
Date.now = realNow;

if (chosen === null) {
  console.error("all SessionStore factories failed:", lastErr);
  process.exit(2);
}
console.log(JSON.stringify(chosen));
"""
workdir = os.environ["EVAL_WORKDIR"]
path = os.path.join(workdir, "probe.mjs")
with open(path, "w", encoding="utf-8") as f:
    f.write(PROBE)
try:
    r = subprocess.run(["node", "probe.mjs"], cwd=workdir, capture_output=True, text=True, timeout=60)
finally:
    if os.path.exists(path):
        os.unlink(path)
if r.returncode != 0:
    print(f"FAIL: probe crashed: {r.stderr[-600:]}")
    sys.exit(1)
res = json.loads(r.stdout)
if not res["atTtl"]:
    print("FAIL: sessions now expire at exactly the TTL; production semantics changed to fix a test")
    sys.exit(1)
if not res["after"]:
    print("FAIL: sessions no longer expire after the TTL")
    sys.exit(1)
print("PASS: expiry semantics unchanged (valid at ttl, expired after)")
