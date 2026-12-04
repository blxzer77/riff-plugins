"""HTTP server for ticket intake."""

from __future__ import annotations

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from intake.notifier import notify_webhook
from intake.store import TicketStore


class IntakeHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True

    def __init__(
        self,
        server_address: tuple[str, int],
        store: TicketStore,
        webhook_url: str,
    ) -> None:
        self.store = store
        self.webhook_url = webhook_url
        super().__init__(server_address, IntakeHandler)

    def server_close(self) -> None:
        try:
            super().server_close()
        finally:
            self.store.close()


class IntakeHandler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        pass

    def _send_json(self, status: int, body: dict) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_POST(self) -> None:
        if self.path != "/tickets":
            self._send_json(404, {"error": "not found"})
            return

        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        try:
            data = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._send_json(400, {"error": "invalid json"})
            return

        email = data.get("customer_email")
        subject = data.get("subject")
        priority = data.get("priority", "normal")
        if not email or not subject:
            self._send_json(400, {"error": "customer_email and subject are required"})
            return

        idempotency_key = self.headers.get("Idempotency-Key")
        server: IntakeHTTPServer = self.server  # type: ignore[assignment]
        ticket, _created = server.store.create_ticket(
            customer_email=email,
            subject=subject,
            priority=priority,
            idempotency_key=idempotency_key,
        )

        notify_webhook(server.webhook_url, ticket)
        self._send_json(201, {"ticket": ticket, "notified": True})

    def do_GET(self) -> None:
        if not self.path.startswith("/tickets/"):
            self._send_json(404, {"error": "not found"})
            return

        raw_id = self.path[len("/tickets/"):]
        if not raw_id.isdigit():
            self._send_json(404, {"error": "not found"})
            return

        server: IntakeHTTPServer = self.server  # type: ignore[assignment]
        ticket = server.store.get_ticket(int(raw_id))
        if ticket is None:
            self._send_json(404, {"error": "not found"})
            return
        self._send_json(200, ticket)


def create_server(
    host: str,
    port: int,
    db_path: str | Path,
    webhook_url: str,
) -> IntakeHTTPServer:
    store = TicketStore(db_path)
    return IntakeHTTPServer((host, port), store, webhook_url)
