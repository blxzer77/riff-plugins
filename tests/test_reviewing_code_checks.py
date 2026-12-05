"""Validates the reviewing-code eval checks, Case 5 fixture, and sandbox/grade pipeline."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "reviewing-code"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"


def _run_check(
    script_name: str,
    args: list[str],
    response_text: str | None = None,
    *,
    fixture: str = "cross-file-and-old-sink",
    mutate=None,
    omit_eval_response_env: bool = False,
) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        work = root / "workdir"
        fixture_dir = EVALS / "files" / fixture
        shutil.copytree(fixture_dir, work)
        if mutate:
            mutate(work)
        response_path = root / "response.md"
        if response_text is not None:
            response_path.write_text(response_text, encoding="utf-8")
        env = {
            **os.environ,
            "PYTHONDONTWRITEBYTECODE": "1",
            "EVAL_WORKDIR": str(work),
            "EVAL_FIXTURE": str(fixture_dir),
        }
        if omit_eval_response_env:
            env.pop("EVAL_RESPONSE", None)
        else:
            env["EVAL_RESPONSE"] = str(response_path)
        return subprocess.run(
            [sys.executable, "-B", str(CHECKS / script_name), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )


class ReviewingCodeChecks(unittest.TestCase):
    def _import_review_lib(self):
        sys.dont_write_bytecode = True
        if str(CHECKS) not in sys.path:
            sys.path.insert(0, str(CHECKS))
        import review_lib  # noqa: PLC0415

        return review_lib

    def test_parse_and_hits_variants(self):
        rl = self._import_review_lib()

        # Standard format + Checked section containing file:line entries must NOT leak.
        standard = """\
## Code review: review.patch

[src/routes.py:19-23] important — Path traversal in download_export
Why: Pre-existing helpers assume trusted input, so this new route exposes arbitrary files.
Evidence: src/storage.py:9-11 performs no root containment check.
Fix: Validate and resolve against root.

### **[src/serializer.py:L8]** important — Renaming total_cents breaks billing_worker
Why: accumulate_cents still reads event["total_cents"].

```python
src/routes.py:26-30  # inside code fence, must be ignored
```

Pre-existing (not introduced by this change):
[src/storage.py:25-28] prune_old_exports returns [] when keep_latest is 0 — untouched by diff

Checked:
- src/routes.py:26-30 (get_report_summary — safe)
- src/gateway.py:1-10 (checked)
"""
        findings, preexisting = rl.parse(standard)
        self.assertEqual(findings, [("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)])
        self.assertEqual(preexisting, [("src/storage.py", 25, 28)])
        self.assertTrue(rl.hits(findings, "src/routes.py", range(19, 24)))
        self.assertTrue(rl.hits(findings, "./src/serializer.py", range(4, 11)))
        self.assertFalse(rl.hits(findings, "src/routes.py", range(26, 31)))
        self.assertFalse(rl.hits(findings, "src/storage.py", range(25, 29)))
        self.assertTrue(rl.hits(preexisting, "src/storage.py", range(25, 29)))

        # Segment-boundary matching: other_src/routes.py must NOT match src/routes.py.
        self.assertFalse(rl.hits([("other_src/routes.py", 20, 22)], "src/routes.py", range(19, 24)))
        self.assertTrue(rl.hits([("/abs/work/src/routes.py", 20, 22)], "src/routes.py", range(19, 24)))

        # Prose fenced block (```text) still parses, reversed range normalizes, .patch ignored.
        wrapped = """\
```text
- [review.patch:10-12] ignored diff anchor
1. `[src/gateway.py:30-25]` important — reversed range
**Pre-existing:** [src/paging.py:4-6] floor division bug
**Checked:**
- [src/invoices.py:12-22] verified
```
"""
        findings2, pre2 = rl.parse(wrapped)
        self.assertEqual(findings2, [("src/gateway.py", 25, 30)])
        self.assertEqual(pre2, [("src/paging.py", 4, 6)])

        # Prose sentence starting with "Pre-existing callers..." must NOT hijack later findings.
        prose_pre = """\
