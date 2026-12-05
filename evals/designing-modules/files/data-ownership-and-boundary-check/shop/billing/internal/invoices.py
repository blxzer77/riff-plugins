from shop.db import connect


def invoice_summary(order_id: str) -> str:
    conn = connect()
    row = conn.execute(
        "SELECT order_id, total_cents, status FROM orders WHERE order_id = ?",
        (order_id,),
    ).fetchone()
    if row is None:
        raise KeyError(order_id)
    return f"Invoice {row['order_id']}: {row['total_cents']} ({row['status']})"
