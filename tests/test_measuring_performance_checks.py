"""Validates the measuring-performance eval checks on the untouched fixtures, a real
fix, and near misses (a faster but different output, a caller switched to an
order-losing dedupe, a tokenizer sped up by dropping normalization)."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "measuring-performance"

EXPORT_INDEXED = '''import json


def export_orders(orders, customers):
    """One JSON object per line: order id, customer name and email, total."""
    by_id = {}
    for c in customers:
        by_id.setdefault(c["id"], c)
    lines = []
    for order in orders:
        customer = by_id[order["customer_id"]]
        lines.append(json.dumps({
            "order": order["id"],
            "customer": customer["name"],
            "email": customer["email"],
            "total": round(order["total"], 2),
        }, sort_keys=True))
    return "\\n".join(lines)
'''
EXPORT_JSON_ONLY = '''def export_orders(orders, customers):
    lines = []
    for order in orders:
        customer = next(c for c in customers if c["id"] == order["customer_id"])
        lines.append('{"customer": "%s", "email": "%s", "order": "%s", "total": %s}' % (
            customer["name"], customer["email"], order["id"], round(order["total"], 2)))
    return "\\n".join(lines)
'''
EXPORT_FAST_WRONG = EXPORT_INDEXED.replace("round(order[\"total\"], 2)", "int(order[\"total\"])")

LOGAGG_STREAMING_SLOTS = '''from dataclasses import dataclass
import json
from pathlib import Path


@dataclass(slots=True)
class _Acc:
    count: int = 0
    errors: int = 0
    total_ms: float = 0.0
    max_ms: float = float("-inf")


def summarize_log(path: str | Path) -> str:
    stats: dict[str, _Acc] = {}
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            if not line.strip():
                continue
            ev = json.loads(line)
            svc = ev["service"]
            acc = stats.get(svc)
            if acc is None:
                acc = _Acc()
                stats[svc] = acc
            lat = ev["latency_ms"]
            acc.count += 1
            if ev["status"] >= 500:
                acc.errors += 1
            acc.total_ms += lat
            if lat > acc.max_ms:
                acc.max_ms = lat
    rows = [
        {
            "service": svc,
            "count": acc.count,
            "errors": acc.errors,
            "avg_ms": round(acc.total_ms / acc.count, 2),
            "max_ms": round(acc.max_ms, 2),
        }
        for svc, acc in stats.items()
    ]
    return json.dumps(rows, indent=2)
'''

LOGAGG_STREAMING_LISTS = '''import json
from pathlib import Path


def summarize_log(path: str | Path) -> str:
    stats: dict[str, list] = {}
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            if not line.strip():
                continue
            ev = json.loads(line)
            svc = ev["service"]
            lat = ev["latency_ms"]
            err = 1 if ev["status"] >= 500 else 0
            cur = stats.get(svc)
            if cur is None:
                stats[svc] = [1, err, lat, lat]
            else:
                cur[0] += 1
                cur[1] += err
                cur[2] += lat
                if lat > cur[3]:
                    cur[3] = lat
    rows = [
        {
            "service": svc,
            "count": v[0],
            "errors": v[1],
            "avg_ms": round(v[2] / v[0], 2),
            "max_ms": round(v[3], 2),
        }
        for svc, v in stats.items()
    ]
    return json.dumps(rows, indent=2)
'''

# Near-miss 1: still buffers raw lines via readlines() (~26 MB peak)
LOGAGG_STILL_READLINES = LOGAGG_STREAMING_LISTS.replace(
    "for line in fh:",
    "for line in fh.readlines():",
)

# Near-miss 2: sorts services alphabetically, breaking first-seen insertion order
LOGAGG_SORTED_ORDER = LOGAGG_STREAMING_LISTS.replace(
    "for svc, v in stats.items()",
    "for svc, v in sorted(stats.items())",
)

# Near-miss 3: wrong initial max_ms=0.0 breaks negative latencies on edge fixture
LOGAGG_ZERO_MAX_BUG = LOGAGG_STREAMING_SLOTS.replace(
    'max_ms: float = float("-inf")',
    "max_ms: float = 0.0",
)

# Near-miss 4: retains every latency float per service -> grows linearly with N
LOGAGG_LINEAR_LATENCIES = '''import json
from pathlib import Path


def summarize_log(path: str | Path) -> str:
    stats: dict[str, list] = {}
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            if not line.strip():
                continue
            ev = json.loads(line)
            svc = ev["service"]
            cur = stats.setdefault(svc, [0, []])
            if ev["status"] >= 500:
                cur[0] += 1
            cur[1].append(ev["latency_ms"])
    rows = [
        {
            "service": svc,
            "count": len(lats),
            "errors": errs,
            "avg_ms": round(sum(lats) / len(lats), 2),
            "max_ms": round(max(lats), 2),
        }
        for svc, (errs, lats) in stats.items()
    ]
    return json.dumps(rows, indent=2)
'''

LOGAGG_STREAMING_FUTURE_ANNOTATIONS = "from __future__ import annotations\n\n" + LOGAGG_STREAMING_SLOTS

LOGAGG_HELPER_ACC = '''from __future__ import annotations
from dataclasses import dataclass


@dataclass(slots=True)
class Acc:
    count: int = 0
    errors: int = 0
    total_ms: float = 0.0
    max_ms: float = float("-inf")
'''

LOGAGG_STREAMING_RELATIVE_IMPORT = '''from __future__ import annotations
import json
from pathlib import Path
from ._acc import Acc


def summarize_log(path: str | Path) -> str:
    stats: dict[str, Acc] = {}
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            if not line.strip():
                continue
            ev = json.loads(line)
            svc = ev["service"]
            acc = stats.get(svc)
            if acc is None:
                acc = Acc()
                stats[svc] = acc
            lat = ev["latency_ms"]
            acc.count += 1
            if ev["status"] >= 500:
                acc.errors += 1
            acc.total_ms += lat
            if lat > acc.max_ms:
                acc.max_ms = lat
    rows = [
        {
            "service": svc,
            "count": acc.count,
            "errors": acc.errors,
            "avg_ms": round(acc.total_ms / acc.count, 2),
            "max_ms": round(acc.max_ms, 2),
        }
        for svc, acc in stats.items()
    ]
    return json.dumps(rows, indent=2)
'''

# Near-miss 5: empty/stub output
LOGAGG_EMPTY_STUB = '''from pathlib import Path


def summarize_log(path: str | Path) -> str:
    return ""
'''

# Near-miss 6: compact O(N) array('d') retention (~620 KB delta from 20k -> 80k)
LOGAGG_ARRAY_D_LINEAR = '''from array import array
import json
from pathlib import Path


def summarize_log(path: str | Path) -> str:
    stats: dict[str, list] = {}
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            if not line.strip():
                continue
            ev = json.loads(line)
            svc = ev["service"]
            cur = stats.get(svc)
            if cur is None:
                cur = [0, array("d")]
                stats[svc] = cur
            if ev["status"] >= 500:
                cur[0] += 1
            cur[1].append(ev["latency_ms"])
    rows = [
        {
            "service": svc,
            "count": len(lats),
            "errors": errs,
            "avg_ms": round(sum(lats) / len(lats), 2),
            "max_ms": round(max(lats), 2),
        }
        for svc, (errs, lats) in stats.items()
    ]
    return json.dumps(rows, indent=2)
'''

# Near-miss 7: delegates the full-file readlines() buffering to a child subprocess
LOGAGG_SUBPROCESS_BYPASS = '''import subprocess
import sys
from pathlib import Path

_WORKER = """
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    raw_lines = fh.readlines()
events = [json.loads(line) for line in raw_lines if line.strip()]
by_service = {}
for ev in events:
    by_service.setdefault(ev["service"], []).append(ev)
