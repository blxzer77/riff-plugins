from shop.db import connect
from shop import shipping


def init_schema() -> None:
    conn = connect()
    conn.execute(
        """
        CREATE TABLE IF NOT EXISTS orders (
            order_id TEXT PRIMARY KEY,
            total_cents INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending'
        )
        """
    )
    conn.commit()


def place_order(order_id: str, total_cents: int, address: str) -> None:
    conn = connect()
    conn.execute(
        "INSERT INTO orders (order_id, total_cents, status) VALUES (?, ?, 'pending')",
        (order_id, total_cents),
    )
    conn.commit()
    shipping.create_shipment(order_id, address)


def get_order(order_id: str) -> dict:
    conn = connect()
    row = conn.execute(
        "SELECT order_id, total_cents, status FROM orders WHERE order_id = ?",
        (order_id,),
    ).fetchone()
    if row is None:
        raise KeyError(order_id)
    return dict(row)


def list_pending_orders() -> list[dict]:
    conn = connect()
    rows = conn.execute(
        "SELECT order_id, total_cents, status FROM orders WHERE status = 'pending' ORDER BY order_id"
    ).fetchall()
    return [dict(r) for r in rows]
