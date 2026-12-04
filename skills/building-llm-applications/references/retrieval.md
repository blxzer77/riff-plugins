# Retrieval

Verified on 2026-12-04.

## Do you need it

If the knowledge base fits comfortably in the model's context (rule of thumb, checked
2026-12-04: under about 200,000 tokens, roughly 500 pages), putting all of it in the
prompt is often simpler and more accurate than retrieval; prompt caching keeps
repeated cost and latency down. Choose retrieval when the material is too large,
differs per user or tenant, or changes faster than you can rebuild the prompt.

## Design

- Filter by authorization (tenant, workspace, roles, document ACL) in code before
  content is scored or reaches the model. Retrieval and prompts are never
  access-control layers.
- Deliver retrieved chunks in the user or tool channel as clearly delimited,
  escaped or JSON-encoded data—not spliced into the system or developer prompt. That
  keeps untrusted document text out of the instruction channel and preserves static
  system-prompt prefix caching across queries.
- Keep source identifiers and metadata through chunking, and validate citations in
  code: return only document IDs that were actually retrieved and authorized, and
  drop or reject fabricated citations.
- Combine keyword search with embeddings; keyword search catches exact identifiers,
  error codes, and names that embeddings miss. Adding context to each chunk before
  indexing and reranking the candidates both reduce retrieval failures further.
- How many chunks to pass, and how large, depends on the corpus. Tune both on the
  eval set rather than copying a default, and cap chunk count and total context size.
- Decide what happens when nothing relevant is found (or when the model signals the
  context does not cover the question), and return that as a distinct result with no
  citations rather than guessing.

## Failure cases to test

Empty results, a question outside the corpus, exact error codes or IDs, deleted or
superseded documents, conflicting versions, documents the user may not see (other
tenants or restricted roles), duplicate chunks, and documents containing planted
instructions or closing delimiter tags.
