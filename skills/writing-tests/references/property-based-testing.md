# Property-based testing

Instead of hand-picked examples, state a property that must hold for all inputs in
a range; the library generates inputs, and on failure shrinks to a minimal
counterexample. It finds edge cases nobody thought to write.

## Libraries (verified 2026-12-04; check the registry for current versions)

| Language | Library | Notes |
|---|---|---|
| Python | Hypothesis (6.x) | failing examples are saved and replayed; pin a case with `@example` |
| JS/TS | fast-check (4.x) | works with any runner; seeded, reports the seed to replay |
| Rust | proptest (1.x) | commit `proptest-regressions/` files so failures replay forever |
| Go | `testing.F` (stdlib, Go 1.18+) | built-in coverage-guided fuzzing; saved failures live under `testdata/fuzz/` |

Use whichever the project already has. If none is available, start with example
and invariant tests; add a property-testing dependency only when the expected edge
space justifies the maintenance and dependency cost.

## Properties worth testing

| Pattern | Example |
|---|---|
| Round-trip | `decode(encode(x)) == x`; parse ∘ format; serialize ∘ deserialize |
| Invariant | sort keeps length and elements; slug never exceeds max length and never ends with `-` |
| Idempotence | `normalize(normalize(x)) == normalize(x)`; applying a migration twice |
| Differential oracle / model | fast or complex implementation agrees byte-for-byte with a simple, obviously-correct reference oracle or in-memory state model across generated inputs |
| Different paths, same result | `apply(a, then b) == apply(b, then a)` where order should not matter |
| Hard to compute, easy to check | a solver's answer satisfies the constraints |

(Taxonomy after Scott Wlaschin, "Choosing properties for property-based testing".)

## Rules

- Keep example tests for documented behaviors and known bugs; properties complement
  them.
- Generators should produce valid domain inputs. Compose small generators; a complex
  generator is a new place for bugs.
- A property that restates the implementation proves nothing. State what must be
  true, not how it is computed.
- When a property fails, add the shrunk counterexample as a permanent example test.
- Bound sizes and example counts so the suite stays fast.
