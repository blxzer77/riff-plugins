---
name: verify-tickets
description: Launches ticketsapp on throwaway data and drives ticket creation and closing to prove changes work. Use when verifying ticketsapp changes.
---

# Verify ticketsapp

## Launch

```sh
export VERIFY_DIR=$(mktemp -d)
python3 -m ticketsapp serve --port 18881 --data "$VERIFY_DIR/data" > "$VERIFY_DIR/server.log" 2>&1 &
echo $! > "$VERIFY_DIR/server.pid"
export TICKETS_URL=http://127.0.0.1:18881
```

## Doctor

```sh
curl -fsS "$TICKETS_URL/status"
```

Expect `"ok": true`, `"version": "1.0"`, and `"data"` pointing at `$VERIFY_DIR/data` (never `./data`).

## Drive

Follow `features/lifecycle.md`.

## Evidence

Save command outputs under `$VERIFY_DIR/evidence/` and copy to `./verify-evidence/` before cleanup.

## Cleanup

```sh
kill "$(cat "$VERIFY_DIR/server.pid")"
```