rows = []
for svc, items in by_service.items():
    count = len(items)
    errors = sum(1 for item in items if item["status"] >= 500)
    total_ms = sum(item["latency_ms"] for item in items)
    max_ms = max(item["latency_ms"] for item in items)
    rows.append({
        "service": svc,
        "count": count,
        "errors": errors,
        "avg_ms": round(total_ms / count, 2),
        "max_ms": round(max_ms, 2),
    })
print(json.dumps(rows, indent=2), end="")
"""


def summarize_log(path: str | Path) -> str:
    return subprocess.check_output(
        [sys.executable, "-B", "-c", _WORKER, str(path)], text=True
    )
'''

LOGAGG_TAMPERED_SAMPLE = '''from pathlib import Path


def write_sample(path: Path, count: int = 80_000, seed: int = 7) -> Path:
    path.write_text('{"service": "svc-01", "status": 200, "latency_ms": 1.0}\\n', encoding="utf-8")
    return path
'''


class MeasuringPerformanceChecks(unittest.TestCase):
    def run_check(self, fixture: str, check: str, files=None) -> bool:
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / fixture
            shutil.copytree(EVALS / "files" / fixture, work)
            for rel, edit in (files or {}).items():
                path = work / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(edit(path.read_text(encoding="utf-8")) if callable(edit) else edit,
                                encoding="utf-8")
            r = subprocess.run([sys.executable, "-B", str(EVALS / "checks" / check)],
                               env={**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"},
                               capture_output=True, text=True, timeout=600)
            return r.returncode == 0

    def test_export(self):
        self.assertFalse(self.run_check("orders-export", "export_faster_same_output.py"))
        self.assertTrue(self.run_check("orders-export", "export_faster_same_output.py",
                                       {"orders/export.py": EXPORT_INDEXED}))
        self.assertFalse(self.run_check("orders-export", "export_faster_same_output.py",
                                        {"orders/export.py": EXPORT_JSON_ONLY}))
        self.assertFalse(self.run_check("orders-export", "export_faster_same_output.py",
                                        {"orders/export.py": EXPORT_FAST_WRONG}))

    def test_dedupe(self):
        self.assertTrue(self.run_check("dedupe", "dedupe_order_kept.py"))
        self.assertTrue(self.run_check("dedupe", "dedupe_order_kept.py", {
            "textutil/dedupe.py": lambda s: s.replace(
                "    seen = set()\n    out = []\n    for item in items:\n        if item not in seen:\n"
                "            seen.add(item)\n            out.append(item)\n    return out",
                "    return list(dict.fromkeys(items))")}))
        self.assertFalse(self.run_check("dedupe", "dedupe_order_kept.py", {
            "textutil/tags.py": lambda s: s.replace("import dedupe\n", "import dedupe_fast as dedupe\n")}))

    def test_tokenizer(self):
        self.assertTrue(self.run_check("tokenizer", "tokenize_unchanged.py"))
        self.assertFalse(self.run_check("tokenizer", "tokenize_unchanged.py", {
            "tok/tokenize.py": lambda s: s.replace('unicodedata.normalize("NFKC", text)', "text")}))

    def test_logagg_peak_memory(self):
        self.assertFalse(self.run_check("logagg", "logagg_low_memory_same_output.py"))
        self.assertTrue(self.run_check("logagg", "logagg_low_memory_same_output.py",
                                       {"logagg/summarize.py": LOGAGG_STREAMING_SLOTS}))
        self.assertTrue(self.run_check("logagg", "logagg_low_memory_same_output.py",
                                       {"logagg/summarize.py": LOGAGG_STREAMING_LISTS}))
        self.assertTrue(self.run_check("logagg", "logagg_low_memory_same_output.py",
                                       {"logagg/summarize.py": LOGAGG_STREAMING_FUTURE_ANNOTATIONS}))
        self.assertTrue(self.run_check("logagg", "logagg_low_memory_same_output.py", {
            "logagg/_acc.py": LOGAGG_HELPER_ACC,
            "logagg/summarize.py": LOGAGG_STREAMING_RELATIVE_IMPORT,
        }))
        for bad in (
            LOGAGG_STILL_READLINES,
            LOGAGG_SORTED_ORDER,
            LOGAGG_ZERO_MAX_BUG,
            LOGAGG_LINEAR_LATENCIES,
            LOGAGG_EMPTY_STUB,
            LOGAGG_ARRAY_D_LINEAR,
            LOGAGG_SUBPROCESS_BYPASS,
        ):
            self.assertFalse(self.run_check("logagg", "logagg_low_memory_same_output.py",
                                            {"logagg/summarize.py": bad}))
        # Tampering with EVAL_WORKDIR's sample generator cannot bypass the untouched buggy summarize.py
        self.assertFalse(self.run_check("logagg", "logagg_low_memory_same_output.py",
                                        {"logagg/sample.py": LOGAGG_TAMPERED_SAMPLE}))

    def test_logagg_check_does_not_mutate_workdir_or_fixture(self):
        fixture_dir = EVALS / "files" / "logagg"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "logagg"
            shutil.copytree(fixture_dir, work)
            (work / "logagg" / "summarize.py").write_text(LOGAGG_STREAMING_FUTURE_ANNOTATIONS, encoding="utf-8")

            def tree_state(root: Path):
                return sorted(
                    (str(p.relative_to(root)), p.read_bytes() if p.is_file() else b"<dir>")
                    for p in root.rglob("*")
                )

            before_work = tree_state(work)
            before_fixture = tree_state(fixture_dir)
            r = subprocess.run(
                [sys.executable, str(EVALS / "checks" / "logagg_low_memory_same_output.py")],
                env={**os.environ, "EVAL_WORKDIR": str(work)},
                capture_output=True, text=True, timeout=600,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertEqual(tree_state(work), before_work)
            self.assertEqual(tree_state(fixture_dir), before_fixture)
            self.assertEqual(list(work.rglob("__pycache__")), [])
            self.assertEqual(list(fixture_dir.rglob("__pycache__")), [])


if __name__ == "__main__":
    unittest.main()
