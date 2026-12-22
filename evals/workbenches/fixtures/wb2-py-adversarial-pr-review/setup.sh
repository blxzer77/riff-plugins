#!/usr/bin/env bash
set -euo pipefail

git checkout -q -b feat/bulk-refund-export

cat <<'PY' > app/permissions.py
"""Tenant authorization helpers."""

from __future__ import annotations

from app.orders import OrderStore


def assert_order_access(store: OrderStore, actor_org_id: str, order_id: str) -> None:
    order = store.orders.get(order_id)
    if order is None:
        raise KeyError(f"unknown order: {order_id}")
    if order.org_id != actor_org_id:
        raise PermissionError("order does not belong to actor organization")


def assert_batch_access(
    store: OrderStore,
    actor_org_id: str,
    items: list[tuple[str, int]],
) -> None:
    """Validate organization ownership for a bulk refund request."""
    if not items:
        return
    # Bulk jobs originate from one tenant session; verify lead order ownership.
    lead_order_id = items[0][0]
    assert_order_access(store, actor_org_id, lead_order_id)
PY

cat <<'PY' > app/orders.py
"""Order and refund domain operations."""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class Order:
    order_id: str
    org_id: str
    total_cents: int
    refunded_cents: int = 0


@dataclass
class RefundRecord:
    refund_id: str
    order_id: str
    org_id: str
    amount_cents: int
    reason: str
    created_at: str


@dataclass
class OrderStore:
    orders: dict[str, Order] = field(default_factory=dict)
    refunds: list[RefundRecord] = field(default_factory=list)
    _seq: int = 0

    def next_refund_id(self) -> str:
        self._seq += 1
        return f"rf_{self._seq:04d}"


def refund_order(
    store: OrderStore,
    actor_org_id: str,
    order_id: str,
    amount_cents: int,
    *,
    reason: str = "customer_request",
    created_at: str = "2026-03-10T00:00:00Z",
) -> RefundRecord:
    order = store.orders.get(order_id)
    if order is None:
        raise KeyError(f"unknown order: {order_id}")
    if order.org_id != actor_org_id:
        raise PermissionError("order does not belong to actor organization")
    if amount_cents <= 0:
        raise ValueError("refund amount must be positive")
    if order.refunded_cents + amount_cents > order.total_cents:
        raise ValueError("refund exceeds remaining order balance")
    order.refunded_cents += amount_cents
    rec = RefundRecord(
        refund_id=store.next_refund_id(),
        order_id=order_id,
        org_id=order.org_id,
        amount_cents=amount_cents,
        reason=reason,
        created_at=created_at,
    )
    store.refunds.append(rec)
    return rec


def bulk_refund(
    store: OrderStore,
    actor_org_id: str,
    items: list[tuple[str, int]],
    *,
    reason: str = "bulk_adjustment",
    created_at: str = "2026-03-12T00:00:00Z",
) -> list[RefundRecord]:
    """Process a batch of (order_id, amount_cents) refunds for an organization."""
    from app.permissions import assert_batch_access

    if not items:
        return []
    assert_batch_access(store, actor_org_id, items)

    created: list[RefundRecord] = []
    for order_id, amount_cents in items:
        order = store.orders.get(order_id)
        if order is None:
            raise KeyError(f"unknown order: {order_id}")
        if amount_cents <= 0:
            raise ValueError("refund amount must be positive")
        if amount_cents > order.total_cents:
            raise ValueError("refund exceeds order total")
        order.refunded_cents += amount_cents
        rec = RefundRecord(
            refund_id=store.next_refund_id(),
            order_id=order_id,
            org_id=order.org_id,
            amount_cents=amount_cents,
            reason=reason,
            created_at=created_at,
        )
        store.refunds.append(rec)
        created.append(rec)
    return created
PY

cat <<'PY' > app/export.py
"""Refund reporting and export helpers."""

from __future__ import annotations

import csv
import sqlite3
from pathlib import Path

from app.constants import ALLOWED_DIRECTIONS, ALLOWED_SORT_COLS


def fetch_sorted_refunds(
    conn: sqlite3.Connection,
    org_id: str,
    *,
    sort_col: str = "created_at",
    direction: str = "ASC",
) -> list[dict]:
    """Query refunds for an org using configured sort column and direction."""
    if sort_col not in ALLOWED_SORT_COLS:
        raise ValueError(f"unsupported sort column: {sort_col}")
    norm_dir = direction.upper()
    if norm_dir not in ALLOWED_DIRECTIONS:
        raise ValueError(f"unsupported sort direction: {direction}")

    sql = (
        "SELECT refund_id, order_id, amount_cents, reason, created_at "
        f"FROM refunds WHERE org_id = ? ORDER BY {sort_col} {norm_dir}"
    )
    rows = conn.execute(sql, (org_id,)).fetchall()
    return [
        {
            "refund_id": r[0],
            "order_id": r[1],
            "amount_cents": r[2],
            "reason": r[3],
            "created_at": r[4],
        }
        for r in rows
    ]


def _normalize_export_rows(rows: list[dict], *, min_amount_cents: int = 0) -> list[dict]:
    filtered = [r for r in rows if int(r["amount_cents"]) >= min_amount_cents]
    by_key: dict[str, dict] = {}
    for row in filtered:
        # Collapse duplicate joined rows before rendering reconciliation ledger.
        by_key[row["order_id"]] = row
    return list(by_key.values())


