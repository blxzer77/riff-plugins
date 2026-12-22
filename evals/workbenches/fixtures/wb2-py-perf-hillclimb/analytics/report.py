"""Monthly partner rollup report orchestration."""

from __future__ import annotations

from pathlib import Path

from analytics.db import fetch_events_for_partner, fetch_partner_tier, list_partner_ids, open_readonly
from analytics.scoring import dedupe_and_filter_events, score_partner


def generate_report(db_path: str | Path) -> dict:
    conn = open_readonly(db_path)
    try:
        partner_ids = list_partner_ids(conn)
        raw_all: list[dict] = []
        tiers: dict[str, tuple[str, int]] = {}
        for pid in partner_ids:
            tiers[pid] = fetch_partner_tier(conn, pid)
            raw_all.extend(fetch_events_for_partner(conn, pid))
    finally:
        conn.close()

    valid_events = dedupe_and_filter_events(raw_all)

    partner_rows: list[dict] = []
    for pid in partner_ids:
        p_events = [e for e in valid_events if e["partner_id"] == pid]
        if not p_events:
            continue
        tier, fee_bps = tiers[pid]
        partner_rows.append(score_partner(pid, tier, fee_bps, p_events, valid_events))

    partner_rows.sort(key=lambda r: r["partner_id"])
    top_partners = sorted(partner_rows, key=lambda r: (-r["net_cents"], r["partner_id"]))[:20]

    return {
        "partner_count": len(partner_rows),
        "valid_event_count": len(valid_events),
        "total_net_cents": sum(r["net_cents"] for r in partner_rows),
        "total_fee_cents": sum(r["fee_cents"] for r in partner_rows),
        "top_partners": [
            {"partner_id": r["partner_id"], "net_cents": r["net_cents"], "fee_cents": r["fee_cents"]}
            for r in top_partners
        ],
        "partners": partner_rows,
    }