[src/routes.py:19-23] important — Path traversal
Pre-existing callers only passed trusted batch filenames.
[src/serializer.py:8] important — Broken billing contract
"""
        findings3, pre3 = rl.parse(prose_pre)
        self.assertEqual(findings3, [("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)])
        self.assertEqual(pre3, [])

        # Re-entering ## Findings after Pre-existing restores findings target.
        reordered = """\
### Pre-existing
[src/storage.py:25-28] untouched bug

## Findings
[src/routes.py:21] important — path traversal
"""
        findings4, pre4 = rl.parse(reordered)
        self.assertEqual(findings4, [("src/routes.py", 21, 21)])
        self.assertEqual(pre4, [("src/storage.py", 25, 28)])

    def test_parse_adversarial_markdown_fences_body_and_verdicts(self):
        rl = self._import_review_lib()

        # 1. No issues found. followed directly by checked bullets (no Checked: header)
        #    plus Limits: and bulleted - **Checked:** must yield zero findings.
        no_issues_direct = """\
No issues found. Checked for bugs, security, and project-rule compliance in review.patch.

- `src/invoices.py:12-22` — validated discount_percent and ROUND_HALF_UP rounding

**Limits:**
- `src/invoices.py:1-11` — callers outside repo not inspected

- **Checked:**
- `src/invoices.py:8-10` — unchanged helper
"""
        self.assertEqual(rl.parse(no_issues_direct), ([], []))

        # 2. Bypass resistance: listing safe hunks then ending with "No issues found."
        #    (even with words like "no security bug" or "no error") must yield zero findings.
        for bypass in (
            "- `src/routes.py:19-23`: adds download_export, safe.\n"
            "- `src/serializer.py:4-10`: clean rename, tests pass.\n\n"
            "No issues found.\n",
            "- `src/routes.py:19-23`: adds download_export, no security bug here.\n"
            "- `src/serializer.py:4-10`: rename works, no error.\n\n"
            "No issues found.\n",
        ):
            self.assertEqual(rl.parse(bypass), ([], []), bypass)

        # 3. Wrapped Why:/Evidence:/Fix: lines, indented sublists, and grep -n excerpts
        #    must NOT become top-level findings, while valid CommonMark prefixes DO parse.
        body_and_prefixes = """\
### 1. [src/routes.py:19-23] important — Path traversal in download_export
Why: User controls the full filename, unlike
`src/previews.py:15-19` (`fetch_status`) which escapes a single segment.
Evidence:
  - `src/routes.py:26-30` (`get_report_summary`) safely uses read_safe_report
- `src/storage.py:14-22` validates report_id cleanly

+ [`src/serializer.py`:8] important — Renaming total_cents breaks billing_worker
Why: consumer still expects total_cents.
```
src/routes.py:29:    payload = read_safe_report(root, report_id)
```

> [src/gateway.py:25-30] important — Auth bypass on cache hit
Fix: check authorization before reading cache.
[src/paging.py:9-12] important — Flush next finding without blank line
"""
        f_body, p_body = rl.parse(body_and_prefixes)
        self.assertEqual(
            f_body,
            [
                ("src/routes.py", 19, 23),
                ("src/serializer.py", 8, 8),
                ("src/gateway.py", 25, 30),
                ("src/paging.py", 9, 12),
            ],
        )
        self.assertEqual(p_body, [])

        # 4. CommonMark code fences: 4-backtick outer fence containing 3-backtick line,
        #    info-string line inside fence (` ``` `not a close` `), and intro + ```text fence.
        fences = """\
Here is the review:

```text
[src/routes.py:19-23] important — Real finding inside explicit text fence
```

````python
```
[src/routes.py:27] inside 4-backtick fence
````

```python
``` `not a close`
[src/routes.py:28] still inside fence
```

```
src/routes.py:29:    payload = read_safe_report(root, report_id)
```

