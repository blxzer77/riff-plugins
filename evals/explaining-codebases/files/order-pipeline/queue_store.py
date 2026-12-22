"""In-memory FIFO queue decoupling ingress from worker execution."""

from __future__ import annotations

from collections import deque


class OrderQueue:
    def __init__(self) -> None:
        self._items: deque[dict] = deque()

    def enqueue(self, item: dict) -> None:
        self._items.append(dict(item))

    def dequeue(self) -> dict | None:
        return self._items.popleft() if self._items else None
