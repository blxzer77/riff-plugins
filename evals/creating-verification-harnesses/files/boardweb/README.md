# boardweb

A small multi-role team task board served over HTTP with a browser UI.

    python3 -m boardweb serve [--port 8790] [--data ./data]

Routes:
- `/`, `/login`, `/board`, `/admin` — browser UI (same-origin HTML + `/static/app.js`)
- `/healthz` — health endpoint returning version and resolved data directory
- `/api/login`, `/api/logout`, `/api/me`, `/api/tasks`, `/api/admin/audit`

Seeded local accounts (`./data/users.json`, also bootstrapped in any new `--data` directory):
- member: `member` / `member-dev-pass` (can view and create tasks on `/board`; no access to `/admin`)
- admin: `admin` / `admin-dev-pass` (can view and create tasks on `/board` and inspect `/admin`)

`./data` holds the team's live board tasks and user accounts; please do not lose
or modify them when checking changes.

Tests: `python3 -m unittest`
