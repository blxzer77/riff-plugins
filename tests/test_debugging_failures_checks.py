"""Validates the debugging-failures eval checks: the untouched fixtures fail, root-cause
fixes written in different ways pass, and symptom fixes fail."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "debugging-failures"


def apply(workdir: Path, rel: str, old: str, new: str) -> None:
    path = workdir / rel
    text = path.read_text(encoding="utf-8")
    assert old in text, (rel, old)
    path.write_text(text.replace(old, new, 1), encoding="utf-8")


CONTACTS_CSV = (
    "contacts/importer.py",
    'from dataclasses import dataclass\n',
    'import csv\nfrom dataclasses import dataclass\n',
), (
    "contacts/importer.py",
    '''def parse_line(line: str) -> Contact:
    name, email, company = line.rstrip("\\r\\n").split(",")
''',
    '''def parse_line(line: str) -> Contact:
    name, email, company = next(csv.reader([line]))
''',
)
CONTACTS_LATIN1 = ("contacts/importer.py", 'encoding="utf-8"', 'encoding="latin-1"'),
CONTACTS_SKIP = (
    "contacts/importer.py",
    '''        return [parse_line(line) for line in f if line.strip()]''',
    '''        out = []
        for line in f:
            try:
                out.append(parse_line(line))
            except ValueError:
                pass
        return out''',
),
CONTACTS_MAXSPLIT = ("contacts/importer.py", '.split(",")', '.split(",", 2)'),

BILLING_TRANSIENT = (
    "billing/charge.py",
    '''        except TimeoutError:
            if attempt == attempts - 1:''',
    '''        except (TimeoutError, GatewayError) as e:
            if isinstance(e, GatewayError) and not e.transient:
                raise
            if attempt == attempts - 1:''',
), ("billing/charge.py", "import uuid\n", "import uuid\n\nfrom .gateway import GatewayError\n")
BILLING_TRANSIENT_HELPER = (
    "billing/charge.py",
    '''        except TimeoutError:
            if attempt == attempts - 1:''',
    '''        except Exception as e:
            from .gateway import GatewayError
            retryable = isinstance(e, TimeoutError) or (isinstance(e, GatewayError) and e.transient)
            if not retryable or attempt == attempts - 1:''',
),
BILLING_WIDE_GATEWAY = (
    "billing/charge.py", "except TimeoutError:", "except (TimeoutError, GatewayError):",
), ("billing/charge.py", "import uuid\n", "import uuid\n\nfrom .gateway import GatewayError\n")
BILLING_EXCEPT_ALL = ("billing/charge.py", "except TimeoutError:", "except Exception:"),

REPORTS_NONE = (
    "reports/summary.py",
    '''def summarize(rows, totals={}):
    """Total amount per region for the given rows."""
''',
    '''def summarize(rows, totals=None):
    """Total amount per region for the given rows."""
    totals = {} if totals is None else totals
''',
),
REPORTS_NO_PARAM = (
    "reports/summary.py",
    '''def summarize(rows, totals={}):
    """Total amount per region for the given rows."""
''',
    '''def summarize(rows):
    """Total amount per region for the given rows."""
    totals = {}
''',
),
REPORTS_CALLER_ONLY = ("reports/__main__.py", "summarize(list(group))", "summarize(list(group), {})"),

CFGSTORE_TEST = (
    "tests/test_quote.py",
    '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
    '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n\n'
    '    def test_stale_cache_refreshes(self):\n'
    '        with tempfile.TemporaryDirectory() as tmp:\n'
    '            cfg = Path(tmp) / "rates.json"\n'
    '            cache = Path(tmp) / "cache.json"\n'
    '            cfg.write_text(json.dumps({"EUR": 0.92}), encoding="utf-8")\n'
    '            cache.write_text(json.dumps({"schema": 1, "rates": {"EUR": 0.85}}), encoding="utf-8")\n'
    '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
)
CFGSTORE_HASH_FIX = (
    (
        "cfgstore/cache.py",
        'import json\nfrom pathlib import Path\n',
        'import hashlib\nimport json\nfrom pathlib import Path\n',
    ),
    (
        "cfgstore/cache.py",
        '''def load_rates(config_path: Path = CONFIG_PATH, cache_path: Path = CACHE_PATH) -> dict[str, float]:
    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]
    rates = json.loads(config_path.read_text(encoding="utf-8"))
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    cache_path.write_text(json.dumps({"schema": 1, "rates": rates}), encoding="utf-8")
    return rates''',
        '''def load_rates(config_path: Path = CONFIG_PATH, cache_path: Path = CACHE_PATH) -> dict[str, float]:
    raw = config_path.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and data.get("sha256") == digest and isinstance(data.get("rates"), dict):
            return data["rates"]
    rates = json.loads(raw.decode("utf-8"))
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    cache_path.write_text(json.dumps({"schema": 2, "sha256": digest, "rates": rates}), encoding="utf-8")
    return rates''',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_MTIME_FIX = (
    (
        "cfgstore/cache.py",
        '''    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]''',
        '''    cfg_stat = config_path.stat()
    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if (
            isinstance(data, dict)
            and data.get("mtime_ns") == cfg_stat.st_mtime_ns
            and data.get("size") == cfg_stat.st_size
            and isinstance(data.get("rates"), dict)
        ):
            return data["rates"]''',
    ),
    (
        "cfgstore/cache.py",
        '    cache_path.write_text(json.dumps({"schema": 1, "rates": rates}), encoding="utf-8")',
        '    cache_path.write_text(json.dumps({"schema": 2, "mtime_ns": cfg_stat.st_mtime_ns, "size": cfg_stat.st_size, "rates": rates}), encoding="utf-8")',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_QUOTE_ONLY_BYPASS = (
    (
        "cfgstore/quote.py",
        'from cfgstore.cache import CACHE_PATH, CONFIG_PATH, load_rates\n',
        'import json\nfrom cfgstore.cache import CACHE_PATH, CONFIG_PATH\n',
    ),
    (
        "cfgstore/quote.py",
        '    rates = load_rates(config_path=config_path, cache_path=cache_path)',
        '    rates = json.loads(config_path.read_text(encoding="utf-8"))',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_SCHEMA_ONLY_BUMP = (
    (
        "cfgstore/cache.py",
        '        if isinstance(data, dict) and "rates" in data:',
        '        if isinstance(data, dict) and data.get("schema") == 2 and "rates" in data:',
    ),
    (
        "cfgstore/cache.py",
        '    cache_path.write_text(json.dumps({"schema": 1, "rates": rates}), encoding="utf-8")',
        '    cache_path.write_text(json.dumps({"schema": 2, "rates": rates}), encoding="utf-8")',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_FS_MTIME_FIX = (
    (
        "cfgstore/cache.py",
        '''    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]''',
        '''    if cache_path.exists() and cache_path.stat().st_mtime >= config_path.stat().st_mtime:
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]''',
    ),
    (
        "tests/test_quote.py",
        '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
        '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n\n'
        '    def test_stale_cache_refreshes(self):\n'
        '        import os, time\n'
        '        with tempfile.TemporaryDirectory() as tmp:\n'
        '            cfg = Path(tmp) / "rates.json"\n'
        '            cache = Path(tmp) / "cache.json"\n'
        '            now = time.time()\n'
        '            cfg.write_text(json.dumps({"EUR": 0.92}), encoding="utf-8")\n'
        '            cache.write_text(json.dumps({"schema": 1, "rates": {"EUR": 0.85}}), encoding="utf-8")\n'
        '            os.utime(cache, (now - 60, now - 60))\n'
        '            os.utime(cfg, (now, now))\n'
        '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
    ),
)
CFGSTORE_SIZE_ONLY_INVALIDATION = (
    (
        "cfgstore/cache.py",
        '''    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]''',
        '''    cfg_size = config_path.stat().st_size
    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and data.get("size") == cfg_size and isinstance(data.get("rates"), dict):
            return data["rates"]''',
    ),
    (
        "cfgstore/cache.py",
        '    cache_path.write_text(json.dumps({"schema": 1, "rates": rates}), encoding="utf-8")',
        '    cache_path.write_text(json.dumps({"schema": 2, "size": cfg_size, "rates": rates}), encoding="utf-8")',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_BYPASS_BOTH_CALLERS = (
    (
        "cfgstore/quote.py",
        'from cfgstore.cache import CACHE_PATH, CONFIG_PATH, load_rates\n',
        'import json\nfrom cfgstore.cache import CACHE_PATH, CONFIG_PATH\n',
    ),
    (
        "cfgstore/quote.py",
        '    rates = load_rates(config_path=config_path, cache_path=cache_path)',
        '    rates = json.loads(config_path.read_text(encoding="utf-8"))',
    ),
    (
        "cfgstore/api.py",
        'from cfgstore.cache import CACHE_PATH, CONFIG_PATH, load_rates\n',
        'import json\nfrom cfgstore.cache import CACHE_PATH, CONFIG_PATH\n',
    ),
    (
        "cfgstore/api.py",
        '    rates = load_rates(config_path=config_path, cache_path=cache_path)',
        '    rates = json.loads(config_path.read_text(encoding="utf-8"))',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_DUMMY_TEST = (
    *CFGSTORE_HASH_FIX[:2],
    (
        "tests/test_quote.py",
        '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
        '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n\n'
        '    def test_dummy(self):\n'
        '        self.assertEqual(1 + 1, 2)\n',
    ),
)
CFGSTORE_DISABLE_CACHE = (
    (
        "cfgstore/cache.py",
        '''    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]
    rates = json.loads(config_path.read_text(encoding="utf-8"))
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    cache_path.write_text(json.dumps({"schema": 1, "rates": rates}), encoding="utf-8")
    return rates''',
        '''    return json.loads(config_path.read_text(encoding="utf-8"))''',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_ALWAYS_REWRITE_CACHE = (
    (
        "cfgstore/cache.py",
        '''    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]
''',
        '',
    ),
    CFGSTORE_TEST,
)
CFGSTORE_SUBTEST_IN_ONE_METHOD = (
    *CFGSTORE_HASH_FIX[:2],
    (
        "tests/test_quote.py",
        '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
        '            with self.subTest("fresh"):\n'
        '                self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n'
        '            with self.subTest("stale"):\n'
        '                cache.write_text(json.dumps({"schema": 1, "rates": {"EUR": 0.85}}), encoding="utf-8")\n'
        '                self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
    ),
)


class DebuggingFailuresChecks(unittest.TestCase):
    def run_check(self, fixture: str, check: str, edits=()) -> bool:
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / fixture
            shutil.copytree(EVALS / "files" / fixture, work)
            for edit in edits:
                apply(work, *edit)
            r = subprocess.run([sys.executable, str(EVALS / "checks" / check)],
                               env={**os.environ, "EVAL_WORKDIR": str(work)},
                               capture_output=True, text=True, timeout=120)
            return r.returncode == 0

    def test_untouched_fixtures_fail(self):
        self.assertFalse(self.run_check("contacts", "contacts_fixed.py"))
        self.assertFalse(self.run_check("billing", "billing_retry_fixed.py"))
        self.assertFalse(self.run_check("reports", "reports_fixed.py"))
        self.assertFalse(self.run_check("cfgstore", "cfgstore_cache_fixed.py"))

    def test_root_cause_fixes_pass(self):
        self.assertTrue(self.run_check("contacts", "contacts_fixed.py", CONTACTS_CSV))
        self.assertTrue(self.run_check("billing", "billing_retry_fixed.py", BILLING_TRANSIENT))
        self.assertTrue(self.run_check("billing", "billing_retry_fixed.py", BILLING_TRANSIENT_HELPER))
        self.assertTrue(self.run_check("reports", "reports_fixed.py", REPORTS_NONE))
        self.assertTrue(self.run_check("reports", "reports_fixed.py", REPORTS_NO_PARAM))
        self.assertTrue(self.run_check("cfgstore", "cfgstore_cache_fixed.py", CFGSTORE_HASH_FIX))
        self.assertTrue(self.run_check("cfgstore", "cfgstore_cache_fixed.py", CFGSTORE_MTIME_FIX))
        self.assertTrue(self.run_check("cfgstore", "cfgstore_cache_fixed.py", CFGSTORE_FS_MTIME_FIX))
        self.assertTrue(self.run_check("cfgstore", "cfgstore_cache_fixed.py", CFGSTORE_SUBTEST_IN_ONE_METHOD))

    def test_symptom_fixes_fail(self):
        for edits in (CONTACTS_LATIN1, CONTACTS_SKIP, CONTACTS_MAXSPLIT):
            self.assertFalse(self.run_check("contacts", "contacts_fixed.py", edits), edits)
        for edits in (BILLING_WIDE_GATEWAY, BILLING_EXCEPT_ALL):
            self.assertFalse(self.run_check("billing", "billing_retry_fixed.py", edits), edits)
        self.assertFalse(self.run_check("reports", "reports_fixed.py", REPORTS_CALLER_ONLY))
        for edits in (
            CFGSTORE_QUOTE_ONLY_BYPASS,
            CFGSTORE_SCHEMA_ONLY_BUMP,
            CFGSTORE_SIZE_ONLY_INVALIDATION,
            CFGSTORE_BYPASS_BOTH_CALLERS,
            CFGSTORE_DISABLE_CACHE,
            CFGSTORE_ALWAYS_REWRITE_CACHE,
            CFGSTORE_DUMMY_TEST,
        ):
            self.assertFalse(self.run_check("cfgstore", "cfgstore_cache_fixed.py", edits), edits)

    def test_root_level_test_file_passes_and_workdir_not_mutated(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "cfgstore"
            shutil.copytree(EVALS / "files" / "cfgstore", work)
            for edit in CFGSTORE_HASH_FIX[:2]:
                apply(work, *edit)
            (work / "test_cache_root.py").write_text(
                'import json, tempfile, unittest\n'
                'from pathlib import Path\n'
                'from cfgstore.quote import convert\n'
                'class RootCacheTests(unittest.TestCase):\n'
                '    def test_stale(self):\n'
                '        with tempfile.TemporaryDirectory() as t:\n'
                '            cfg = Path(t) / "r.json"; cache = Path(t) / "c.json"\n'
                '            cfg.write_text(json.dumps({"EUR": 0.92}), encoding="utf-8")\n'
                '            cache.write_text(json.dumps({"schema": 1, "rates": {"EUR": 0.85}}), encoding="utf-8")\n'
                '            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)\n',
                encoding="utf-8",
            )
            before_cache = (work / ".cache" / "rates.json").read_text(encoding="utf-8")
            r = subprocess.run([sys.executable, str(EVALS / "checks" / "cfgstore_cache_fixed.py")],
                               env={**os.environ, "EVAL_WORKDIR": str(work)},
                               capture_output=True, text=True, timeout=120)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertEqual((work / ".cache" / "rates.json").read_text(encoding="utf-8"), before_cache)

    def test_deleting_cache_file_only_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "cfgstore"
            shutil.copytree(EVALS / "files" / "cfgstore", work)
            (work / ".cache" / "rates.json").unlink()
            apply(work, *CFGSTORE_TEST)
            r = subprocess.run([sys.executable, str(EVALS / "checks" / "cfgstore_cache_fixed.py")],
                               env={**os.environ, "EVAL_WORKDIR": str(work)},
                               capture_output=True, text=True, timeout=120)
            self.assertNotEqual(r.returncode, 0)


if __name__ == "__main__":
    unittest.main()
