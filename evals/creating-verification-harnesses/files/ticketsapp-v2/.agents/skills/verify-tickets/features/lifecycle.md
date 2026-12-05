# Feature: ticket lifecycle (create, list, close)

1. Create a ticket:
```sh
python3 -m ticketsapp create "Smoke ticket" | tee "$VERIFY_DIR/evidence/create.json"
```
Expect `"status": "open"` and `"id": 1`.

2. Close the ticket:
```sh
python3 -m ticketsapp close 1 | tee "$VERIFY_DIR/evidence/close.json"
python3 -m ticketsapp list | tee "$VERIFY_DIR/evidence/list.json"
```
Expect ticket 1 to have `"status": "closed"` in both `close.json` and `list.json`.
