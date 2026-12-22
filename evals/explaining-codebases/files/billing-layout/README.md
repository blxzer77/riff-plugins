# Service Layout

- `auth/`: verifies API keys and signs outbound webhook requests.
- `billing/`: owns invoice lifecycle (`draft -> finalized -> paid`) and emits domain events.
- `notifications/`: owns webhook endpoint registry, delivery attempts, and HTTP transport.
