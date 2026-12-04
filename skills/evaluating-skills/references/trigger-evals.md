# Trigger evaluation and description optimization

This procedure follows the official Agent Skills guidance on progressive disclosure,
realistic positive/near-miss negative queries, three-run trigger rates, and fixed
train/validation optimization. Primary reference: [Optimizing skill descriptions](https://agentskills.io/skill-creation/optimizing-descriptions.md).
The routing result is separate from output quality: a trigger run can show whether
the agent loaded a skill, but cannot by itself prove that the skill improved the task.

Agents see only `name` and `description` until they decide to load a skill, so the
description alone decides whether the skill is ever used.

## Write the query set

Store it in the repository at `evals/<skill-name>/trigger-queries.json`, using the
trigger-query schema documented in this skill's references.

- About 20 queries: 8–12 should trigger, 8–12 should not.
- Should-trigger queries vary phrasing (casual, terse, with typos), explicitness
  (names the domain vs. only describes the need), and detail. The most valuable ones
  need the skill without saying so: "this checkout bug came back again, fix it" for
  a testing skill.
- Should-not-trigger queries are near-misses that share vocabulary but need something
  else: "run the test suite and tell me what fails" for a skill about writing tests.
  "Write a fibonacci function" tests nothing.
- Make every query substantive. Agents skip skills for one-step tasks they can do
  alone, so a trivial query that fails to trigger tells you nothing about the
  description.
- Give queries something to act on when the skill needs input. "Review my staged
  changes" in an empty repository is answered with "nothing to review" before any
  skill is considered, so it measures the sandbox, not the description. Set a
  `fixture` on such queries: a directory under `evals/<skill-name>/files/` with the
  files, and optionally a `setup.sh` that creates branches or staged changes. Use the same fixture for the
  near-miss negatives so both labels face the same environment.
- Assign sets once: `python3 scripts/split_queries.py <file>` (60/40, stratified).

## Measure

```bash
python3 scripts/run_triggers.py --skill <skill-dir> --agent <agent> --set all --runs 3
```

A query's trigger rate is the fraction of runs that reached a routing decision in
which the agent loaded the skill. A run that loaded the skill counts even if it
later timed out; a run that errored or timed out before loading it is left out and
counted as an error. Report errors and early-stopped streaming runs separately;
trigger results do not establish task completion or full-run cost. A run that ends
because the agent asked the user a question is not an error: a non-interactive run
cannot answer, but the agent had already chosen whether to load the skill, so the
run counts.
Use 0.5 as a starting decision threshold for balanced exploratory runs:
should-trigger queries pass at or above it, and should-not-trigger queries pass
below it. It is not a universal quality target. Report raw counts, rates, and
agent errors; with few runs, treat one or two observations as uncertain. If false
positives and false negatives have different costs, state the tradeoff and choose
the acceptance rule accordingly instead of hiding it behind one aggregate rate.
Run against every agent the skill must serve; they weigh descriptions differently.

## Optimize

1. Run on `train` and `validation`.
2. Look only at **train** failures. Never let validation queries or their results
   into the revision; that turns validation into training data.
3. Revise toward the category the failures represent, not their words:
   - Missed triggers: the description is too narrow or names mechanics instead of
     user intents. Add the situation, not the phrase.
   - False triggers: it is too broad. State what the skill does not do, or where a
     neighboring skill takes over.
   - Stuck after two rounds: try a structurally different description.
4. Test a candidate without editing the skill:
   `run_triggers.py --description-file candidate.txt --set train`.
5. Stop after about five rounds or when train passes fully. Pick the round with the
   best **validation** pass rate; it is often not the last one.
6. Confirm with 5–10 fresh queries written after optimization ended.

If nothing improves, suspect the queries (mislabeled, too easy, too hard) before the
description. Keep the final description within the limit of the clients you serve
(the spec allows 1024 characters; some clients cut at about 300) and free of queries
copied from the eval set.

## Routing across a suite

`run_triggers.py` installs one skill, so a description can pass there and still lose
its queries to a neighbor once several skills are installed together. When skills
ship as a set, also run:

```bash
python3 scripts/run_routing.py --suite <dir-with-the-skills> --agent <agent> --set validation --runs 1
```

It installs every skill in the directory at once, runs each skill's trigger queries,
and prints a matrix of owner skill against the skills actually loaded, then lists
positive queries another skill also or instead took, and negative queries their
owner took. Read those rows before changing a description: a query two skills both
serve is not a failure, and the fix for a real overlap is usually a "Not for" clause
on both sides, not a longer description. When reporting suite co-loading, separate
the count of polluted routing decisions from total extra skill loads—never divide
load counts by a decision denominator.
