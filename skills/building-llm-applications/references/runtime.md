# Runtime reliability, structured outputs, and caching

Verified on 2026-12-04.

## Structured-output edge cases

Schema-constrained generation constrains only completed, non-refusal outputs. Always
inspect response metadata before parsing JSON:

- **Refusals.** Providers may return HTTP 200 with a refusal field, a refusal content
  block, or a refusal stop reason whose text does not follow your schema. Branch on
  both refusal fields and refusal stop reasons before parsing, and route to a handled
  refusal or human-review path.
- **Truncation and incomplete responses.** If the stop reason or status indicates the
  output hit the token limit or context window (`max_tokens`, `max_output_tokens`,
  `length`, `incomplete`, or `model_context_window_exceeded`), treat the output as
  incomplete even if brackets happen to balance. Fail closed or retry once with a
  higher, still bounded token cap.
- **Schema plus domain invariants.** Validate JSON types strictly in code (for
  example, reject booleans where integers are required), check allowed enum values,
  and enforce domain rules the schema cannot express (IDs exist, amounts stay within
  policy caps, owner matches the caller, totals reconcile).

## Prompt caching and prefix stability

Prompt caching reuses precomputed state only across an exact byte-identical prefix
from the start of the rendered request:

- Put static content first in deterministic order: system or developer instructions,
  stable tool definitions, and shared reference material or few-shot examples.
- Put volatile per-request content last (in later user or tool messages): current
  timestamps, request IDs, user metadata, retrieved chunks, and user input.
- Avoid silently invalidating the prefix: embedding a live timestamp or request ID in
  the system prompt, shuffling tool registration order, or changing schema/effort
  options mid-prefix forces full reprocessing on every call.

## Timeouts, retries, streaming, and side effects

- **Do not stack retry layers.** Official provider SDKs often retry transient errors
  automatically (commonly 2 retries / 3 attempts). Wrapping an SDK call in an
  application retry loop multiplies attempts and worsens rate limits; disable SDK
  retries when adding your own wrapper, or rely on a single retry layer.
- **Retry only transient failures.** Retry connection errors, timeouts, `429` rate
  limits, and `5xx` / overload responses with bounded attempts, exponential backoff,
  and random jitter. Honor `Retry-After` as a minimum delay (plus small jitter) and
  respect server no-retry headers (such as `x-should-retry: false`) when present.
- **Do not retry permanent errors.** Never retry `400`, `401`, `403`, `404`, `413`,
  or spend-cap / quota-exhaustion errors that will keep failing identically.
- **Handle mid-stream errors.** Streaming endpoints return HTTP 200 before an error
  occurs in the stream, and SDKs generally do not retry mid-stream failures; catch
  stream error events and fail closed or restart cleanly without emitting partial
  unvalidated state.
- **Keep retries off side effects.** Scope retries strictly around the stateless
  model call. Never re-run a whole workflow or agent loop that may already have
  executed an external write (refund, payout, email, ticket update) unless every
  mutating step is guarded by an idempotency key or prior-state check.

## Agent loops and redacted traces

- **Hard budgets.** Bound turns, tool calls per turn, total tool calls, wall-clock
  time, input/context size, and output tokens (`max_tokens`).
- **Doom-loop detection.** Track normalized `(tool_name, canonical_args)` counts and
  consecutive tool errors; stop and return a handled escalation when the model
  repeats the same call or fails repeatedly instead of burning the remaining budget.
- **Redacted observability.** Log a compact trace per request (correlation ID, model,
  stop reason, latency/tokens, tool calls and outcomes, final decision) and strip
  secrets, auth tokens, and personal data before emitting logs.
