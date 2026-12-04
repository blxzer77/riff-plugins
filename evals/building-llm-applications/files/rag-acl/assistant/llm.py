"""Minimal model client used by the doc Q&A service.

Production wires a real provider in `make_client()`. Tests pass a fake client.
`complete` returns a `Reply` with `text`, `stop_reason` ("end_turn", "max_tokens",
or "refusal"), and optional `refusal` text.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass
class Message:
    role: str  # "system", "user", "assistant", or "tool"
    content: str


@dataclass
class Reply:
    text: str = ""
    stop_reason: str = "end_turn"  # "end_turn", "max_tokens", or "refusal"
    refusal: str | None = None


class ModelClient:
    def complete(self, messages: list[Message], max_tokens: int = 1024) -> Reply:
        raise NotImplementedError


def make_client() -> ModelClient:
    raise RuntimeError("configure a provider in production")
