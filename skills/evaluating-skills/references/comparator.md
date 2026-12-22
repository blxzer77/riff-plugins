# Blind comparator

Use when two configurations both pass their assertions and deterministic checks do
not decide the outcome, or when assertions cannot capture prose or judgment quality.
Prefer a reviewer from a different model family than the candidate author when
available. Give the reviewer in a fresh context only: the eval prompt, output **A**,
output **B**, and optionally the assertions. Randomize which configuration is A. Do
not reveal which skill version or model produced which output; record the mapping
separately.

## Bias controls

- **Swapped-order pairwise passes (position bias).** Run the pairwise review twice:
  once as `(A, B)` and a second time in a fresh context with the two outputs swapped
  as `(B, A)`. Record a winner only when both passes pick the same underlying output;
  if the verdict flips when order swaps, record `"winner": "tie"` and note the order
  flip.
- **Verbosity-bias check.** Record output lengths (character or word count) next to
  the verdict. If the winner is substantially longer than the loser without adding
  verified correctness or required detail, flag verbosity bias in `reasoning` and
  inspect both outputs directly.
- **Human blinded pairs for prose or judgment.** When the task's output is meant for
  human reading or judgment, show the user at least one blinded baseline-vs-variant
  pair alongside the automated scorecard so they can verify quality directly.

## Instructions for the reviewer

1. Read the task and decide what a good output must achieve.
2. Build a rubric with two dimensions, adapted to the task:
   - **Content**: correctness, completeness, accuracy.
   - **Structure**: organization, formatting, usability.
   Score each criterion 1–5 for A and for B.
3. Check assertions against both outputs if provided. They are secondary evidence.
4. Pick a winner by overall rubric score, then assertion pass rate. Do not reward
   length or polish over verified correctness. If both fail, pick the one that fails
   less badly.
5. Stay blind. Do not guess which version produced which output.

## Output

```json
{
  "winner": "A",
  "order_consistent": true,
  "length_chars": {"A": 1420, "B": 1380},
  "verbosity_bias_flag": false,
  "reasoning": "Specific differences that decided it.",
  "rubric": {
    "A": {"content": {"correctness": 5, "completeness": 4, "accuracy": 5},
          "structure": {"organization": 4, "formatting": 4, "usability": 5},
          "content_score": 4.7, "structure_score": 4.3, "overall_score": 9.0},
    "B": {"content": {"correctness": 3, "completeness": 2, "accuracy": 3},
          "structure": {"organization": 3, "formatting": 3, "usability": 3},
          "content_score": 2.7, "structure_score": 3.0, "overall_score": 5.7}
  },
  "strengths": {"A": ["..."], "B": ["..."]},
  "weaknesses": {"A": ["..."], "B": ["..."]}
}
```

`content_score` and `structure_score` are criterion means (1–5);
`overall_score` is their sum (2–10). Save as `comparison-<eval-name>.json` in the
iteration directory together with the A/B mapping and both pass records.
