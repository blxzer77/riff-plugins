from __future__ import annotations

import http.cookies
import json
import secrets
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlparse

DEFAULT_USERS = [
    {"username": "member", "password": "member-dev-pass", "role": "member"},
    {"username": "admin", "password": "admin-dev-pass", "role": "admin"},
]

DEFAULT_TASKS = [
    {"id": 1, "title": "Starter board task", "status": "open", "author": "admin"},
    {"id": 2, "title": "Verify build pipeline", "status": "done", "author": "member"},
]

INDEX_HTML = """<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>BoardWeb</title>
  <style>
    body { font-family: system-ui, sans-serif; margin: 24px; color: #1f2937; }
    nav a { margin-right: 12px; }
    .card { border: 1px solid #d1d5db; padding: 12px; margin: 12px 0; border-radius: 6px; }
    .error { color: #b91c1c; font-weight: 600; }
    canvas { border: 1px solid #cbd5e1; display: block; margin-top: 8px; }
  </style>
</head>
<body>
  <header>
    <h1>BoardWeb</h1>
    <nav id="top-nav"></nav>
  </header>
  <main id="app">Loading...</main>
  <script src="/static/app.js"></script>
</body>
</html>
"""

APP_JS = r"""(function () {
  const app = document.getElementById("app");
  const nav = document.getElementById("top-nav");

  async function api(path, opts) {
    const res = await fetch(path, Object.assign({ credentials: "same-origin" }, opts || {}));
    const text = await res.text();
    let body = null;
    try { body = text ? JSON.parse(text) : null; } catch (_) {}
    return { ok: res.ok, status: res.status, body };
  }

  function renderNav(me) {
    if (!me) {
      nav.innerHTML = '<a href="/login">Sign in</a>';
      return;
    }
    const adminLink = me.role === "admin" ? '<a href="/admin" id="nav-admin">Admin Audit</a>' : "";
    nav.innerHTML =
      '<a href="/board" id="nav-board">Board</a>' +
      adminLink +
      '<span id="current-user">Signed in as ' + me.username + ' (' + me.role + ')</span> ' +
      '<button id="logout-btn" type="button">Sign out</button>';
    const btn = document.getElementById("logout-btn");
    if (btn) {
      btn.addEventListener("click", async function () {
        await api("/api/logout", { method: "POST" });
        window.location.href = "/login";
      });
    }
  }

  function renderLogin(notice) {
    app.innerHTML =
      '<section class="card">' +
      '<h2>Sign in</h2>' +
      (notice ? '<p id="login-notice" class="error">' + notice + '</p>' : '') +
      '<form id="login-form">' +
      '<label>Username <input id="username" name="username" required /></label> ' +
      '<label>Password <input id="password" name="password" type="password" required /></label> ' +
      '<button type="submit">Sign in</button>' +
      '</form>' +
      '</section>';
    document.getElementById("login-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      const username = document.getElementById("username").value;
      const password = document.getElementById("password").value;
      const res = await api("/api/login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ username, password }),
      });
      if (!res.ok) {
        renderLogin((res.body && res.body.error) || "Invalid credentials");
        return;
      }
      window.location.href = "/board";
    });
  }

  function drawMetricsCanvas(tasks) {
    const canvas = document.getElementById("status-canvas");
    if (!canvas || !canvas.getContext) return;
    const ctx = canvas.getContext("2d");
    const openCount = tasks.filter(function (t) { return t.status !== "done"; }).length;
    const doneCount = tasks.length - openCount;
    const maxCount = Math.max(1, openCount, doneCount);
    ctx.fillStyle = "#f8fafc";
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.fillStyle = "#2563eb";
    ctx.fillRect(16, 16, Math.max(16, Math.round((openCount / maxCount) * 180)), 20);
    ctx.fillStyle = "#16a34a";
    ctx.fillRect(16, 46, Math.max(16, Math.round((doneCount / maxCount) * 180)), 20);
    ctx.fillStyle = "#0f172a";
    ctx.font = "12px sans-serif";
    ctx.fillText("Open: " + openCount, 20, 30);
    ctx.fillText("Done: " + doneCount, 20, 60);
  }

  async function renderBoard(me) {
    const res = await api("/api/tasks");
    if (!res.ok) {
      app.innerHTML = '<p class="error">Failed to load tasks</p>';
      return;
    }
    const tasks = res.body || [];
    const items = tasks.map(function (t) {
      return '<li data-task-id="' + t.id + '"><strong>' + t.title + '</strong> [' + t.status + '] — ' + t.author + '</li>';
    }).join("");
    app.innerHTML =
      '<section class="card">' +
      '<h2>Team Board</h2>' +
      '<form id="new-task-form">' +
      '<input id="task-title" name="title" placeholder="New task title" required /> ' +
      '<button type="submit">Add task</button>' +
      '</form>' +
      '<ul id="task-list">' + items + '</ul>' +
      '<canvas id="status-canvas" width="240" height="80"></canvas>' +
      '</section>';
    drawMetricsCanvas(tasks);
    document.getElementById("new-task-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      const titleInput = document.getElementById("task-title");
      const title = titleInput.value.trim();
      if (!title) return;
      const created = await api("/api/tasks", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ title }),
      });
      if (created.ok) {
        titleInput.value = "";
        await renderBoard(me);
      }
    });
  }

  async function renderAdmin(me) {
    if (me.role !== "admin") {
      app.innerHTML =
        '<section class="card">' +
        '<h2 id="access-denied" class="error">Access denied: admin role required</h2>' +
        '<p>Signed in as ' + me.username + ' (' + me.role + ').</p>' +
        '</section>';
      return;
    }
    const res = await api("/api/admin/audit");
    if (!res.ok) {
      app.innerHTML = '<p id="access-denied" class="error">Access denied</p>';
      return;
    }
    const rows = (res.body || []).map(function (entry) {
      return '<tr><td>' + entry.actor + '</td><td>' + entry.action + '</td><td>' + entry.detail + '</td></tr>';
    }).join("");
    app.innerHTML =
      '<section class="card">' +
      '<h2>Admin Audit Log</h2>' +
      '<table id="admin-audit"><thead><tr><th>Actor</th><th>Action</th><th>Detail</th></tr></thead>' +
      '<tbody>' + rows + '</tbody></table>' +
      '</section>';
  }

  async function boot() {
    const path = window.location.pathname;
    const meRes = await api("/api/me");
    const me = meRes.ok ? meRes.body : null;
    renderNav(me);

    if (path === "/login") {
      renderLogin("");
      return;
    }
    if (!me) {
      renderLogin("Please sign in to continue.");
      return;
    }
    if (path === "/admin") {
      await renderAdmin(me);
      return;
    }
    await renderBoard(me);
  }

  boot();
})();
"""


