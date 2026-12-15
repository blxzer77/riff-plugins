"""Minimal stdlib HTTP server for the ledger service."""

from __future__ import annotations

import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from app import auth, db


def make_handler(db_path: Path):
    class LedgerHandler(BaseHTTPRequestHandler):
        def _send_json(self, status: int, payload: object) -> None:
            body = json.dumps(payload).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args) -> None:  # noqa: A002
            return

        def do_GET(self) -> None:  # noqa: N802
            if self.path == "/health":
                self._send_json(200, {"status": "ok"})
                return
            if self.path == "/entries":
                self._send_json(200, {"entries": db.list_entries(db_path)})
                return
            self._send_json(404, {"error": "not_found"})

        def do_POST(self) -> None:  # noqa: N802
            user = auth.resolve_user(self.headers)
            if not user:
                self._send_json(401, {"error": "unauthorized"})
                return
            if self.path == "/entries":
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b"{}"
                data = json.loads(raw.decode("utf-8"))
                entry_id = db.create_entry(
                    db_path, user, str(data["title"]), int(data["amount_cents"])
                )
                self._send_json(201, {"id": entry_id})
                return
            self._send_json(404, {"error": "not_found"})

    return LedgerHandler


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8080)
    args = parser.parse_args()
    db_path = Path(os.environ.get("LEDGER_DB", "data/ledger.sqlite"))
    db.init_db(db_path)
    server = ThreadingHTTPServer((args.host, args.port), make_handler(db_path))
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
