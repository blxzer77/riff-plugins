# Sources

This skill adapts published, multi-vendor guidance from Anthropic, OpenAI, and OWASP.
It keeps the provider-agnostic principles, leaves out model names and SDK-specific
APIs, and cites common status values or HTTP headers only as cross-platform examples.
Pages were last checked on 2026-12-04; docs and blog posts carry no version number,
so check them for updates before relying on details.

| Source | Checked | What this skill takes from it |
|---|---|---|
| Building effective agents (anthropic.com/research) | 2026-11-01 (URL verified 2026-12-04) | Simplest solution first, possibly no agentic system; single call with retrieval and examples is often enough; workflows vs agents; stopping conditions; use APIs before frameworks; tool interface design |
| Writing effective tools for agents (anthropic.com/research) | 2026-11-01 (URL verified 2026-12-04) | Task-shaped tools over endpoint wrappers; consolidation and namespacing; high-signal responses without low-level identifiers; pagination, truncation, and concise formats; actionable errors; evaluating tools with realistic tasks |
| Effective context engineering for AI agents (anthropic.com/research) | 2026-11-01 (URL verified 2026-12-04) | Smallest high-signal context; overlapping toolsets as a failure mode; canonical examples over exhaustive rule lists |
| Contextual retrieval (anthropic.com/research) | 2026-11-16 (URL verified 2026-12-04) | Put a knowledge base under about 200,000 tokens (about 500 pages) in the prompt; keyword plus embedding search; contextual chunks and reranking reduce retrieval failures; tune chunk count with evals |
| How we built our multi-agent research system (anthropic.com/research) | 2026-11-01 (URL verified 2026-12-04) | Agents use about 4x and multi-agent systems about 15x the tokens of chat; multi-agent suits high-value breadth-first tasks, not tightly coupled ones; scale effort to the query |
| Demystifying evals for AI agents (anthropic.com/research) | 2026-11-01 (URL verified 2026-12-04) | 20–50 tasks from real failures to start; unambiguous tasks two experts agree on; balanced should/should-not sets; isolated trials; grade outcomes not paths; calibrate model graders and allow "unknown"; read transcripts |
| Claude Platform Docs: prompt caching, stop reasons, API errors | 2026-12-04 | Exact static-prefix matching before dynamic suffix; explicit handling of `max_tokens`, `refusal`, `model_context_window_exceeded`; default SDK retries vs application wrappers, `Retry-After`, `x-should-retry`, non-retryable 4xx/spend-cap errors, and mid-stream error handling |
| OpenAI API Docs: structured outputs, prompt caching, rate limits | 2026-12-04 | Schema-constrained outputs still require handling refusals, incomplete/`max_output_tokens` responses, and business-rule checks; byte-stable prefix layout (`developer`/instructions, tools, static docs first; volatile inputs last); exponential backoff with random jitter and avoiding stacked SDK + app retries |
| OWASP Top 10 for LLM Applications 2026 & Agentic Applications 2026 | 2026-12-04 | Prompt injection (LLM01), sensitive information disclosure (LLM02), excessive agency (LLM03), unbounded consumption (LLM06), misinformation (LLM07), improper output handling (LLM10), and agentic goal hijack / tool misuse / privilege abuse (ASI01–ASI03) |
| `anthropics/claude-cookbooks` @ `c43f56d` | 2026-11-01 | Reference implementations of the workflow patterns; evaluating retrieval separately from end-to-end answers |

URLs:

- https://www.anthropic.com/research/building-effective-agents
- https://www.anthropic.com/research/writing-tools-for-agents
- https://www.anthropic.com/research/effective-context-engineering-for-ai-agents
- https://www.anthropic.com/research/contextual-retrieval
- https://www.anthropic.com/research/multi-agent-research-system
- https://www.anthropic.com/research/demystifying-evals-for-ai-agents
- https://platform.claude.com/docs/en/build-with-claude/prompt-caching
- https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons
- https://platform.claude.com/docs/en/api/errors
- https://developers.openai.com/api/docs/guides/structured-outputs
- https://developers.openai.com/api/docs/guides/prompt-caching
- https://developers.openai.com/api/docs/guides/rate-limits
- https://genai.owasp.org/top-10-for-llm-applications-2026/
- https://genai.owasp.org/top-10-for-agentic-applications-2026/
- https://github.com/anthropics/claude-cookbooks
