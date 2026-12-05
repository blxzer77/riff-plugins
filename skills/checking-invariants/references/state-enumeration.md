# Bounded state-space enumeration without TLC

Use this guide when checking event sequences directly against real code, or when
Java 11+ / `tla2tools.jar` is unavailable and you need to explore concurrent
interleavings mechanically in the project's own language.

## Core BFS template

Model the full system state as an immutable, hashable value containing both the
**shared store** and **every actor's step counter (`pc`) and local variables**.
BFS guarantees the first violation is a shortest counterexample; keep a `parent`
map to print the exact step-by-step trace.

```python
from collections import deque
from dataclasses import dataclass

@dataclass(frozen=True)
class Actor:
    pc: str          # e.g. "read" | "write" | "done"
    local_val: int   # actor's stale copy read from the store

@dataclass(frozen=True)
class State:
    balance: int
    paid_out: int
    actors: tuple[Actor, ...]

def step(s: State) -> list[tuple[str, State]]:
    out: list[tuple[str, State]] = []
    for i, a in enumerate(s.actors):
        if a.pc == "read":
            nxt = list(s.actors)
            nxt[i] = Actor("write" if s.balance >= 70 else "done", s.balance)
            out.append((f"Read(c{i})", State(s.balance, s.paid_out, tuple(nxt))))
        elif a.pc == "write":
            nxt = list(s.actors)
            nxt[i] = Actor("done", a.local_val)
            out.append((f"Write(c{i})", State(a.local_val - 70, s.paid_out + 70, tuple(nxt))))
    return out

def _trace(parent: dict[State, tuple[State | None, str]], s: State) -> list[tuple[str, State]]:
    out, cur = [], s
    while cur is not None:
        prev, label = parent[cur]
        out.append((label, cur))
        cur = prev
    return list(reversed(out))

def check_bfs(init: State, invariant, *, is_terminal=None, max_states: int = 100_000):
    seen, parent, q = {init}, {init: (None, "Init")}, deque([init])
    while q:
        s = q.popleft()
        if not invariant(s):
            return False, _trace(parent, s), len(seen)
        nexts = step(s)
        if not nexts and is_terminal and not is_terminal(s):
            return False, _trace(parent, s) + [("Deadlock", s)], len(seen)
        for label, ns in nexts:
            if ns not in seen:
                if len(seen) >= max_states:
                    raise RuntimeError(f"state bound {max_states} exceeded; shrink constants")
                seen.add(ns)
                parent[ns] = (s, label)
                q.append(ns)
    return True, [], len(seen)
```

For real-code event-sequence checks, apply each candidate event to a fresh copy
(or replay sequences up to `max_depth`), verifying state invariants after accepted
events and unchanged state on rejected errors.

## Fault layering

BFS stops at the shortest counterexample. If pauses, crashes, or lease expiry
are enabled from the start, a short expiry trace can hide a slightly longer
pure concurrency / TOCTOU race that fails even with zero faults.

Run layered passes in order:
1. **Fault-free interleavings first** (pauses, expiry, crashes, duplicates off)
   to isolate pure race and ordering bugs.
2. **One fault class at a time** (pause/expiry, crash/retry, duplicate delivery)
   so each failure mode is named and verified against its own fix.
3. **Combined faults** once individual fixes hold, to catch fault interactions.

## Rules that prevent false greens

- **Deduplicate on full state only.** Dropping an actor's local variable, `pc`,
  in-flight message bag, or retry count silently prunes reachable counterexamples.
- **Check transition rules separately from state invariants.** Assert rejected
  actions (and no-mutation on error) inside `step()` or around the call so you
  do not hide valid later transitions behind an overly broad state invariant.
- **Fail loudly if the state bound is hit.** Truncating exploration silently
  looks like a pass; raise and shrink constants (e.g. 2 actors, 2 items).
- **Prove the enumerator can fail (negative control).** Confirm it catches the
  buggy code/design—or a deliberately disabled guard—before trusting a green run.
- **Keep it in the test suite.** Leave one fast rerun command with explicit
  bounds so CI runs it continuously with zero extra tools.
