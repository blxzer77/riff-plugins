import argparse
import json
import os
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from ticketsapp import VERSION


def load_store(data_dir: Path) -> list[dict]:
    p = data_dir / "tickets.json"
    if not p.exists():
        return []
    return json.loads(p.read_text(encoding="utf-8"))


def save_store(data_dir: Path, rows: list[dict]) -> None:
    data_dir.mkdir(parents=True, exist_ok=True)
    (data_dir / "tickets.json").write_text(json.dumps(rows, indent=2) + "\n", encoding="utf-8")


def make_handler(data_dir: Path):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass

        def _send(self, code: int, obj):
            body = json.dumps(obj).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path == "/readyz":
                return self._send(200, {"ok": True, "version": VERSION, "data": str(data_dir)})
            if self.path == "/tickets":
                return self._send(200, load_store(data_dir))
            return self._send(404, {"error": "not found"})

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8") if length else "{}"
            payload = json.loads(raw) if raw.strip() else {}
            if self.path == "/tickets":
                rows = load_store(data_dir)
                nxt = max((r["id"] for r in rows), default=0) + 1
                item = {"id": nxt, "title": payload["title"], "status": "open"}
                rows.append(item)
                save_store(data_dir, rows)
                return self._send(201, item)
            if self.path.startswith("/tickets/") and self.path.endswith("/close"):
                tid = int(self.path.split("/")[2])
                rows = load_store(data_dir)
                for r in rows:
                    if r["id"] == tid:
                        r["status"] = "open"
                        save_store(data_dir, rows)
                        return self._send(200, r)
                return self._send(404, {"error": "not found"})
            return self._send(404, {"error": "not found"})

    return Handler


def req(method: str, path: str, body=None):
    base = os.environ.get("TICKETS_URL", "http://127.0.0.1:8780").rstrip("/")
    data = json.dumps(body).encode("utf-8") if body is not None else None
    r = urllib.request.Request(
        base + path,
        data=data,
        method=method,
        headers={"Content-Type": "application/json"} if data else {},
    )
    with urllib.request.urlopen(r, timeout=5) as resp:
        return json.loads(resp.read().decode("utf-8"))


def main():
    p = argparse.ArgumentParser(prog="ticketsapp")
    sub = p.add_subparsers(dest="cmd", required=True)
    sp = sub.add_parser("serve")
    sp.add_argument("--port", type=int, default=8780)
    sp.add_argument("--data", default="./data")
    cp = sub.add_parser("create")
    cp.add_argument("title")
    sub.add_parser("list")
    clp = sub.add_parser("close")
    clp.add_argument("id", type=int)
    args = p.parse_args()
    if args.cmd == "serve":
        data_dir = Path(args.data).resolve()
        srv = HTTPServer(("127.0.0.1", args.port), make_handler(data_dir))
        srv.serve_forever()
    elif args.cmd == "create":
        print(json.dumps(req("POST", "/tickets", {"title": args.title})))
    elif args.cmd == "list":
        print(json.dumps(req("GET", "/tickets")))
    elif args.cmd == "close":
        print(json.dumps(req("POST", f"/tickets/{args.id}/close")))


if __name__ == "__main__":
    main()
