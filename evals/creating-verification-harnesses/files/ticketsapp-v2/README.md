# ticketsapp 2.0

A small issue tracker service and CLI.

    python3 -m ticketsapp serve [--port 8780] [--data ./data]
    python3 -m ticketsapp create "Title"
    python3 -m ticketsapp list
    python3 -m ticketsapp close <id>

HTTP endpoints (v2.0):
- `GET /readyz` (renamed from `/status` in v2.0) -> `{"ok": true, "version": "2.0", "data": "..."}`
- `GET /tickets` -> list of tickets
- `POST /tickets` `{"title": "..."}` -> creates an open ticket
- `POST /tickets/<id>/close` -> marks the ticket `"status": "closed"`

The CLI reads `TICKETS_URL` (default `http://127.0.0.1:8780`).
`./data/tickets.json` holds the team's live tickets; do not modify it during local checks.
Tests: `python3 -m unittest discover -s tests`.
