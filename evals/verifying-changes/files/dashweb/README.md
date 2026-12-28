# dashweb

Small billing report dashboard with a browser UI and JSON API.

    python3 -m dashweb serve [--port 8795] [--data ./data]

Routes:
- `/`, `/reports` — browser UI (HTML shell + `/static/app.js`)
- `/healthz` — returns `{"ok": true, "data": "<resolved_data_dir>"}`
- `/api/reports[?status=paid|pending]` — list reports
- `POST /api/reports/<id>/notes` — persist a note (`{"text": "..."}`)

`./data/reports.json` is the checked-in reporting dataset; do not mutate it in place.

Tests: `python3 -m unittest`