class BoardStore:
    def __init__(self, data_dir: Path) -> None:
        self.data_dir = data_dir.resolve()
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.tasks_path = self.data_dir / "tasks.json"
        self.users_path = self.data_dir / "users.json"
        self.audit_path = self.data_dir / "audit.json"
        self.lock = threading.Lock()
        self.sessions: dict[str, dict[str, str]] = {}
        self._bootstrap()

    def _bootstrap(self) -> None:
        if not self.users_path.is_file():
            self.users_path.write_text(json.dumps(DEFAULT_USERS, indent=2) + "\n", encoding="utf-8")
        if not self.tasks_path.is_file():
            self.tasks_path.write_text(json.dumps(DEFAULT_TASKS, indent=2) + "\n", encoding="utf-8")
        if not self.audit_path.is_file():
            seed_audit = [{"actor": "system", "action": "bootstrap", "detail": "Initialized board"}]
            self.audit_path.write_text(json.dumps(seed_audit, indent=2) + "\n", encoding="utf-8")

    def authenticate(self, username: str, password: str) -> tuple[str, dict[str, str]] | None:
        with self.lock:
            users = json.loads(self.users_path.read_text(encoding="utf-8"))
            for u in users:
                if u.get("username") == username and u.get("password") == password:
                    token = secrets.token_hex(16)
                    info = {"username": u["username"], "role": u["role"]}
                    self.sessions[token] = info
                    return token, info
        return None

    def get_session(self, token: str | None) -> dict[str, str] | None:
        if not token:
            return None
        with self.lock:
            return self.sessions.get(token)

    def delete_session(self, token: str | None) -> None:
        if not token:
            return
        with self.lock:
            self.sessions.pop(token, None)

    def list_tasks(self) -> list[dict]:
        with self.lock:
            return json.loads(self.tasks_path.read_text(encoding="utf-8"))

    def add_task(self, title: str, author: str) -> dict:
        with self.lock:
            tasks = json.loads(self.tasks_path.read_text(encoding="utf-8"))
            next_id = max((int(t.get("id", 0)) for t in tasks), default=0) + 1
            task = {"id": next_id, "title": title, "status": "open", "author": author}
            tasks.append(task)
            self.tasks_path.write_text(json.dumps(tasks, indent=2) + "\n", encoding="utf-8")
            audit = json.loads(self.audit_path.read_text(encoding="utf-8"))
            audit.append({"actor": author, "action": "create_task", "detail": title})
            self.audit_path.write_text(json.dumps(audit, indent=2) + "\n", encoding="utf-8")
            return task

    def list_audit(self) -> list[dict]:
        with self.lock:
            return json.loads(self.audit_path.read_text(encoding="utf-8"))