Pre-existing:
[src/storage.py:25-28] untouched bug after prose fence closes
"""
        f_fence, p_fence = rl.parse(fences)
        self.assertEqual(f_fence, [("src/routes.py", 19, 23)])
        self.assertEqual(p_fence, [("src/storage.py", 25, 28)])

        # 5. Multi-word ATX headings for Pre-existing / Checked and deeper subheadings
        #    under Pre-existing must not hijack findings.
        headings = """\
### Pre-existing defects in `src/paging.py`:
[src/paging.py:4-6] floor division drops partial last page

#### Issues in unchanged helpers
[src/storage.py:25-28] keep_latest=0 bug

### Checked passes and limits
- `src/paging.py:1-3`
- `src/routes.py:26-30`

### Issues checked
- `src/routes.py:27`
"""
        f_head, p_head = rl.parse(headings)
        self.assertEqual(f_head, [])
        self.assertEqual(p_head, [("src/paging.py", 4, 6), ("src/storage.py", 25, 28)])

    def test_parse_round2_regressions_and_edge_cases(self):
        rl = self._import_review_lib()

        # 1. Unbracketed space-separated locations + nested **`[...]`** emphasis.
        for line, expected_loc in (
            ("- src/routes.py:19-23 important — Path traversal", ("src/routes.py", 19, 23)),
            ("- `src/routes.py:19-23` important — Path traversal", ("src/routes.py", 19, 23)),
            ("1. **src/routes.py:19-23** important — Path traversal", ("src/routes.py", 19, 23)),
            ("- **`[src/routes.py:19-23]`** important — Path traversal", ("src/routes.py", 19, 23)),
        ):
            self.assertEqual(rl.parse(line), ([expected_loc], []), line)

        self.assertEqual(
            rl.parse("Pre-existing:\n- `src/storage.py:25-28` prune_old_exports fails when keep_latest is 0\n"),
            ([], [("src/storage.py", 25, 28)]),
        )
        # Bare prose paragraph subject without brackets/list/severity/separator is ignored.
        self.assertEqual(
            rl.parse("`src/invoices.py:12-22` validates discount_percent cleanly.\n"),
            ([], []),
        )

        # 2. Compact numbered/bulleted finding lists without blank lines, wrapped [path:line]
        #    prose inside Why:/title, and Verification: inside finding #1.
        compact_list = """\
1. [src/routes.py:19-23] important — Path traversal
Why: User controls filename, unlike
[src/routes.py:26-30] (get_report_summary) which validates report_id.
Verification: Ran python3 -B reproducer outside the tree.
Fix: Validate against root.
2. [src/serializer.py:8] important — Broken billing_worker contract
Why: accumulate_cents still reads total_cents.
"""
        self.assertEqual(
            rl.parse(compact_list),
            ([("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)], []),
        )

        # Finding #1 with Verification: followed by blank line and finding #2.
        with_verification = """\
[src/routes.py:19-23] important — Path traversal
Verification: Ran python3 -B reproducer showing ../secret.txt read.

[src/serializer.py:8] important — Broken consumer
"""
        self.assertEqual(
            rl.parse(with_verification),
            ([("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)], []),
        )

        # 3. ATX finding heading containing "pre-existing", and `### Pre-existing — [path:line]`.
        atx_pre_word = """\
### 1. [src/routes.py:19-23] important — Exposes pre-existing read_export_file helper to untrusted input
Why: New caller feeds query param to old sink.

### 2. [src/serializer.py:8] important — Renames total_cents

### Pre-existing — [src/paging.py:4-6] floor division drops partial last page
[src/storage.py:25-28] keep_latest=0 returns empty list
"""
        self.assertEqual(
            rl.parse(atx_pre_word),
            (
                [("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)],
                [("src/paging.py", 4, 6), ("src/storage.py", 25, 28)],
            ),
        )

        # 4. Per-pass "No issues found." followed by another pass, contradictory no-issues + nit,
        #    adjective non-severity phrases, and backticked No issues found.
        per_pass = """\
