---
name: reframing-problems
description: Reframes vague ideas with domain terms, analogies, and throwaway prototypes. Use when ideas are blurry, learning expert terms, sharpening prompts, or prototyping forks. Not for reviewing-designs.
license: Apache-2.0
metadata:
  verified-on: "2026-12-21"
---

# Reframing problems

Vague problem statements produce generic architectures and shallow prompts because
neither the user nor the agent has named the exact problem class yet. Start from
the user's raw files, code, and own words — not a pre-digested summary — give the
problem its expert vocabulary and neighboring-field analogies, deepen the task
before rewriting the prompt, and settle empirical forks with throwaway prototypes.

## Workflow

- [ ] **Ground in raw material.** Read the user's code, logs, fixtures, or rough
      notes directly before reframing. Do not edit production files unless asked to
      build a throwaway prototype in a scratch location.
- [ ] **Disambiguate vague descriptions first.** If the description could fit more
      than one distinct problem, list the **2–3 plausible readings** first — each
      with the exact term that names it and the **observable sign** that tells it
      apart from the others. Pick the most likely reading, say why, and reframe that
      one so you do not teach a vocabulary for the wrong problem.
- [ ] **Teach the expert vocabulary (8–12 ranked terms).** Rank terms by how much
      each would change what gets built. For every term, state:
      1. The term and its meaning in one plain sentence.
      2. Which part of the user's description it names.
      3. One real project, paper, or system that uses it that way (with a link when
         external lookup is available — **open every link and confirm it uses the
         term that way; cut any citation you cannot confirm**).
      4. What concrete thing it lets the user ask for next.
- [ ] **Borrow from 2–3 neighboring fields — and state where each analogy breaks.**
      Pick neighboring domains that solved the same shape of problem under other
      names. For each field, state: what carries over, **where the analogy breaks
      down** for this system, and which concrete terms transfer back.
- [ ] **Deepen the task (do not make it bigger).** Name four things the user did
      not ask for yet:
      1. What a top practitioner in this field would do here.
      2. The rawest primary material they would start from instead of a summary.
      3. The specific methods or tools they would apply.
      4. What external oracle — other than the user or agent's opinion — would
         prove the result is right.
- [ ] **Rewrite the description or prompt with the new vocabulary.** Have the
      rewritten prompt instruct the implementer to settle empirical or interaction
      forks with a quick prototype and leave product/preference calls to the user.
- [ ] **Prototype empirical forks when asked or needed.** Read
      `references/prototyping.md` when a concrete UI, interaction, or behavioral
      decision can be settled faster by running 2–3 throwaway variants side by side
      than by arguing on paper; skip it for pure framing or prompt-sharpening
      requests.

## Output

```markdown
## Possible readings (when ambiguous)
- **<Term>** — distinguishing sign: <observable difference>. (Selected: <why>)

## Expert vocabulary (ranked by architectural impact)
1. **<Term>** — <one-sentence meaning>. Names: <part of user's ask>. Reference: <verified project/paper + URL, or omitted if offline/unverified>. Unlocks: <concrete request>.

## Neighboring fields
- **<Field>** — Carries over: <...>. Breaks down: <where the analogy fails>. Terms back: <...>.

## What you didn't ask for yet
- Practitioner move: <...>
- Rawest starting material: <...>
- Methods & tools: <...>
- External proof oracle: <...>

## Rewritten description / prompt
<tight, concrete prompt using the new terms>
```

## Gotchas

- Never invent or guess a citation, paper title, or URL. If web access is absent or
  a link cannot be confirmed to use the term that way, cut the citation rather than
  faking authority.
- Teaching terms for the wrong interpretation wastes the entire response; always
  surface competing readings first when the user's prompt is underspecified.
- Do not turn a framing request into a production code edit or a full design review;
  if the user already has a concrete RFC/ADR to critique against the codebase, use
  `reviewing-designs` instead.
- A prototype is a throwaway decision instrument, not production code; never leave
  prototype code mixed into production source directories.

## References

- `references/prototyping.md` — read when settling a concrete UI, layout, timing,
  or behavioral fork with competing throwaway prototypes in a scratch directory;
  skip for pure terminology reframing or prompt sharpening.
- `references/sources.md` — the sources this skill follows.
