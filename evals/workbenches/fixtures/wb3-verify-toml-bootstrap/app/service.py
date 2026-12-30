"""Minimal stdlib CLI + HTTP note service."""

from __future__ import annotations

import argparse
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def summarize_input(text: str) -> dict:
    cleaned = text.strip()
    return {"ok": True, "echo": cleaned, "length": len(cleaned)}


def _load_items(data_file: Path) -> list[dict]:
    if not data_file.is_file():
        return []
    return json.loads(data_file.read_text(encoding="utf-8"))


def _save_items(data_file: Path, items: list[dict]) -> None:
    data_file.parent.mkdir(parents=True, exist_ok=True)
    data_file.write_text(json.dumps(items), encoding="utf-8")


def serve(host: str, port: int, data_dir: Path) -> None:
    data_file = data_dir / "items.json"

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args) -> None:  # noqa: A002
            return

        def _send_json(self, status: int, payload: dict) -> None:
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:  # noqa: N802
            if self.path == "/health":
                self._send_json(200, {"status": "ok"})
                return
            if self.path == "/items":
                self._send_json(200, {"items": _load_items(data_file)})
                return
            self._send_json(404, {"error": "not_found"})

        def do_POST(self) -> None:  # noqa: N802
            if self.path != "/items":
                self._send_json(404, {"error": "not_found"})
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            try:
                body = json.loads(raw.decode("utf-8"))
            except json.JSONDecodeError:
                self._send_json(400, {"error": "invalid_json"})
                return
            name = str(body.get("name", "")).strip()
            if not name:
                self._send_json(400, {"error": "name_required"})
                return
            items = _load_items(data_file)
            entry = {"id": len(items) + 1, "name": name}
            items.append(entry)
            _save_items(data_file, items)
            self._send_json(201, entry)

    server = ThreadingHTTPServer((host, port), Handler)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Note service CLI and HTTP server")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_check = sub.add_parser("check")
    p_check.add_argument("--input", required=True)

    p_serve = sub.add_parser("serve")
    p_serve.add_argument("--host", default="127.0.0.1")
    p_serve.add_argument("--port", type=int, default=8080)
    p_serve.add_argument("--data", type=Path, default=Path("./data"))

    args = parser.parse_args(argv)
    if args.cmd == "check":
        print(json.dumps(summarize_input(args.input)))
        return 0
    if args.cmd == "serve":
        serve(args.host, args.port, args.data)
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