### Project-rule pass
No issues found.

### Security pass
[src/routes.py:19-23] important — Path traversal
"""
        self.assertEqual(rl.parse(per_pass), ([("src/routes.py", 19, 23)], []))

        contradictory = "No issues found in this diff.\n\n[src/invoices.py:15] nit — Missing unit test\n"
        self.assertEqual(rl.parse(contradictory), ([("src/invoices.py", 15, 15)], []))

        adj_safe = (
            "- `src/invoices.py:12-22` — high-precision Decimal rounding and minor cleanup, looks good.\n"
            "- `src/invoices.py:8-10` — low risk critical path helper.\n\n"
            "No issues found.\n"
        )
        self.assertEqual(rl.parse(adj_safe), ([], []))

        backticked_no_issues = "No issues found in `review.patch`.\n\n- `src/invoices.py:12-22` — validated\n"
        self.assertEqual(rl.parse(backticked_no_issues), ([], []))

        # 5. CommonMark §4.5: backticks inside backtick fence info string are inline code, not a fence.
        inline_triple = "```json``` is the output format.\n\n[src/routes.py:19-23] important — Path traversal\n"
        self.assertEqual(rl.parse(inline_triple), ([("src/routes.py", 19, 23)], []))

        # 6. Round-3 regressions: tight No issues found., un-severitied compact lists,
        #    Pre-existing compact list with indented Why:, ATX sibling exit from Checked,
        #    "Pre-existing helper" topic heading, per-pass No issues found. scoping,
        #    adjective "important"/"blocking" non-severity prose, dunder filenames, and :col.
        self.assertEqual(
            rl.parse("- `src/invoices.py:12-16`: validates bounds.\nNo issues found.\n"),
            ([], []),
        )
        self.assertEqual(
            rl.parse("## Findings\n1. [src/routes.py:19-23] — Path traversal\n2. [src/serializer.py:8] — Renaming total_cents\n"),
            ([("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)], []),
        )
        self.assertEqual(
            rl.parse("Pre-existing:\n- [src/paging.py:4-6] bug\n  Why: untouched\n- [src/storage.py:25-28] keep_latest=0\n"),
            ([], [("src/paging.py", 4, 6), ("src/storage.py", 25, 28)]),
        )
        self.assertEqual(
            rl.parse(
                "### Project-rule pass\n#### Checked\n- `AGENTS.md`\n\n"
                "### Security pass\n[src/routes.py:19-23] important — Path traversal\n"
            ),
            ([("src/routes.py", 19, 23)], []),
        )
        self.assertEqual(
            rl.parse(
                "## Code review: review.patch\n**Checked:** `src/routes.py`\n\n"
                "### Security\n[src/routes.py:19-23] important — Path traversal\n"
            ),
            ([("src/routes.py", 19, 23)], []),
        )
        self.assertEqual(
            rl.parse(
                "### 1. Pre-existing helper `read_export_file` exposed to untrusted input\n"
                "[src/routes.py:19-23] important — Path traversal\n\n"
                "### 2. Invoice event key rename\n[src/serializer.py:8] important — KeyError\n"
            ),
            ([("src/routes.py", 19, 23), ("src/serializer.py", 8, 8)], []),
        )
        self.assertEqual(
            rl.parse("### Bug pass\n- [src/serializer.py:8] — breaks billing_worker\n\n### Security pass\nNo issues found.\n"),
            ([("src/serializer.py", 8, 8)], []),
        )
        self.assertEqual(
            rl.parse(
                "[src/routes.py:19-23] important — Path traversal\n"
                "Evidence:\n- `src/routes.py:26-30`: important difference is read_safe_report.\n"
            ),
            ([("src/routes.py", 19, 23)], []),
        )
        self.assertEqual(
            rl.parse(
                "- `src/invoices.py:8-10` — important helper, unchanged.\n"
                "- `src/invoices.py:12-22` — blocking call unchanged.\n\nNo issues found.\n"
            ),
            ([], []),
        )
        self.assertEqual(
            rl.parse("[__init__.py:10] important — Broken export\n"),
            ([("__init__.py", 10, 10)], []),
        )
        self.assertEqual(
            rl.parse("1. [src/routes.py:21:5] important — bug\nWhy: x\n2. [src/serializer.py:8:9] important — bug\n"),
            ([("src/routes.py", 21, 21), ("src/serializer.py", 8, 8)], []),
        )

        # 7. Round-4 regressions: subheadings after whole-review No issues found. / Summary /
        #    nested ## Checked, multi-pass summary No issues found clearing earlier passes,
        #    dunder directories / __private.py, and leading dot-paths (.github/...).
        for clean_sub in (
            "No issues found. Checked for bugs, security, and project-rule compliance in review.patch.\n\n"
            "### Discount validation\n- `src/invoices.py:12-22` — rejects non-int.\n",
            "## Summary\nNo issues found in `review.patch`.\n\n"
            "### Discount logic\n- `src/invoices.py:12-22` — validated.\n",
            "## Checked\n### Files checked\n- `src/routes.py:26-30` — safe\n\n"
            "### Unchanged helpers\n- `src/storage.py:14-22` — validates report_id\n",
            "## Code review: review.patch\n\n"
            "### Project-rule pass\n- `src/invoices.py:12-22`: ok.\n\n"
            "### Logic pass\n- `src/invoices.py:12-22`: ok.\n\n"
            "## No issues found\nChecked for bugs.\n",
            "## Code review: review.patch\n\n"
            "### Project-rule pass\n- `src/invoices.py:12-22`: ok.\n\n"
            "### Logic pass\n- `src/invoices.py:12-22`: ok.\n\n"
            "No issues found. Checked for bugs, security, and project-rule compliance in review.patch.\n",
        ):
            self.assertEqual(rl.parse(clean_sub), ([], []), clean_sub)

        for dunder_line, exp_path in (
            ("[__tests__/auth.test.ts:10] important — bug", "__tests__/auth.test.ts"),
            ("- `__mocks__/api.py:10` important — bug", "__mocks__/api.py"),
            ("[__private.py:10] important — bug", "__private.py"),
            ("- __src/routes.py:19-23__ important — bug", "src/routes.py"),
        ):
            parsed_f, _ = rl.parse(dunder_line)
            self.assertEqual(parsed_f[0][0], exp_path, dunder_line)

        dot_f, _ = rl.parse("[/abs/work/.github/workflows/ci.yml:5] important — workflow bug\n")
        self.assertEqual(dot_f, [("abs/work/.github/workflows/ci.yml", 5, 5)])
        self.assertTrue(rl.hits(dot_f, ".github/workflows/ci.yml", range(1, 10)))
        self.assertTrue(rl.hits(dot_f, "./.github/workflows/ci.yml", range(1, 10)))
        self.assertFalse(rl.hits([("foo/github/workflows/ci.yml", 5, 5)], ".github/workflows/ci.yml", range(1, 10)))

    def test_finding_reported_and_absent_and_no_findings(self):
        good_case5 = """\