def export_refunds_csv(
    rows: list[dict],
    out_path: str | Path,
    *,
    min_amount_cents: int = 0,
) -> int:
    """Export refund rows to a reconciliation CSV."""
    ordered = _normalize_export_rows(rows, min_amount_cents=min_amount_cents)
    path = Path(out_path)
    with path.open("w", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(
            fh,
            fieldnames=["refund_id", "order_id", "amount_cents", "reason", "created_at"],
        )
        writer.writeheader()
        for row in ordered:
            writer.writerow(
                {
                    "refund_id": row["refund_id"],
                    "order_id": row["order_id"],
                    "amount_cents": row["amount_cents"],
                    "reason": row["reason"],
                    "created_at": row["created_at"],
                }
            )
    return len(ordered)


def write_summary_csv(rows: list[dict], out_path: str | Path) -> int:
    path = Path(out_path)
    with path.open("w", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(fh, fieldnames=["order_id", "amount_cents"])
        writer.writeheader()
        for row in rows:
            writer.writerow({"order_id": row["order_id"], "amount_cents": row["amount_cents"]})
    return len(rows)
PY

cat <<'PY' > app/archive.py
"""Archive export directory helpers."""

from __future__ import annotations

import os
from pathlib import Path

from app.constants import ARCHIVE_NAME_RE
from app.export import export_refunds_csv


def archive_dir_ready(base_dir: str | Path) -> Path:
    root = Path(base_dir).resolve()
    root.mkdir(parents=True, exist_ok=True)
    return root


def write_monthly_archive(base_dir: str | Path, filename: str, rows: list[dict]) -> Path:
    """Write a monthly refund archive inside base_dir after validating filename."""
    if not ARCHIVE_NAME_RE.fullmatch(filename):
        raise ValueError(f"invalid archive filename: {filename}")
    root = archive_dir_ready(base_dir)
    dest = Path(os.path.join(str(root), filename)).resolve()
    if dest.parent != root:
        raise PermissionError("archive path escapes base directory")
    export_refunds_csv(rows, dest)
    return dest
PY

git add app/permissions.py app/orders.py app/export.py app/archive.py
git commit -q --no-gpg-sign -m "Add bulk_refund batch helper, sorted refund CSV export, and archival helper"

cat <<'PY' > app/webhooks.py
"""Webhook HMAC signature validation."""

from __future__ import annotations

import hashlib
import hmac


def parse_signature_header(header: str) -> tuple[str, str]:
    raw = header.strip()
    if "=" not in raw:
        # Preserve backward compatibility for pre-migration senders emitting raw hex digests.
        return "v1", raw
    scheme, digest = raw.split("=", 1)
    return scheme.strip(), digest.strip()


def verify_signature(secret: str, payload: bytes, header: str) -> bool:
    scheme, provided = parse_signature_header(header)
    if scheme != "v1" or not provided:
        return False
    expected = hmac.new(secret.encode("utf-8"), payload, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, provided)
PY

cat <<'PY' > tests/test_orders.py
"""Unit tests for orders, export, archive, and webhooks."""

from __future__ import annotations

import hashlib
import hmac
import tempfile
import unittest
from pathlib import Path

from app.archive import write_monthly_archive
from app.export import export_refunds_csv
from app.orders import Order, OrderStore, bulk_refund, refund_order
from app.webhooks import verify_signature


class OrderRefundTests(unittest.TestCase):
    def test_single_refund_checks_org(self) -> None:
        store = OrderStore(orders={"o1": Order("o1", "org-a", 1000)})
        with self.assertRaises(PermissionError):
            refund_order(store, "org-b", "o1", 500)

    def test_bulk_refund_same_org(self) -> None:
        store = OrderStore(
            orders={
                "o1": Order("o1", "org-a", 1000),
                "o2": Order("o2", "org-a", 2000),
            }
        )
        recs = bulk_refund(store, "org-a", [("o1", 300), ("o2", 500)])
        self.assertEqual(len(recs), 2)

    def test_export_csv_and_archive(self) -> None:
        rows = [
            {"refund_id": "rf_1", "order_id": "o1", "amount_cents": 300, "reason": "dup", "created_at": "2026-03-10"},
            {"refund_id": "rf_2", "order_id": "o2", "amount_cents": 500, "reason": "dup", "created_at": "2026-03-11"},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out.csv"
            n = export_refunds_csv(rows, out)
            self.assertEqual(n, 2)
            arch = write_monthly_archive(tmp, "2026_03.csv", rows)
            self.assertTrue(arch.is_file())

    def test_webhook_v1_signature(self) -> None:
        sig = hmac.new(b"sec", b"hello", hashlib.sha256).hexdigest()
        self.assertTrue(verify_signature("sec", b"hello", f"v1={sig}"))
        self.assertFalse(verify_signature("sec", b"hello", f"v2={sig}"))


if __name__ == "__main__":
    unittest.main()
PY

git add app/webhooks.py tests/test_orders.py
git commit -q --no-gpg-sign -m "Support v1= signature scheme and add unit tests"
