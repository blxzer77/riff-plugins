"""L3 real-world failure capture: convert `riff insights` telemetry & failed verify receipts
into redacted regression task drafts for curation into `evals/workbenches/` or `evals/<skill>/`."""

from __future__ import annotations

import json
import os
import re
from datetime import datetime, timezone
from pathlib import Path

SECRET_PATTERNS = [
    (re.compile(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}"), r"\1<REDACTED>"),
    (re.compile(r"\b(?:sk|ghp|gho|glpat|xox[baprs])-[A-Za-z0-9_-]{8,}\b"), "<REDACTED_TOKEN>"),
    (re.compile(r"\bAKIA[0-9A-Z]{16}\b"), "<REDACTED_AWS_KEY>"),
    (re.compile(r"(?i)(password|secret|api_key|token)\s*[:=]\s*[^\s,;\"']+"), r"\1=<REDACTED>"),
    (re.compile(r"/(?:root|home|Users)/[^/\s\"']+"), "/<USER_HOME>"),
]


def redact_text(text: str) -> str:
    out = text
    for pattern, repl in SECRET_PATTERNS:
        out = pattern.sub(repl, out)
    return out


def default_telemetry_path() -> Path:
    riff_home = Path(os.environ.get("RIFF_HOME") or (Path.home() / ".riff"))
    return riff_home / "state" / "telemetry" / "events.jsonl"


def collect_failure_candidates(
    *,
    telemetry_path: Path | None = None,
    workspace_dir: Path | None = None,
    limit: int = 20,
) -> dict:
    """Scan local telemetry and/or workspace evidence runs for non-PASS incidents and emit
    redacted regression task drafts ready for human curation."""
    incidents: list[dict] = []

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
            verdict = str(ev.get("verdict") or "").upper()
            if verdict not in ("FAIL", "BLOCK", "DEGRADED_ALLOW", "WARN"):
                continue
            incidents.append({
                "source": "telemetry",
                "timestamp_unix": ev.get("timestampUnix") if ev.get("timestampUnix") is not None else ev.get("timestamp_unix"),
                "kind": ev.get("kind"),
                "verdict": verdict,
                "workspace_hash": ev.get("workspaceHash") or ev.get("workspace_hash"),
                "failed_items": [
                    redact_text(str(x))
                    for x in (ev.get("failedItems") if ev.get("failedItems") is not None else (ev.get("failed_items") or []))
                ],
                "tags": [redact_text(str(x)) for x in (ev.get("tags") or [])],
                "note": redact_text(str(ev.get("note") or ""))[:400],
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
                weakening = rec.get("weakeningFindings") if rec.get("weakeningFindings") is not None else (rec.get("weakening_findings") or [])
                violations = rec.get("contractViolations") if rec.get("contractViolations") is not None else (rec.get("contract_violations") or [])
                if verdict == "PASS" and not weakening:
                    continue
                failed_probes = [
                    {"id": p.get("id"), "kind": p.get("kind"),
                     "summary": redact_text(str(p.get("summary") or ""))[:240]}
                    for p in (rec.get("probes") or [])
                    if not p.get("passed")
                ]
                incidents.append({
                    "source": "workspace_receipt",
                    "run_id": rec.get("runId") or rec.get("run_id"),
                    "timestamp_utc": rec.get("timestampUtc") or rec.get("timestamp_utc"),
                    "verdict": verdict,
                    "risk_tier": rec.get("riskTier") or rec.get("risk_tier"),
                    "failed_probes": failed_probes,
                    "weakening_findings": [
                        {"file": redact_text(str(w.get("file", ""))),
                         "kind": w.get("kind"),
                         "detail": redact_text(str(w.get("detail", "")))}
                        for w in weakening
                    ],
                    "contract_violations": [
                        redact_text(str(v))[:240] for v in violations
                    ],
                })

    incidents = incidents[-limit:]

    # Build deduplicated regression task draft templates from captured incidents.
    drafts = []
    seen_sigs: set[str] = set()
    for idx, inc in enumerate(incidents, 1):
        sig = json.dumps(
            [inc.get("verdict"), inc.get("failed_items") or inc.get("failed_probes"),
             inc.get("tags"), inc.get("contract_violations")],
            sort_keys=True,
        )
        if sig in seen_sigs:
            continue
        seen_sigs.add(sig)
        drafts.append({
            "draft_id": f"captured-reg-{idx:02d}",
            "suggested_pool": "regression",
            "incident": inc,
            "curation_checklist": [
                "Minimize into a self-contained fixture without proprietary code or secrets",
                "Write a neutral task prompt naming zero eval/benchmark vocabulary",
                "Add an external deterministic oracle that fails on the unfixed fixture and passes on the fix",
                "Keep in `regression` pool so future model/skill/gate changes cannot re-introduce this failure",
            ],
        })

    return {
        "kind": "captured-failure-drafts",
        "schema_version": 1,
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "incident_count": len(incidents),
        "unique_draft_count": len(drafts),
        "drafts": drafts,
    }