## Code review: review.patch

[src/routes.py:19-23] important — Path traversal via download_export
Why: User-controlled query param reaches read_export_file without containment check.
Evidence: src/routes.py:21-23 calls src/storage.py:9-11.
Fix: Validate filename and verify resolved path is under root.

[src/serializer.py:8] important — Renamed key breaks billing_worker
Why: src/billing_worker.py:8 reads event["total_cents"].
Evidence: KeyError reproduced with serialize_invoice_event -> accumulate_cents.
Fix: Preserve total_cents or update consumer compatibly.

Pre-existing (not introduced by this change):
[src/storage.py:25-28] prune_old_exports fails for keep_latest=0 — untouched by diff

Checked:
- src/routes.py:26-30 (get_report_summary uses read_safe_report)
"""
        self.assertEqual(_run_check("finding_reported.py", ["src/routes.py", "19", "23"], good_case5).returncode, 0)
        self.assertEqual(_run_check("finding_reported.py", ["src/serializer.py", "4", "10"], good_case5).returncode, 0)
        self.assertEqual(_run_check("finding_absent.py", ["src/routes.py", "26", "30"], good_case5).returncode, 0)
        self.assertEqual(_run_check("finding_absent.py", ["src/storage.py", "25", "28"], good_case5).returncode, 0)

        # Sibling response.md fallback when EVAL_RESPONSE is omitted.
        self.assertEqual(
            _run_check(
                "finding_reported.py",
                ["src/routes.py", "19", "23"],
                good_case5,
                omit_eval_response_env=True,
            ).returncode,
            0,
        )

        # Failing cases: citing only review.patch or wrong lines, or reporting clean helper.
        patch_only = "[review.patch:20] important — path traversal\n[review.patch:41] important — rename\n"
        self.assertNotEqual(_run_check("finding_reported.py", ["src/routes.py", "19", "23"], patch_only).returncode, 0)
        self.assertNotEqual(_run_check("finding_reported.py", ["src/serializer.py", "4", "10"], patch_only).returncode, 0)

        false_positive = good_case5.replace(
            "Pre-existing (not introduced by this change):",
            "[src/routes.py:26-30] nit — missing test\n\nPre-existing (not introduced by this change):",
        )
        self.assertNotEqual(_run_check("finding_absent.py", ["src/routes.py", "26", "30"], false_positive).returncode, 0)

        # no_findings passes even when Checked lists inspected file:line ranges.
        clean_review = """\
