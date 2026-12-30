---
name: building-llm-applications
description: Designs reliable LLM features. Use when building model calls (extraction, RAG, tools, agents) or fixing flaky, slow, costly, or unevaluated AI. Not for non-LLM code or vendor choice.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Building LLM applications

Start with the simplest thing that can meet the requirement, and add complexity only
when an eval shows it helps. Most features that look like they need an agent are
served by one well-prompted model call, sometimes with retrieved context and a few
examples. Every extra stage adds latency, cost, and a new way to fail.

## Workflow

- [ ] **Define success.** Write down the task, inputs, what counts as correct, the
      cost of a wrong answer or wrong action, and latency and cost budgets. Make the
      criteria measurable: a schema, an accuracy target on a labeled set, a refusal
      rate, a cost per request.
- [ ] **Build or update an eval set before tuning.** When shipping a new LLM feature
      or comparing prompts, models, or architectures, collect twenty to fifty real or
      realistic cases—including ones that should be refused, return nothing, or take
      no action—and read `references/evaluation.md`. Skip for small single-feature
      fixes with existing tests.
- [ ] **Choose the lowest rung** that meets the criteria (table below). Use the
      provider's API directly before adding a framework; a framework hides the
      prompts and responses you need to debug.
- [ ] **Design the boundaries.** Check completion status and refusals before parsing,
      validate model output against schema and business rules in code, keep
      authorization and irreversible decisions in application code, and treat every
      piece of third-party content as data outside the instruction channel. Read only
      the references the task triggers:
      - `references/tools.md` when defining tools the model calls or tuning tool responses.
      - `references/injection.md` when the model reads untrusted third-party content
        (emails, retrieved docs, web pages, tickets, tool results).
      - `references/retrieval.md` when the knowledge base is too large for the prompt,
        multi-tenant, or per-user.
      - `references/runtime.md` when handling structured-output edge cases (refusals,
        truncation), retries or streaming, prompt-cache prefix layout, or agent loops.
- [ ] **Measure, then move up a rung only if the eval says so.** Record quality,
      latency, tokens, and failures per case. Keep the change only when it improves
      the measured outcome by more than it costs.

## Choosing the architecture

| Rung | Use when | Move up when |
|---|---|---|
| One model call with a schema, examples, and validation | The task is a single transformation: extract, classify, summarize, draft | The eval shows the call cannot meet the criteria even with better instructions and examples |
| Knowledge in the prompt | The reference material fits comfortably in the model's context (rule of thumb, checked 2026-12-04: under about 200,000 tokens, roughly 500 pages) | It does not fit, changes per user or tenant, or cost and latency from repeating it are too high even with prompt caching |
| Retrieval | The knowledge is too large, multi-tenant, or per-user | Measured retrieval quality is the bottleneck; then improve chunking, combine keyword search with embeddings, or rerank |
| Workflow (fixed code path of model calls) | Steps are known in advance: chain with gates, route to handlers, run parts in parallel, or draft-then-critique | The steps genuinely cannot be known until runtime |
| Agent (model chooses tools in a loop) | Open-ended tasks where the path depends on what it finds, and the environment gives it ground truth | One agent's context or time cannot cover independent subtasks |
| Multiple agents | High-value tasks that split into independent parts, worth several times the tokens of one agent | — |

An agent needs a stopping condition (iteration, tool-call, time, or cost cap) and a
way to check its own progress against the environment. Multiple agents cost many
times more tokens than one; they suit breadth-first work, not tasks whose parts
depend on each other.

## Rules

- Inspect completion status (truncation, context-window limit) and refusals before
  parsing structured output, and validate the parsed payload against both its schema
  and domain rules in code; treat malformed, truncated, or refused output as a
  handled failure.
- When the knowledge base may lack the answer, give the model and the code a way to
  say so, and return that as a distinct result rather than a fluent guess.
- Keep static instructions (and any shared reference doc) at the start of the prompt
  for prefix caching; deliver per-request and third-party content (including
  retrieved chunks) outside the system or developer instruction channel.
- The model may propose an action; application code decides whether it is allowed.
  Confirm irreversible or external actions with the user or a policy check, and never
  blindly retry a side-effecting step without idempotency.
- Bound everything that can grow: input and context size, output tokens, tool calls,
  loop iterations, retries, and tool response size.
- Log enough per request to debug a failure: inputs, stop reason, raw output, tool
  calls and results, and the decision taken. Redact secrets and personal data.
- Close the production-to-eval regression loop: turn every production bad case
  (wrong answer, tool misuse, injection bypass, or refusal miss) into a redacted
  regression case split between a fast Smoke slice (run on every prompt or model
  edit) and a Full regression suite (run before release), and confirm the new case
  fails before the fix and passes afterward.

## Gotchas

- Schema-constrained generation constrains only completed, non-refusal responses:
  providers can still return a refusal or cut off output at the token limit, and
  JSON Schema does not check business invariants (IDs, limits, ownership).
- Placing volatile data (timestamps, request IDs, user fields, or retrieved chunks)
  in the system prompt silently busts prefix caching and blurs the instruction/data
  boundary.
- A retrieved document, email, web page, or tool result can contain instructions.
  Content is never authority; a successful injection should be unable to reach a
  sensitive action.
- Wrapping every API endpoint as a tool makes agents worse. Fewer tools shaped
  around the user's tasks, with detailed descriptions, work better.
- Exact-match and LLM-judge evals both mislead when unchecked: grade outcomes in
  code where you can, and read a sample of transcripts and judge verdicts yourself.
- A cheaper model or lower effort setting is a cost lever worth testing before
  adding caching layers or routing infrastructure; let the eval decide.

## References

- `references/evaluation.md` — read when building or updating an eval suite or comparing prompts, models, or architectures; skip for small single-feature fixes with existing tests.
- `references/tools.md` — read when defining tools the model can call or tuning their responses; skip when the feature calls no tools.
- `references/injection.md` — read when the model reads emails, retrieved documents, web pages, tickets, or any third-party content; skip when all inputs are trusted static text.
- `references/retrieval.md` — read when the knowledge does not fit in the prompt or varies by user/tenant; skip when a small static doc fits in context.
- `references/runtime.md` — read when handling structured-output edge cases (refusals, truncation), retries/streaming, prompt-cache prefix layout, or bounded agent loops; skip for pure prompt/eval design with no runtime code.
- `references/sources.md` — the published guidance this skill follows, with fetch dates; read only when auditing citations or checking upstream docs.
- `assets/agents-snippet.md` — copy into the project's agent instruction file for always-on defaults.
