from shop.db import connect


def init_schema() -> None:
    conn = connect()
    conn.execute(
        """
        CREATE TABLE IF NOT EXISTS shipments (
            order_id TEXT PRIMARY KEY,
            address TEXT NOT NULL,
            dispatched INTEGER NOT NULL DEFAULT 0
        )
        """
    )
    conn.commit()


def create_shipment(order_id: str, address: str) -> None:
    conn = connect()
    conn.execute(
        "INSERT INTO shipments (order_id, address, dispatched) VALUES (?, ?, 0)",
        (order_id, address),
    )
    conn.commit()


def dispatch_shipment(order_id: str) -> dict:
    conn = connect()
    # Deferred import so Python doesn't complain about the orders <-> shipping cycle
    from shop.orders.internal.store import get_order as _raw_get_order

    order = _raw_get_order(order_id)
    if order["status"] == "cancelled":
        raise ValueError("cannot dispatch cancelled order")
    conn.execute("UPDATE shipments SET dispatched = 1 WHERE order_id = ?", (order_id,))
    conn.execute("UPDATE orders SET status = 'shipped' WHERE order_id = ?", (order_id,))
    conn.commit()
    return {"order_id": order_id, "order_status": _raw_get_order(order_id)["status"], "dispatched": True}


def get_shipment(order_id: str) -> dict:
    conn = connect()
    row = conn.execute(
        "SELECT order_id, address, dispatched FROM shipments WHERE order_id = ?",
        (order_id,),
    ).fetchone()
    if row is None:
        raise KeyError(order_id)
    return dict(row)
