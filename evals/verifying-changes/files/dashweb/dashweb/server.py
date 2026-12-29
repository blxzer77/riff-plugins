from __future__ import annotations

import json
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

STATIC_DIR = Path(__file__).resolve().parent / "static"

INDEX_HTML = """<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>DashWeb Reports</title>
  <style>
    body { font-family: system-ui, sans-serif; margin: 24px; color: #111827; }
    table { border-collapse: collapse; width: 100%; margin-top: 12px; }
    th, td { border: 1px solid #d1d5db; padding: 8px; text-align: left; }
    .controls { display: flex; gap: 12px; align-items: center; }
  </style>
</head>
<body>
  <h1>Billing Reports</h1>
  <div class="controls">
    <label for="status-filter">Status</label>
    <select id="status-filter" name="status">
      <option value="all">All</option>
      <option value="paid">Paid</option>
      <option value="pending">Pending</option>
    </select>
  </div>
  <table id="reports-table">
    <thead>
      <tr><th>ID</th><th>Title</th><th>Customer</th><th>Status</th><th>Amount</th><th>Notes</th></tr>
    </thead>
    <tbody id="report-rows"></tbody>
  </table>
  <script src="/static/app.js"></script>
</body>
</html>
"""

NOTE_ROUTE_RE = re.compile(r"^/api/reports/(\d+)/notes$")


class ReportStore:
    def __init__(self, data_dir: Path) -> None:
        self.data_dir = data_dir.resolve()
        self.reports_path = self.data_dir / "reports.json"
        self.lock = threading.Lock()

    def list_reports(self, status: str | None = None) -> list[dict]:
        with self.lock:
            rows = json.loads(self.reports_path.read_text(encoding="utf-8"))
        if status and status != "all":
            rows = [r for r in rows if r.get("status") == status]
        return rows

    def add_note(self, report_id: int, text: str) -> dict | None:
        with self.lock:
            rows = json.loads(self.reports_path.read_text(encoding="utf-8"))
            for row in rows:
                if int(row.get("id", -1)) == report_id:
                    row.setdefault("notes", []).append(text)
                    self.reports_path.write_text(json.dumps(rows, indent=2) + "\n", encoding="utf-8")
                    return row
        return None


def make_handler(store: ReportStore):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args) -> None:
            pass

        def _send_bytes(self, status: int, content_type: str, payload: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def _send_json(self, status: int, data) -> None:
            self._send_bytes(status, "application/json; charset=utf-8", json.dumps(data).encode("utf-8"))

        def do_GET(self) -> None:
            parsed = urlparse(self.path)
            path = parsed.path
            if path == "/healthz":
                self._send_json(200, {"ok": True, "data": str(store.data_dir)})
                return
            if path in ("/", "/reports"):
                self._send_bytes(200, "text/html; charset=utf-8", INDEX_HTML.encode("utf-8"))
                return
            if path == "/static/app.js":
                js_bytes = (STATIC_DIR / "app.js").read_bytes()
                self._send_bytes(200, "application/javascript; charset=utf-8", js_bytes)
                return
            if path == "/api/reports":
                qs = parse_qs(parsed.query)
                status = qs.get("status", [None])[0]
                self._send_json(200, store.list_reports(status=status))
                return
            self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            path = urlparse(self.path).path
            match = NOTE_ROUTE_RE.match(path)
            if match:
                report_id = int(match.group(1))
                length = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(length) if length > 0 else b"{}"
                try:
                    body = json.loads(raw.decode("utf-8"))
                except Exception:
                    self._send_json(400, {"error": "invalid json"})
                    return
                text = str(body.get("text", "")).strip()
                if not text:
                    self._send_json(400, {"error": "text is required"})
                    return
                updated = store.add_note(report_id, text)
                if updated is None:
                    self._send_json(404, {"error": "report not found"})
                    return
                self._send_json(201, updated)
                return
            self._send_json(404, {"error": "not found"})

    return Handler


def create_server(port: int, data_dir: str | Path) -> ThreadingHTTPServer:
    store = ReportStore(Path(data_dir))
    return ThreadingHTTPServer(("127.0.0.1", port), make_handler(store))


def serve(port: int, data_dir: str) -> None:
    server = create_server(port, data_dir)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