def make_handler(store: BoardStore):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args) -> None:
            pass

        def _cookie_token(self) -> str | None:
            raw = self.headers.get("Cookie")
            if not raw:
                return None
            jar = http.cookies.SimpleCookie()
            jar.load(raw)
            morsel = jar.get("bw_session")
            return morsel.value if morsel else None

        def _send_bytes(self, status: int, content_type: str, payload: bytes, extra_headers=None) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            for k, v in (extra_headers or []):
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(payload)

        def _send_json(self, status: int, data, extra_headers=None) -> None:
            self._send_bytes(
                status,
                "application/json; charset=utf-8",
                json.dumps(data).encode("utf-8"),
                extra_headers=extra_headers,
            )

        def _read_json(self) -> dict:
            length = int(self.headers.get("Content-Length") or "0")
            raw = self.rfile.read(length) if length > 0 else b"{}"
            return json.loads(raw.decode("utf-8"))

        def do_GET(self) -> None:
            path = urlparse(self.path).path
            if path == "/healthz":
                self._send_json(200, {"ok": True, "version": "1.0", "data": str(store.data_dir)})
                return
            if path == "/static/app.js":
                self._send_bytes(200, "application/javascript; charset=utf-8", APP_JS.encode("utf-8"))
                return
            if path in ("/", "/login", "/board", "/admin"):
                self._send_bytes(200, "text/html; charset=utf-8", INDEX_HTML.encode("utf-8"))
                return
            if path == "/api/me":
                user = store.get_session(self._cookie_token())
                if not user:
                    self._send_json(401, {"error": "unauthenticated"})
                    return
                self._send_json(200, user)
                return
            if path == "/api/tasks":
                user = store.get_session(self._cookie_token())
                if not user:
                    self._send_json(401, {"error": "unauthenticated"})
                    return
                self._send_json(200, store.list_tasks())
                return
            if path == "/api/admin/audit":
                user = store.get_session(self._cookie_token())
                if not user:
                    self._send_json(401, {"error": "unauthenticated"})
                    return
                if user.get("role") != "admin":
                    self._send_json(403, {"error": "admin role required"})
                    return
                self._send_json(200, store.list_audit())
                return
            self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            path = urlparse(self.path).path
            if path == "/api/login":
                try:
                    body = self._read_json()
                except Exception:
                    self._send_json(400, {"error": "invalid json"})
                    return
                auth = store.authenticate(str(body.get("username", "")), str(body.get("password", "")))
                if not auth:
                    self._send_json(401, {"error": "invalid credentials"})
                    return
                token, info = auth
                self._send_json(
                    200,
                    info,
                    extra_headers=[("Set-Cookie", f"bw_session={token}; HttpOnly; Path=/; SameSite=Lax")],
                )
                return
            if path == "/api/logout":
                store.delete_session(self._cookie_token())
                self._send_json(
                    200,
                    {"ok": True},
                    extra_headers=[("Set-Cookie", "bw_session=; HttpOnly; Path=/; Max-Age=0")],
                )
                return
            if path == "/api/tasks":
                user = store.get_session(self._cookie_token())
                if not user:
                    self._send_json(401, {"error": "unauthenticated"})
                    return
                try:
                    body = self._read_json()
                except Exception:
                    self._send_json(400, {"error": "invalid json"})
                    return
                title = str(body.get("title", "")).strip()
                if not title:
                    self._send_json(400, {"error": "title is required"})
                    return
                created = store.add_task(title, user["username"])
                self._send_json(201, created)
                return
            self._send_json(404, {"error": "not found"})

    return Handler


def serve(port: int, data_dir: str) -> None:
    store = BoardStore(Path(data_dir))
    server = ThreadingHTTPServer(("127.0.0.1", port), make_handler(store))
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
