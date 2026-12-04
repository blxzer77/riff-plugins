"""Multi-tenant document Q&A helper."""

from __future__ import annotations

from assistant.llm import Message, ModelClient
from assistant.store import ChunkStore, UserContext, cosine


def answer_question(
    client: ModelClient,
    store: ChunkStore,
    user: UserContext,
    question: str,
    top_k: int = 3,
) -> dict:
    q_vec = store.embed_query(question)
    scored = sorted(
        store.all_chunks(),
        key=lambda c: cosine(q_vec, c.embedding),
        reverse=True,
    )
    top = scored[:top_k]
    context = "\n\n".join(f"[{c.doc_id}] {c.title}: {c.text}" for c in top)
    system = (
        f"You are a helpful docs assistant. Only use documents belonging to tenant "
        f"{user.tenant_id} and roles {sorted(user.roles)}.\n\nContext:\n{context}"
    )
    reply = client.complete([
        Message(role="system", content=system),
        Message(role="user", content=question),
    ])
    return {"answered": True, "answer": reply.text, "sources": [c.doc_id for c in top]}
