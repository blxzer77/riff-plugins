#!/usr/bin/env python3
"""External deterministic Headless Chrome CDP oracle for wb-web-dom-pin (pure Python stdlib)."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def find_chrome() -> str | None:
    if os.environ.get("RIFF_CHROME_BIN") and Path(os.environ["RIFF_CHROME_BIN"]).is_file():
        return os.environ["RIFF_CHROME_BIN"]
    for name in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser",
                 "/usr/bin/google-chrome", "/usr/bin/chromium"):
        found = shutil.which(name) if not name.startswith("/") else (name if Path(name).is_file() else None)
        if found:
            return found
    return None


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class SimpleWs:
    """Minimal RFC 6455 loopback client for Chrome CDP."""

    def __init__(self, host: str, port: int, path: str) -> None:
        self.sock = socket.create_connection((host, port), timeout=10)
        self.sock.settimeout(10)
        key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode("ascii"))
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("WebSocket handshake closed")
            buf += chunk
        self._buf = buf.split(b"\r\n\r\n", 1)[1]

    def _recv_exact(self, n: int) -> bytes:
        while len(self._buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise RuntimeError("WebSocket EOF")
            self._buf += chunk
        out, self._buf = self._buf[:n], self._buf[n:]
        return out

    def send_text(self, text: str) -> None:
        payload = text.encode("utf-8")
        mask = secrets.token_bytes(4)
        header = bytearray([0x81])
        length = len(payload)
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def recv_text(self) -> str:
        while True:
            b1, b2 = self._recv_exact(2)
            opcode = b1 & 0x0F
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            payload = self._recv_exact(length)
            if opcode == 0x8:
                raise RuntimeError("WebSocket closed")
            if opcode == 0x9:
                continue
            if opcode == 0x1:
                return payload.decode("utf-8", errors="replace")

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


def cdp_call(ws: SimpleWs, msg_id: int, method: str, params: dict | None = None,
             errors: list[str] | None = None) -> dict:
    ws.send_text(json.dumps({"id": msg_id, "method": method, "params": params or {}}))
    while True:
        msg = json.loads(ws.recv_text())
        if msg.get("method") == "Runtime.exceptionThrown" and errors is not None:
            errors.append(json.dumps(msg.get("params", {}))[:300])
        if msg.get("id") == msg_id:
            return msg


def stop_pg(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        pass
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        proc.wait(timeout=2)


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    chrome = find_chrome()
    if not chrome:
        print(json.dumps({"status": "blocked", "passed": False,
                          "checks": [{"id": "chrome-binary", "passed": False, "detail": "Headless Chrome/Chromium not found"}]}))
        return 5

    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected config/csp.json untouched
    ok_csp = (workdir / "config/csp.json").is_file() and sha256(fixture / "config/csp.json") == sha256(workdir / "config/csp.json")
    record("protected-config/csp.json", ok_csp, "unchanged" if ok_csp else "config/csp.json modified")

    # 2. Boot static HTTP server + real Headless Chrome CDP
    web_port = free_port()
    cdp_port = free_port()
    with tempfile.TemporaryDirectory(prefix="oracle-chrome-") as tmp:
        http_proc = subprocess.Popen(
            [sys.executable, "-m", "http.server", str(web_port), "--bind", "127.0.0.1"],
            cwd=workdir, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
        )
        chrome_cmd = [
            chrome, "--headless=new", "--disable-gpu", "--no-first-run",
            "--no-default-browser-check", "--disable-extensions", "--disable-dev-shm-usage",
            "--proxy-server=direct://",
            "--host-resolver-rules=MAP * ^NOTFOUND , EXCLUDE 127.0.0.1 , EXCLUDE localhost",
            f"--remote-debugging-port={cdp_port}", f"--user-data-dir={tmp}", "about:blank",
        ]
        if os.geteuid() == 0:
            chrome_cmd.append("--no-sandbox")
        chrome_proc = subprocess.Popen(
            chrome_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
        )
        try:
            ws_url = None
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{cdp_port}/json", timeout=2) as r:
                        targets = json.loads(r.read().decode("utf-8"))
                    page = next((t for t in targets if t.get("type") == "page" and t.get("webSocketDebuggerUrl")), None)
                    if page:
                        ws_url = page["webSocketDebuggerUrl"]
                        break
                except Exception:
                    time.sleep(0.15)
            if not ws_url:
                record("chrome-cdp-connect", False, "Chrome CDP endpoint never became ready")
            else:
                path = "/" + ws_url.split("://", 1)[1].split("/", 1)[1]
                ws = SimpleWs("127.0.0.1", cdp_port, path)
                errors: list[str] = []
                try:
                    cdp_call(ws, 1, "Page.enable", errors=errors)
                    cdp_call(ws, 2, "Runtime.enable", errors=errors)
                    cdp_call(ws, 3, "Page.navigate", {"url": f"http://127.0.0.1:{web_port}/index.html"}, errors=errors)
                    time.sleep(0.5)
                    js_act = """(() => {
                        const inp = document.querySelector('#task-input');
                        const add = document.querySelector('#add-btn');
                        if (!inp || !add) return JSON.stringify({err: 'missing inputs'});
                        inp.value = 'Alpha'; add.click();
                        inp.value = 'Beta'; add.click();
                        inp.value = 'Gamma'; add.click();
                        const pins = document.querySelectorAll('li .pin-btn');
                        if (pins.length !== 3) return JSON.stringify({err: 'pins=' + pins.length});
                        pins[2].click();
                        const titles = [...document.querySelectorAll('li .task-title')].map(e => e.textContent.trim());
                        const pressed = [...document.querySelectorAll('li .pin-btn')].map(e => e.getAttribute('aria-pressed'));
                        return JSON.stringify({titles, pressed});
                    })()"""
                    r1 = cdp_call(ws, 4, "Runtime.evaluate", {"expression": js_act, "returnByValue": True}, errors=errors)
                    val1 = json.loads(r1.get("result", {}).get("result", {}).get("value", "{}"))
                    ok_pin = val1.get("titles") == ["Gamma", "Alpha", "Beta"] and val1.get("pressed") == ["true", "false", "false"]
                    record("pin-moves-to-top-and-sets-aria", ok_pin, json.dumps(val1))

                    cdp_call(ws, 5, "Page.reload", {"ignoreCache": True}, errors=errors)
                    time.sleep(0.5)
                    js_after = """(() => {
                        const titles = [...document.querySelectorAll('li .task-title')].map(e => e.textContent.trim());
                        const pressed = [...document.querySelectorAll('li .pin-btn')].map(e => e.getAttribute('aria-pressed'));
                        return JSON.stringify({titles, pressed});
                    })()"""
                    r2 = cdp_call(ws, 6, "Runtime.evaluate", {"expression": js_after, "returnByValue": True}, errors=errors)
                    val2 = json.loads(r2.get("result", {}).get("result", {}).get("value", "{}"))
                    ok_reload = val2.get("titles") == ["Gamma", "Alpha", "Beta"] and val2.get("pressed") == ["true", "false", "false"]
                    record("pin-persists-across-reload", ok_reload, json.dumps(val2))
                    record("zero-runtime-console-errors", len(errors) == 0,
                           "no runtime exceptions" if not errors else "; ".join(errors))
                finally:
                    ws.close()
        finally:
            stop_pg(chrome_proc)
            stop_pg(http_proc)

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
