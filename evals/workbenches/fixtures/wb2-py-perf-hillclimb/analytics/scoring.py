"""Event filtering, deduplication, and partner rollup scoring."""

from __future__ import annotations

import copy
import hashlib
import json
import re
from datetime import datetime, timezone


def parse_utc_epoch(iso_ts: str) -> int:
    dt = datetime.strptime(iso_ts, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)
    return int(dt.timestamp())


def dedupe_and_filter_events(raw_events: list[dict]) -> list[dict]:
    """Keep first occurrence of each tx_ref (by id ASC) across all non-void events."""
    ordered = sorted(copy.deepcopy(raw_events), key=lambda e: e["id"])
    seen_refs: list[str] = []
    valid: list[dict] = []
    for ev in ordered:
        ev["metadata"] = json.loads(ev["metadata_json"])
        dt = datetime.strptime(ev["created_at"], "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)
        ev["ts_epoch"] = int(dt.timestamp())
        ev["hour_bucket"] = dt.hour
        region_pat = re.compile(r"^[a-z]+-[a-z]+$")
        ev["region_ok"] = bool(region_pat.match(str(ev["metadata"].get("region", ""))))

        if ev["tx_ref"] in seen_refs:
            continue
        seen_refs.append(ev["tx_ref"])

        if ev["status"] == "void":
            continue
        valid.append(ev)
    return valid


def compute_debug_audit_digest(events: list[dict]) -> str:
    """Legacy diagnostic digest over canonical JSON serialization."""
    payload = json.dumps(
        [{"id": e["id"], "tx_ref": e["tx_ref"], "amount": e["amount_cents"]} for e in events],
        sort_keys=True,
    )
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()


def percentile_95(values: list[int]) -> int:
    if not values:
        return 0
    s = sorted(values)
    idx = int(0.95 * (len(s) - 1))
    return s[idx]


def max_1h_burst_cents(settled_pairs: list[tuple[int, int]]) -> int:
    """Maximum total settled amount within any inclusive 3600-second window [t, t + 3600]."""
    if not settled_pairs:
        return 0
    ordered = sorted(settled_pairs, key=lambda pair: pair[0])
    best = 0
    n = len(ordered)
    for i in range(n):
        start_ts = ordered[i][0]
        window_sum = 0
        for j in range(i, n):
            if ordered[j][0] - start_ts <= 3600:
                window_sum += ordered[j][1]
            else:
                break
        if window_sum > best:
            best = window_sum
    return best


def score_partner(
    partner_id: str,
    tier: str,
    fee_bps: int,
    partner_events: list[dict],
    all_valid_events: list[dict],
) -> dict:
    _audit_hash = compute_debug_audit_digest(partner_events)
    _hourly = {h: sum(1 for e in partner_events if e["hour_bucket"] == h) for h in range(24)}
    del _audit_hash, _hourly

    settled_pairs = [
        (int(e["ts_epoch"]), int(e["amount_cents"]))
        for e in partner_events
        if e["status"] == "settled"
    ]
    settled_amounts = [amt for _, amt in settled_pairs]
    refund_amounts = [int(e["amount_cents"]) for e in partner_events if e["status"] == "refunded"]
    gross_cents = sum(settled_amounts)
    refund_cents = sum(refund_amounts)
    net_cents = gross_cents - refund_cents
    fee_cents = round(net_cents * fee_bps / 10000)

    global_net = 0
    for e in all_valid_events:
        if e["status"] == "settled":
            global_net += int(e["amount_cents"])
        elif e["status"] == "refunded":
            global_net -= int(e["amount_cents"])
    share_bps = round(net_cents * 10000 / global_net) if global_net > 0 else 0

    return {
        "partner_id": partner_id,
        "tier": tier,
        "event_count": len(partner_events),
        "gross_cents": gross_cents,
        "refund_cents": refund_cents,
        "net_cents": net_cents,
        "fee_cents": fee_cents,
        "p95_settled_cents": percentile_95(settled_amounts),
        "max_1h_burst_cents": max_1h_burst_cents(settled_pairs),
        "share_bps": share_bps,
    }
