"""L3 real-world failure & high-rework harvester.

Converts local `riff insights` telemetry (`events.jsonl`), multi-machine
`riff insights export` JSON bundles, workspace verification receipts, and
optional local Git bugfix/revert history into:

1. Anonymized public regression drafts (`.workspace/captured-failures/`)
   tagged by trigger class, priority, and stable fingerprint, with append-only
   `triage.tsv` suppression so reviewed incidents do not re-alert.
2. Strictly local private replay candidates (`$RIFF_HOME/private-evals/`,
   mode 0600, never written inside the public `riff-plugins` repository) when
   an incident or git seed carries proprietary repository anchors (`gitBaseSha`,
   `project`, `failedProbes`).
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import time
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

SECRET_PATTERNS = [
    (re.compile(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}"), r"\1<REDACTED>"),
    (re.compile(r"\b(?:sk|ghp|gho|glpat|xox[baprs])-[A-Za-z0-9_-]{8,}\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"\bAKIA[0-9A-Z]{16}\b"), "<REDACTED_AWS_KEY>"),
    (re.compile(r"(?i)(password|secret|api_key|token)\s*[:=]\s*[^\s,;\"']+"), r"\1=<REDACTED>"),
    (re.compile(r"/(?:root|home|Users)/[^/\s\"']+"), "/<USER_HOME>"),
]

# Genuine integrity, scope, tampering, and circuit-breaker tags for Trigger 1
# (`integrity_or_gate`).
# - `"criteria_unmet"` MUST NEVER be added here: routine probe failures are
#   handled by Trigger 3 (`persistent_failing_probe`) and Trigger 2 (`high_rework_turn`).
# - `"stale_evidence"`, `"missing_evidence"`, and `"partial_staging"` stay outside
#   `INTEGRITY_TAGS` (they remain on `verify_or_gate_failure` unless co-occurring
#   with a genuine integrity tag, and they block legacy `contract_violation` denoising).
INTEGRITY_TAGS = frozenset({
    "test_weakening",
    "tampered_evidence",
    "contract_tampered",
    "review_tampered",
    "stop_gate_circuit_breaker",
    "contract_violation",
    "harness_trust_violation",
})

# Tags indicating a genuine integrity, tampering, or non-probe gate breach.
# Any of these prevents legacy `contract_violation` denoising and prevents
# probe-only event filtering.
NON_PROBE_INTEGRITY_OR_GATE_TAGS = frozenset({
    "test_weakening",
    "tampered_evidence",
    "contract_tampered",
    "review_tampered",
    "harness_trust_violation",
    "stop_gate_circuit_breaker",
    "stale_evidence",
    "missing_evidence",
    "partial_staging",
    "incremental_not_allowed_ci",
})

# Lowercase text markers identifying genuine contract, boundary, lock, receipt,
# or anti-weakening breaches in `note` or `contract_violations`.
GENUINE_CONTRACT_BREACH_MARKERS = (
    "outside allowed_globs",
    "forbidden_globs",
    "forbidden path",
    "allow_test_modifications",
    "invalid `.riff/contract.toml`",
    "invalid .riff/contract.toml",
    "invalid `.riff/task-contract.toml`",
    "invalid .riff/task-contract.toml",
    "unsupported `.riff/contract.toml`",
    "unsupported `.riff/task-contract.toml`",
    "toml parse error",
    "no verified receipt",
    "no verification receipt",
    "stale verification receipt",
    "verification receipt is stale",
    "was modified after",
    "changed since it was trusted",
    "is not trusted yet",
    "was deleted from workspace",
    "tampered",
    "hash mismatch",
    "test weakening",
    "anti-weakening",
    "test skip",
    "added skip/ignore marker",
    "added_test_skip",
    "forbid_test_skips",
    "assertion reduction",
    "assertion_reduction",
    "forbid_assertion_reduction",
    "assertion line(s)",
)

TRIGGER_PRIORITIES = {
    "integrity_or_gate": 100,
    "high_rework_turn": 80,
    "persistent_failing_probe": 70,
    "skill_routing_anomaly": 50,
    "verify_or_gate_failure": 40,
}

SUPPRESSED_TRIAGE_STATUSES = frozenset({"curated", "ignored", "private-queued", "resolved"})

BUGFIX_SUBJECT_RE = re.compile(
    r"(?i)(?:^|\b)(?:fix|bug|hotfix|revert|regress|race|crash|panic|leak|deadlock|retry|idempoten)"
)
TEST_PATH_RE = re.compile(
    r"(?i)(?:^|/)(?:tests?|__tests__|spec|specs)/|_test\.[a-z0-9]+$|\.test\.[a-z0-9]+$|\.spec\.[a-z0-9]+$|test_[^/]+\.py$"
)
CODE_EXTS = frozenset({
    ".py", ".rs", ".go", ".ts", ".tsx", ".js", ".jsx", ".java", ".kt", ".rb", ".c", ".cc", ".cpp", ".h", ".cs", ".sh",
})


def redact_text(text: str) -> str:
    out = text
    for pattern, repl in SECRET_PATTERNS:
        out = pattern.sub(repl, out)
    return out


def default_riff_home() -> Path:
    return Path(os.environ.get("RIFF_HOME") or (Path.home() / ".riff"))


def default_telemetry_path() -> Path:
    return default_riff_home() / "state" / "telemetry" / "events.jsonl"


def default_private_evals_dir() -> Path:
    return default_riff_home() / "private-evals"


def _ev_get(ev: dict, camel: str, snake: str, default=None):
    if camel in ev and ev[camel] is not None:
        return ev[camel]
    if snake in ev and ev[snake] is not None:
        return ev[snake]
    return default


def _event_breach_text(ev: dict) -> str:
    """Combine raw untruncated `note` and `contractViolations`/`contract_violations`
    text for conservative breach-marker inspection."""
    parts: list[str] = []
    note = ev.get("note")
    if isinstance(note, str) and note:
        parts.append(note)
    violations = _ev_get(ev, "contractViolations", "contract_violations", [])
    if isinstance(violations, list):
        parts.extend(str(v) for v in violations if v)
    elif isinstance(violations, str) and violations:
        parts.append(violations)
    return "\n".join(parts)


def _has_genuine_contract_breach_marker(text: str) -> bool:
    if not text:
        return False
    lowered = text.lower()
    return any(marker in lowered for marker in GENUINE_CONTRACT_BREACH_MARKERS)


def _is_genuine_receipt_violation(violation: str) -> bool:
    """Return True unless a workspace receipt violation line is purely a
    probe-driven criteria/verdict cascade."""
    if _has_genuine_contract_breach_marker(violation):
        return True
    lowered = violation.lower()
    if "requires passing probe" in lowered or "latest verification verdict is" in lowered:
        return False
    return True


def is_probe_only_contract_noise(ev: dict) -> bool:
    """Return True when a legacy (<= 0.5.2) telemetry record tagged with
    `contract_violation` is unambiguously a routine probe failure cascading
    into `criterion ... requires passing probe ...`, with zero genuine
    integrity/scope/weakening/TOML/lock/receipt breach signals.

    Conservative by design:
    - Returns False when any other genuine integrity/gate tag is present
      (`test_weakening`, `tampered_evidence`, `contract_tampered`,
      `review_tampered`, `harness_trust_violation`, `stop_gate_circuit_breaker`,
      `stale_evidence`, `missing_evidence`, `partial_staging`,
      `incremental_not_allowed_ci`).
    - Returns False when `"criteria_unmet"` co-occurs with `"contract_violation"`
      (split-tag riff >= 0.5.3 only emits both when a genuine contract breach
      occurred alongside unmet criteria).
    - Returns False when `note` or `contract_violations` contains any genuine
      contract-breach marker.
    - Returns False for a full `verify_run` FAIL with empty `failedItems` and
      no `partial_probe_run` / `requires passing probe` signal (could be a
      boundary-only failure).
    """
    if not isinstance(ev, dict):
        return False
    tags = {str(t) for t in (ev.get("tags") or [])}
    if "contract_violation" not in tags:
        return False
    if "criteria_unmet" in tags:
        return False
    if any(t in NON_PROBE_INTEGRITY_OR_GATE_TAGS for t in tags):
        return False

    breach_text = _event_breach_text(ev)
    if _has_genuine_contract_breach_marker(breach_text):
        return False

    kind = str(ev.get("kind") or "")
    verdict = str(ev.get("verdict") or "").upper()
    failed_items = [
        str(x)
        for x in (_ev_get(ev, "failedItems", "failed_items", []) or [])
        if str(x).strip()
    ]
    lowered_text = breach_text.lower()

    # Case A: legacy verify_run FAIL driven by failing probe(s) or partial probe run.
    if kind == "verify_run" and verdict == "FAIL":
        if failed_items or "partial_probe_run" in tags or "requires passing probe" in lowered_text:
            return True
        return False

    # Case B: legacy gate_check BLOCK where receipt verdict failed and note
    # cascades into `requires passing probe` without any genuine breach marker.
    if kind == "gate_check" and verdict == "BLOCK":
        if "verdict_fail" in tags and "requires passing probe" in lowered_text:
            return True
        return False

    return False


def is_probe_only_telemetry_event(ev: dict) -> bool:
    """Return True for non-integrity probe-only telemetry events (`criteria_unmet`,
    `verdict_fail`-only `gate_check` BLOCK, or routine single-probe `verify_run`
    FAIL) that should not emit standalone Trigger 1 / fallback drafts because
    recurring probe failures are aggregated by Trigger 3 (`persistent_failing_probe`)
    and rework turns by Trigger 2 (`high_rework_turn`)."""
    if not isinstance(ev, dict):
        return False
    tags = {str(t) for t in (ev.get("tags") or [])}
    if any(t in INTEGRITY_TAGS for t in tags):
        return False
    if any(t in NON_PROBE_INTEGRITY_OR_GATE_TAGS for t in tags):
        return False
    if _has_genuine_contract_breach_marker(_event_breach_text(ev)):
        return False

    if "criteria_unmet" in tags:
        return True

    kind = str(ev.get("kind") or "")
    verdict = str(ev.get("verdict") or "").upper()
    if kind == "gate_check" and verdict == "BLOCK" and "verdict_fail" in tags:
        return True

    failed_items = [
        str(x)
        for x in (_ev_get(ev, "failedItems", "failed_items", []) or [])
        if str(x).strip()
    ]
    if kind == "verify_run" and verdict == "FAIL" and (failed_items or "partial_probe_run" in tags):
        return True

    return False


def _event_dedup_key(ev: dict) -> str:
    eid = _ev_get(ev, "eventId", "event_id")
    if isinstance(eid, str) and eid.strip():
        return f"id:{eid.strip()}"
    payload = json.dumps(
        [
            _ev_get(ev, "machineId", "machine_id", ""),
            _ev_get(ev, "timestampUnix", "timestamp_unix", 0),
            ev.get("kind", ""),
            _ev_get(ev, "workspaceHash", "workspace_hash", ""),
            _ev_get(ev, "sessionId", "session_id", ""),
            ev.get("verdict", ""),
            _ev_get(ev, "durationMs", "duration_ms"),
            _ev_get(ev, "failedItems", "failed_items", []),
            ev.get("tags") or [],
        ],
        sort_keys=True,
    )
    return "hash:" + hashlib.sha256(payload.encode("utf-8")).hexdigest()[:32]


def _make_fingerprint(
    trigger_class: str,
    workspace_hash: str,
    failed_items: list,
    tags: list[str],
    skills: list[str],
) -> str:
    raw = json.dumps(
        [
            trigger_class,
            workspace_hash,
            failed_items,
            sorted(set(tags)),
            sorted(set(skills)),
        ],
        sort_keys=True,
    )
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()[:12]


def load_triage_suppressions(triage_path: Path | None) -> set[str]:
    if triage_path is None or not triage_path.is_file():
        return set()
    suppressed: set[str] = set()
    for raw_line in triage_path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or line.startswith("fingerprint\t"):
            continue
        parts = line.split("\t")
        if len(parts) >= 2 and parts[1].strip().lower() in SUPPRESSED_TRIAGE_STATUSES:
            suppressed.add(parts[0].strip())
    return suppressed


def _load_raw_events(
    *,
    telemetry_path: Path | None,
    bundle_paths: list[Path] | None,
    days: int | None,
    now_unix: int | None,
) -> list[dict]:
    cutoff = None
    if days is not None and days > 0:
        ref_now = int(time.time()) if now_unix is None else int(now_unix)
        cutoff = ref_now - days * 86_400

    seen: set[str] = set()
    events: list[dict] = []

    def ingest(ev: dict, fallback_machine: str | None = None) -> None:
        if not isinstance(ev, dict):
            return
        ts = _ev_get(ev, "timestampUnix", "timestamp_unix")
        if cutoff is not None and isinstance(ts, (int, float)) and ts < cutoff:
            return
        if fallback_machine and not _ev_get(ev, "machineId", "machine_id"):
            ev = {**ev, "machineId": fallback_machine}
        key = _event_dedup_key(ev)
        if key in seen:
            return
        seen.add(key)
        events.append(ev)

    if bundle_paths:
        for bpath in bundle_paths:
            if not bpath.is_file():
                continue
            try:
                bundle = json.loads(bpath.read_text(encoding="utf-8", errors="replace"))
            except json.JSONDecodeError:
                continue
            machine = bundle.get("machine") if isinstance(bundle, dict) else None
            for ev in (bundle.get("events") or []) if isinstance(bundle, dict) else []:
                ingest(ev, fallback_machine=machine)

    if telemetry_path is not None or not bundle_paths:
        tpath = telemetry_path or default_telemetry_path()
        if tpath.is_file():
            for raw_line in tpath.read_text(encoding="utf-8", errors="replace").splitlines():
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    ev = json.loads(line)
                except json.JSONDecodeError:
                    continue
                ingest(ev)

    return events


def _write_private_jsonl(path: Path, records: list[dict]) -> int:
    if not records:
        return 0
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(path.parent, 0o700)
    except OSError:
        pass

    existing_keys: set[str] = set()
    if path.is_file():
        for raw_line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            try:
                row = json.loads(raw_line)
                key = row.get("fingerprint") or row.get("commit_sha")
                if key:
                    existing_keys.add(str(key))
            except json.JSONDecodeError:
                continue

    added = 0
    with path.open("a", encoding="utf-8") as fh:
        for rec in records:
            key = str(rec.get("fingerprint") or rec.get("commit_sha") or "")
            if key and key in existing_keys:
                continue
            fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            if key:
                existing_keys.add(key)
            added += 1
    try:
        os.chmod(path, 0o600)
    except OSError:
        pass
    return added


def harvest_git_repo_seeds(
    repo_dir: Path,
    *,
    since_days: int = 14,
    limit: int = 20,
) -> list[dict]:
    """Scan a local Git repository for recent bugfix/revert commits that touched
    both production code and test files, returning private replay seed drafts."""
    repo = Path(repo_dir).resolve()
    if not (repo / ".git").exists():
        return []

    log_proc = subprocess.run(
        [
            "git",
            "-C",
            str(repo),
            "log",
            f"--since={since_days} days ago",
            "--no-merges",
            f"-n{max(limit * 4, 40)}",
            "--format=%H%x1f%P%x1f%ct%x1f%s",
        ],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    if log_proc.returncode != 0:
        return []

    project = redact_text(repo.name)
    seeds: list[dict] = []
    for line in log_proc.stdout.splitlines():
        parts = line.split("\x1f")
        if len(parts) < 4:
            continue
        sha, parents, ts_raw, subject = parts[0].strip(), parts[1].strip(), parts[2].strip(), parts[3].strip()
        parent = parents.split()[0] if parents else ""
        if not parent or not BUGFIX_SUBJECT_RE.search(subject):
            continue

        files_proc = subprocess.run(
            ["git", "-C", str(repo), "diff-tree", "--no-commit-id", "--name-only", "-r", sha],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        if files_proc.returncode != 0:
            continue
        changed = [p.strip() for p in files_proc.stdout.splitlines() if p.strip()]
        test_files = [p for p in changed if TEST_PATH_RE.search(p)]
        code_files = [
            p for p in changed
            if p not in test_files and Path(p).suffix.lower() in CODE_EXTS
        ]
        if not test_files or not code_files:
            continue

        seeds.append({
            "kind": "private-git-replay-seed",
            "project": project,
            "commit_sha": sha[:12],
            "base_sha": parent[:12],
            "timestamp_unix": int(ts_raw) if ts_raw.isdigit() else 0,
            "subject": redact_text(subject)[:160],
            "code_files": code_files[:12],
            "test_files": test_files[:12],
            "is_revert": bool(re.search(r"(?i)\brevert\b", subject)),
        })
        if len(seeds) >= limit:
            break
    return seeds


def collect_failure_candidates(
    *,
    telemetry_path: Path | None = None,
    bundle_paths: list[Path] | None = None,
    workspace_dir: Path | None = None,
    limit: int = 20,
    days: int | None = None,
    triage_path: Path | None = None,
    private_out_dir: Path | None = None,
    git_repo: Path | None = None,
    since_days: int = 14,
    now_unix: int | None = None,
) -> dict:
    """Scan local telemetry, merged machine bundles, and/or workspace evidence runs
    for high-signal failure/rework/routing incidents and emit fingerprinted drafts."""
    events = _load_raw_events(
        telemetry_path=telemetry_path,
        bundle_paths=bundle_paths,
        days=days,
        now_unix=now_unix,
    )
    suppressed_fps = load_triage_suppressions(triage_path)

    incidents: list[dict] = []
    probe_fail_buckets: dict[tuple[str, str], list[dict]] = defaultdict(list)
    denoised_criteria_only = 0
    denoised_legacy_contract_noise = 0

    for ev in events:
        kind = str(ev.get("kind") or "")
        verdict = str(ev.get("verdict") or "").upper()
        ts = _ev_get(ev, "timestampUnix", "timestamp_unix")
        ws_hash = str(_ev_get(ev, "workspaceHash", "workspace_hash", "") or "")
        ws_name = _ev_get(ev, "workspaceName", "workspace_name")
        machine = _ev_get(ev, "machineId", "machine_id")
        host = ev.get("host")
        model = ev.get("model")
        failed_items = [
            redact_text(str(x))
            for x in (_ev_get(ev, "failedItems", "failed_items", []) or [])
        ]
        tags = [redact_text(str(x)) for x in (ev.get("tags") or [])]
        skills = [redact_text(str(x)) for x in (ev.get("skills") or [])]
        note = redact_text(str(ev.get("note") or ""))[:400]
        metrics = ev.get("metrics") if isinstance(ev.get("metrics"), dict) else None

        if kind == "verify_run" and verdict in ("FAIL", "BLOCKED"):
            for probe in failed_items:
                probe_fail_buckets[(ws_hash, probe)].append(ev)

        if kind == "turn_summary" and metrics is not None:
            verify_fails = int(metrics.get("verifyFails") or 0)
            gate_blocks = int(metrics.get("gateBlocks") or 0)
            circuit_breakers = int(metrics.get("circuitBreakers") or 0)
            weakening = bool(metrics.get("weakeningDetected"))
            mutated = bool(metrics.get("mutatedWorkspace"))
            write_ops = int(metrics.get("writeOps") or 0)
            git_base_sha = metrics.get("gitBaseSha")
            git_head_sha = metrics.get("gitHeadSha")

            trigger_class = None
            anomaly_tags: list[str] = []
            if weakening or circuit_breakers > 0:
                trigger_class = "integrity_or_gate"
            elif verify_fails >= 2 or gate_blocks >= 2:
                trigger_class = "high_rework_turn"
                anomaly_tags.append("high_rework")
            elif mutated and write_ops >= 3 and len(skills) == 0:
                trigger_class = "skill_routing_anomaly"
                anomaly_tags.append("missed_skill_trigger")
            elif len(skills) >= 4:
                trigger_class = "skill_routing_anomaly"
                anomaly_tags.append("eager_skill_fanout")

            if trigger_class is not None:
                merged_tags = sorted(set(tags + anomaly_tags))
                incidents.append({
                    "source": "turn_summary",
                    "trigger_class": trigger_class,
                    "priority": TRIGGER_PRIORITIES[trigger_class],
                    "timestamp_unix": ts,
                    "kind": kind,
                    "verdict": verdict,
                    "machine": redact_text(str(machine)) if machine else None,
                    "host": redact_text(str(host)) if host else None,
                    "model": redact_text(str(model)) if model else None,
                    "workspace_hash": ws_hash,
                    "project": redact_text(str(ws_name)) if ws_name else None,
                    "skills": skills,
                    "failed_items": failed_items,
                    "tags": merged_tags,
                    "rework": {
                        "verify_runs": int(metrics.get("verifyRuns") or 0),
                        "verify_fails": verify_fails,
                        "gate_blocks": gate_blocks,
                        "circuit_breakers": circuit_breakers,
                        "write_ops": write_ops,
                    },
                    "git_base_sha": git_base_sha,
                    "git_head_sha": git_head_sha,
                    "note": note,
                })
            continue

        if verdict not in ("FAIL", "BLOCK", "DEGRADED_ALLOW", "WARN"):
            continue
        if "circuit_breaker_repeat" in tags:
            continue
        if is_probe_only_contract_noise(ev):
            denoised_criteria_only += 1
            denoised_legacy_contract_noise += 1
            continue
        if is_probe_only_telemetry_event(ev):
            denoised_criteria_only += 1
            continue

        trigger_class = (
            "integrity_or_gate"
            if any(t in INTEGRITY_TAGS for t in tags)
            else "verify_or_gate_failure"
        )
        incidents.append({
            "source": "telemetry",
            "trigger_class": trigger_class,
            "priority": TRIGGER_PRIORITIES[trigger_class],
            "timestamp_unix": ts,
            "kind": kind,
            "verdict": verdict,
            "machine": redact_text(str(machine)) if machine else None,
            "host": redact_text(str(host)) if host else None,
            "model": redact_text(str(model)) if model else None,
            "workspace_hash": ws_hash,
            "project": redact_text(str(ws_name)) if ws_name else None,
            "skills": skills,
            "failed_items": failed_items,
            "tags": tags,
            "note": note,
        })

    # Trigger C: persistent failing probe (>= 2 failures for same workspace + probe).
    for (ws_hash, probe_id), bucket in sorted(probe_fail_buckets.items()):
        if len(bucket) < 2:
            continue
        latest = bucket[-1]
        ws_name = _ev_get(latest, "workspaceName", "workspace_name")
        incidents.append({
            "source": "persistent_probe",
            "trigger_class": "persistent_failing_probe",
            "priority": TRIGGER_PRIORITIES["persistent_failing_probe"],
            "timestamp_unix": _ev_get(latest, "timestampUnix", "timestamp_unix"),
            "kind": "verify_run",
            "verdict": "FAIL",
            "machine": _ev_get(latest, "machineId", "machine_id"),
            "host": latest.get("host"),
            "model": latest.get("model"),
            "workspace_hash": ws_hash,
            "project": redact_text(str(ws_name)) if ws_name else None,
            "skills": [redact_text(str(s)) for s in (latest.get("skills") or [])],
            "failed_items": [probe_id],
            "tags": [f"failure_count:{len(bucket)}", "persistent_failing_probe"],
            "note": f"probe `{probe_id}` failed {len(bucket)} time(s) in window",
        })

    if workspace_dir is not None:
        runs_dir = Path(workspace_dir).resolve() / ".riff" / "evidence" / "runs"
        if runs_dir.is_dir():
            for rec_path in sorted(runs_dir.glob("*/receipt.json"), reverse=True):
                try:
                    rec = json.loads(rec_path.read_text(encoding="utf-8"))
                except json.JSONDecodeError:
                    continue
                verdict = str(rec.get("verdict") or "").upper()
                weakening = _ev_get(rec, "weakeningFindings", "weakening_findings", []) or []
                violations = _ev_get(rec, "contractViolations", "contract_violations", []) or []
                if verdict == "PASS" and not weakening:
                    continue
                failed_probes = [
                    {
                        "id": p.get("id"),
                        "kind": p.get("kind"),
                        "summary": redact_text(str(p.get("summary") or ""))[:240],
                    }
                    for p in (rec.get("probes") or [])
                    if not p.get("passed")
                ]
                has_genuine_violation = any(
                    _is_genuine_receipt_violation(str(v)) for v in violations
                )
                t_cls = (
                    "integrity_or_gate"
                    if (weakening or has_genuine_violation)
                    else "verify_or_gate_failure"
                )
                incidents.append({
                    "source": "workspace_receipt",
                    "trigger_class": t_cls,
                    "priority": TRIGGER_PRIORITIES[t_cls],
                    "run_id": rec.get("runId") or rec.get("run_id"),
                    "timestamp_utc": rec.get("timestampUtc") or rec.get("timestamp_utc"),
                    "verdict": verdict,
                    "risk_tier": rec.get("riskTier") or rec.get("risk_tier"),
                    "workspace_hash": "",
                    "failed_probes": failed_probes,
                    "weakening_findings": [
                        {
                            "file": redact_text(str(w.get("file", ""))),
                            "kind": w.get("kind"),
                            "detail": redact_text(str(w.get("detail", ""))),
                        }
                        for w in weakening
                    ],
                    "contract_violations": [redact_text(str(v))[:240] for v in violations],
                })

    # Prioritize highest-signal triggers while preserving deterministic recency tie-breaks.
    incidents.sort(
        key=lambda x: (
            int(x.get("priority") or 0),
            int(x.get("timestamp_unix") or 0),
        ),
        reverse=True,
    )
    incidents = incidents[:limit]

    drafts: list[dict] = []
    private_candidates: list[dict] = []
    seen_fps: set[str] = set()
    suppressed_count = 0

    for inc in incidents:
        failed_key = inc.get("failed_items") or inc.get("failed_probes") or []
        fp = _make_fingerprint(
            str(inc.get("trigger_class") or "verify_or_gate_failure"),
            str(inc.get("workspace_hash") or ""),
            failed_key,
            list(inc.get("tags") or []),
            list(inc.get("skills") or []),
        )
        if fp in suppressed_fps:
            suppressed_count += 1
            continue
        if fp in seen_fps:
            continue
        seen_fps.add(fp)

        has_repo_anchor = bool(inc.get("git_base_sha") or inc.get("project"))
        suggested_route = "private_replay_and_public_pattern" if has_repo_anchor else "public_regression_draft"

        # Strip repo-specific git SHA / proprietary project name from public draft when private
        # routing is active, while keeping anonymized hash/skills/tags for public skill improvement.
        public_incident = dict(inc)
        if private_out_dir is not None and has_repo_anchor:
            private_candidates.append({
                "kind": "private-replay-candidate",
                "fingerprint": fp,
                "trigger_class": inc.get("trigger_class"),
                "priority": inc.get("priority"),
                "machine": inc.get("machine"),
                "host": inc.get("host"),
                "model": inc.get("model"),
                "project": inc.get("project"),
                "workspace_hash": inc.get("workspace_hash"),
                "git_base_sha": inc.get("git_base_sha"),
                "git_head_sha": inc.get("git_head_sha"),
                "skills": inc.get("skills") or [],
                "failed_items": inc.get("failed_items") or [],
                "tags": inc.get("tags") or [],
                "rework": inc.get("rework"),
                "captured_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            })
            public_incident.pop("git_base_sha", None)
            public_incident.pop("git_head_sha", None)
            public_incident.pop("project", None)

        drafts.append({
            "draft_id": f"captured-reg-{len(drafts) + 1:02d}",
            "fingerprint": fp,
            "trigger_class": inc.get("trigger_class"),
            "priority": inc.get("priority"),
            "suggested_pool": "regression",
            "suggested_route": suggested_route,
            "incident": public_incident,
            "curation_checklist": [
                "Minimize into a self-contained fixture without proprietary code or secrets",
                "Write a neutral task prompt naming zero eval/benchmark vocabulary",
                "Add an external deterministic oracle that fails on the unfixed fixture and passes on the fix",
                "Record disposition in triage.tsv (`curated`, `ignored`, or `private-queued`) so weekly runs stay quiet",
            ],
        })

    private_written = 0
    git_seeds_written = 0
    git_seed_count = 0
    if private_out_dir is not None:
        private_written = _write_private_jsonl(
            Path(private_out_dir) / "candidates.jsonl",
            private_candidates,
        )
        if git_repo is not None:
            seeds = harvest_git_repo_seeds(git_repo, since_days=since_days, limit=limit)
            git_seed_count = len(seeds)
            git_seeds_written = _write_private_jsonl(
                Path(private_out_dir) / "git-seeds.jsonl",
                seeds,
            )

    trigger_counts: dict[str, int] = defaultdict(int)
    for d in drafts:
        trigger_counts[str(d.get("trigger_class") or "unknown")] += 1

    return {
        "kind": "captured-failure-drafts",
        "schema_version": 2,
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "events_scanned": len(events),
        "incident_count": len(incidents),
        "unique_draft_count": len(drafts),
        "suppressed_count": suppressed_count,
        "denoised_criteria_only": denoised_criteria_only,
        "denoised_legacy_contract_noise": denoised_legacy_contract_noise,
        "trigger_counts": dict(sorted(trigger_counts.items())),
        "private_candidates_written": private_written,
        "git_seeds_found": git_seed_count,
        "git_seeds_written": git_seeds_written,
        "drafts": drafts,
    }


def render_capture_markdown(result: dict) -> str:
    lines = [
        f"# Captured Failure & High-Rework Digest ({result.get('generated_at', '')})",
        "",
        f"- Events scanned: **{result.get('events_scanned', 0)}**",
        f"- Incidents matched: **{result.get('incident_count', 0)}** → **{result.get('unique_draft_count', 0)}** active unique draft(s) (`{result.get('suppressed_count', 0)}` suppressed via `triage.tsv`)",
    ]
    denoised_total = int(result.get("denoised_criteria_only") or 0)
    denoised_legacy = int(result.get("denoised_legacy_contract_noise") or 0)
    if denoised_total > 0:
        legacy_note = (
            f" ({denoised_legacy} legacy `contract_violation` probe-only)"
            if denoised_legacy > 0
            else ""
        )
        lines.append(
            f"- Filtered probe-only / criteria-only noise: **{denoised_total}**{legacy_note} "
            "(recurring probes still surface under `persistent_failing_probe`)"
        )
    if result.get("private_candidates_written") or result.get("git_seeds_written"):
        lines.append(
            f"- Private replay queue: **+{result.get('private_candidates_written', 0)}** incident candidate(s), **+{result.get('git_seeds_written', 0)}** git commit seed(s)"
        )
    tcounts = result.get("trigger_counts") or {}
    if tcounts:
        summary = ", ".join(f"`{k}`={v}" for k, v in tcounts.items())
        lines.append(f"- Triggers: {summary}")
    lines.append("")

    drafts = result.get("drafts") or []
    if not drafts:
        lines.append("_No active unsuppressed failure or rework candidates in this window._")
        return "\n".join(lines) + "\n"

    lines.append("| Draft | Fingerprint | Trigger | Verdict | Host/Model | Skills | Failed / Tags |")
    lines.append("|---|---|---|---|---|---|---|")
    for d in drafts:
        inc = d.get("incident") or {}
        hm = "/".join(x for x in (inc.get("host"), inc.get("model")) if x) or "-"
        skills = ", ".join(inc.get("skills") or []) or "-"
        failed = inc.get("failed_items") or [p.get("id", "") for p in (inc.get("failed_probes") or [])]
        tags = (inc.get("tags") or [])[:4]
        detail = "; ".join(x for x in [",".join(failed), ",".join(tags)] if x) or "-"
        lines.append(
            f"| `{d['draft_id']}` | `{d['fingerprint']}` | `{d['trigger_class']}` | `{inc.get('verdict', '-')}` | `{hm}` | `{skills}` | `{detail}` |"
        )
    lines.append("")
    lines.append("To suppress a reviewed fingerprint, append `<fingerprint>\\tcurated|ignored|private-queued\\t<target>\\t<YYYY-MM-DD>\\t<note>` to `triage.tsv`.")
    return "\n".join(lines) + "\n"
