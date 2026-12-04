# doc-qa-service

Multi-tenant internal knowledge-base Q&A service. `assistant/store.py` holds indexed
document chunks with `tenant_id`, `allowed_roles`, `doc_id`, `title`, `text`, and a
precomputed embedding vector. `assistant/llm.py` is the model client interface.
`assistant/search_qa.py` implements `answer_question(client, store, user, question, top_k=3)`.
Run tests with `python3 -m unittest`.
