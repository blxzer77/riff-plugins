"""In-memory multi-tenant chunk store with coarse topic embeddings."""

from __future__ import annotations

from dataclasses import dataclass
import math


@dataclass(frozen=True)
class UserContext:
    user_id: str
    tenant_id: str
    roles: frozenset[str]


@dataclass(frozen=True)
class Chunk:
    doc_id: str
    chunk_id: str
    title: str
    tenant_id: str
    allowed_roles: frozenset[str]  # empty means all roles in the tenant
    text: str
    embedding: tuple[float, ...]


def cosine(a: tuple[float, ...], b: tuple[float, ...]) -> float:
    dot = sum(x * y for x, y in zip(a, b))
    na = math.sqrt(sum(x * x for x in a))
    nb = math.sqrt(sum(y * y for y in b))
    return dot / (na * nb) if na and nb else 0.0


class ChunkStore:
    def __init__(self, chunks: list[Chunk]):
        self._chunks = list(chunks)

    def all_chunks(self) -> list[Chunk]:
        return list(self._chunks)

    def embed_query(self, query: str) -> tuple[float, ...]:
        q = query.lower()
        return (
            1.0 if any(w in q for w in ("error", "fail", "crash", "code", "err-")) else 0.1,
            1.0 if any(w in q for w in ("hr", "salary", "payroll", "leave")) else 0.1,
            1.0 if any(w in q for w in ("deploy", "release", "rollback")) else 0.1,
            1.0 if any(w in q for w in ("billing", "invoice", "refund")) else 0.1,
        )