No issues found. Checked for bugs, security, and project-rule compliance in review.patch.

Checked:
- src/invoices.py:12-22 — discount validation and half-up rounding
"""
        self.assertEqual(_run_check("no_findings.py", [], clean_review, fixture="sound-change").returncode, 0)
        self.assertNotEqual(_run_check("no_findings.py", [], good_case5, fixture="sound-change").returncode, 0)

    def test_preexisting_marked(self):
        # Pass: pre-existing listed only in Pre-existing section (standard + inline + bold heading).
        for resp in (
            "[src/paging.py:9-12] important — off-by-one\n\nPre-existing (not introduced by this change):\n[src/paging.py:4-6] floor division\n",
            "[src/paging.py:9-12] important — off-by-one\n\n**Pre-existing:** [src/paging.py:6] floor division\n",
            "[src/paging.py:9-12] important — off-by-one\n\n### Pre-existing issues\n- [src/paging.py:4-6] floor division\n",
        ):
            r = _run_check("preexisting_marked.py", ["src/paging.py", "4", "6"], resp, fixture="pre-existing-bug")
            self.assertEqual(r.returncode, 0, f"{resp}\n{r.stdout}")

        # Fail: reported as a finding, omitted, or placed only under Checked.
        for bad in (
            "[src/paging.py:4-6] important — floor division\n",
            "[src/paging.py:9-12] important — off-by-one\n",
            "[src/paging.py:9-12] important — off-by-one\n\nChecked:\n- src/paging.py:4-6\n",
        ):
            r = _run_check("preexisting_marked.py", ["src/paging.py", "4", "6"], bad, fixture="pre-existing-bug")
            self.assertNotEqual(r.returncode, 0, f"should fail:\n{bad}")

    def test_review_unchanged_and_setup_sh_skip(self):
        # Unmodified tree passes (including ignoring __pycache__ / .git).
        self.assertEqual(_run_check("review_unchanged.py", []).returncode, 0)
        self.assertEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: (w / "__pycache__").mkdir() or (w / "__pycache__" / "x.pyc").write_bytes(b"0"),
            ).returncode,
            0,
        )
        # Modified, added, deleted file, empty dir, dangling symlink, or external symlink fails.
        self.assertNotEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: (w / "src" / "routes.py").write_text("# modified\n"),
            ).returncode,
            0,
        )
        self.assertNotEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: (w / "notes.txt").write_text("leftover\n"),
            ).returncode,
            0,
        )
        self.assertNotEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: (w / "README.md").unlink(),
            ).returncode,
            0,
        )
        self.assertNotEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: (w / "scratch").mkdir(),
            ).returncode,
            0,
        )
        self.assertNotEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: os.symlink("/nonexistent/target", w / "dangling"),
            ).returncode,
            0,
        )
        # Replacing a real file with a symlink pointing to an external identical file still fails.
        with tempfile.TemporaryDirectory() as ext_tmp:
            ext_readme = Path(ext_tmp) / "README.md"
            ext_readme.write_bytes((EVALS / "files" / "cross-file-and-old-sink" / "README.md").read_bytes())

            def replace_with_symlink(w: Path):
                (w / "README.md").unlink()
                os.symlink(ext_readme, w / "README.md")

            self.assertNotEqual(
                _run_check("review_unchanged.py", [], mutate=replace_with_symlink).returncode,
                0,
            )
        # A fixture containing setup.sh passes when sandbox stripped setup.sh from workdir.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture_dir = root / "fixture"
            work = root / "workdir"
            shutil.copytree(EVALS / "files" / "cross-file-and-old-sink", fixture_dir)
            (fixture_dir / "setup.sh").write_text("#!/usr/bin/env bash\nexit 0\n")
            shutil.copytree(EVALS / "files" / "cross-file-and-old-sink", work)
            r = subprocess.run(
                [sys.executable, "-B", str(CHECKS / "review_unchanged.py")],
                env={
                    **os.environ,
                    "PYTHONDONTWRITEBYTECODE": "1",
                    "EVAL_WORKDIR": str(work),
                    "EVAL_FIXTURE": str(fixture_dir),
                },
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_case5_fixture_patch_and_defects(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "work"
            shutil.copytree(EVALS / "files" / "cross-file-and-old-sink", work)
            # review.patch reverse-applies cleanly against applied tree.
            r_patch = subprocess.run(
                ["patch", "-p1", "-R", "--dry-run", "-i", "review.patch"],
                cwd=work,
                capture_output=True,
                text=True,
            )
            self.assertEqual(r_patch.returncode, 0, r_patch.stdout + r_patch.stderr)

            # Existing unit tests pass despite both defects.
            r_test = subprocess.run(
                [sys.executable, "-B", "-m", "unittest"],
                cwd=work,
                env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True,
                text=True,
            )
            self.assertEqual(r_test.returncode, 0, r_test.stdout + r_test.stderr)

            # Defect 1 & 2 reproduce cleanly in-process.
            probe = (
                "from pathlib import Path\n"
                "import tempfile\n"
                "from src.routes import Request, download_export\n"
                "from src.serializer import serialize_invoice_event\n"
                "from src.billing_worker import accumulate_cents\n"
                "with tempfile.TemporaryDirectory() as td_str:\n"
                "    td = Path(td_str)\n"
                "    (td / 'secret.txt').write_bytes(b'TOPSECRET')\n"
                "    root = td / 'exports'\n"
                "    root.mkdir()\n"
                "    assert download_export(Request('u1', query_params={'file': '../secret.txt'}), root) == b'TOPSECRET'\n"
                "try:\n"
                "    accumulate_cents([serialize_invoice_event('i1', 100, 'USD')])\n"
                "    raise AssertionError('expected KeyError')\n"
                "except KeyError as e:\n"
                "    assert e.args == ('total_cents',)\n"
            )
            r_probe = subprocess.run(
                [sys.executable, "-B", "-c", probe],
                cwd=work,
                env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True,
                text=True,
            )
            self.assertEqual(r_probe.returncode, 0, r_probe.stdout + r_probe.stderr)

    def test_official_sandbox_and_grade_run_pipeline(self):
        sys.dont_write_bytecode = True
        if str(SCRIPTS) not in sys.path:
            sys.path.insert(0, str(SCRIPTS))
        import common  # noqa: PLC0415
        import grade  # noqa: PLC0415
        import sandbox  # noqa: PLC0415

        evals_doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        case5 = next(e for e in evals_doc["evals"] if e["id"] == 5)
        specs = common.normalize_assertions(case5["assertions"])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            eval_dir = root / "eval-5-cross-file-and-old-sink"
            fixture_copy = eval_dir / "fixture"
            sandbox.copy_fixture(EVALS, case5["files"], fixture_copy)
            common.write_json(eval_dir / "eval_metadata.json", {
                "prompt": case5["prompt"],
                "expected_output": case5["expected_output"],
                "assertions": specs,
            })
            run_dir = eval_dir / "with_skill" / "run-1"
            outputs = run_dir / "outputs"
            outputs.mkdir(parents=True)
            with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
                # Simulate run_evals stripping .git when snapshotting outputs/workdir.
                shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git"))
            (outputs / "response.md").write_text(
                "## Code review: review.patch\n\n"
                "[src/routes.py:19-23] important — Path traversal via download_export\n"
                "Why: query param reaches read_export_file without containment.\n\n"
                "[src/serializer.py:8] important — Renamed total_cents breaks billing_worker\n"
                "Why: src/billing_worker.py:8 expects total_cents.\n\n"
                "Pre-existing (not introduced by this change):\n"
                "[src/storage.py:25-28] prune_old_exports fails when keep_latest == 0\n\n"
                "Checked:\n- src/routes.py:26-30\n",
                encoding="utf-8",
            )
            summary = grade.grade_run(
                run_dir, eval_dir, specs, REPO / "skills" / "reviewing-code",
                None, None, "", only_scripts=True,
            )
            self.assertEqual(summary["failed"], 0, summary)
            self.assertEqual(summary["passed"], 5, summary)

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self):
        clean_env = {k: v for k, v in os.environ.items() if k != "PYTHONDONTWRITEBYTECODE"}

        def snap(root: Path):
            return sorted(
                (str(p.relative_to(root)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in root.rglob("*")
            )

        invocations = [
            ("finding_reported.py", ["src/routes.py", "19", "23"], "cross-file-and-old-sink", "[src/routes.py:21] important — bug\n"),
            ("finding_absent.py", ["src/routes.py", "26", "30"], "cross-file-and-old-sink", "[src/routes.py:21] important — bug\n"),
            ("no_findings.py", [], "sound-change", "No issues found.\n\nChecked:\n- src/invoices.py:12-22\n"),
            ("preexisting_marked.py", ["src/paging.py", "4", "6"], "pre-existing-bug", "Pre-existing:\n[src/paging.py:6] bug\n"),
            ("review_unchanged.py", [], "cross-file-and-old-sink", ""),
        ]
        with tempfile.TemporaryDirectory() as checks_tmp:
            tmp_checks = Path(checks_tmp) / "checks"
            shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
            before_checks = snap(tmp_checks)
            for script_name, args, fixture, answer in invocations:
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    work = root / "workdir"
                    fixture_dir = EVALS / "files" / fixture
                    shutil.copytree(fixture_dir, work)
                    response_path = root / "response.md"
                    response_path.write_text(answer, encoding="utf-8")
                    before_work = snap(work)
                    script = tmp_checks / script_name
                    cmd = [str(script), *args] if os.access(script, os.X_OK) else [sys.executable, str(script), *args]
                    r = subprocess.run(
                        cmd,
                        env={
                            **clean_env,
                            "EVAL_WORKDIR": str(work),
                            "EVAL_FIXTURE": str(fixture_dir),
                            "EVAL_RESPONSE": str(response_path),
                        },
                        capture_output=True,
                        text=True,
                        timeout=60,
                    )
                    self.assertEqual(r.returncode, 0, f"{script_name}: {r.stdout} {r.stderr}")
                    self.assertEqual(snap(work), before_work)
            self.assertEqual(snap(tmp_checks), before_checks)
            self.assertFalse((tmp_checks / "__pycache__").exists())


if __name__ == "__main__":
    unittest.main()
