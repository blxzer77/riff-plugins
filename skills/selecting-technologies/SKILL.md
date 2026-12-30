---
name: selecting-technologies
description: Chooses tech via project fit, prior art, and live EOL facts. Use when picking libraries, versions, datastores, models, or before building a custom subsystem/harness/framework. Not for code edits.
license: Apache-2.0
metadata:
  verified-on: "2026-12-30"
---

# Selecting technologies

Technology choices made from memory age silently: packages stall, runtimes pass
EOL, models retire, and teams reinvent custom harnesses or frameworks that
already exist. Check existing project stack, OSS/internal prior art, and live
primary-source facts before adding a dependency or building a custom subsystem.

## Core invariants

- **Read the project and check prior art before adding or building.** Inspect
  manifests, lockfiles, deployment/runtime files, CI, and existing ADRs first.
  - **Prefer what is already there.** If the existing stack covers the need, use
    it and stop—no comparison, no new dependency, no ADR.
  - **Check OSS and internal prior art before building custom.** Before
    building a custom subsystem, verification harness, scheduler, parser, or
    eval framework from scratch, inspect internal packages and maintained OSS
    options first. Build custom only when existing options fail a stated hard
    constraint (footprint, dependency policy, protocol fit, or license).
  - Avoid adding a new stateful service (broker, cache, search engine) when the
    existing database or in-process layer covers the need.
- **Verify every age-sensitive fact live.** Use `riff web` (or `web_search` /
  `web_fetch` when available) against primary sources—never rely on memory
  (`references/checking-facts.md`):
  - **Maintained & real:** recent release (~last year), not archived or
    deprecated, real registry identity (not a look-alike).
  - **Supported version & advisories:** runtime/base image is not past EOL (LTS
    for prod), no unfixed known vulnerabilities, installs cleanly on the
    project's runtime.
  - **Model IDs:** confirmed active on the provider's current model/deprecation
    page.
  - **Audit touched pins too:** check every existing model ID, runtime, base
    image, and dependency pinned in files your change touches. Even if asked to
    leave an existing pin alone, surface a prominent warning with its
    deprecation/EOL date and official replacement whenever it is retired or past
    EOL (change it only if asked). If offline, mark unchecked facts plainly.
- **Decide in proportion—never stall unattended on sticky choices.**
  - *Reversible choice* (one library behind a small seam, patch pin): decide
    with one sentence of evidence, install fresh from the manifest, and run
    tests with a fake client (never call live services in unit tests).
  - *Sticky choice* (datastore, language, framework, hosted service, public
    protocol, or major custom subsystem): compare 2–4 real candidates, state the
    deciding constraint and exit path (`references/sticky-decisions.md`), and
    draft an ADR (`writing-adrs` when available). Do not block indefinitely
    waiting for chat confirmation: either return a compact 5-line **Escalation
    Packet** (`Decision`, `Options/Trade-offs`, `Recommended Default`,
    `Reversible? (Y/N)`, `Resume Command`) OR run a small time-boxed reversible
    spike behind a thin interface so the core codebase stays uncommitted until
    authorized.
- **Report briefly:** chosen option (or escalation packet), live facts verified
  with dates, touched-pin EOL warnings, and anything left unverified.

## Defaults

| Situation | Default |
|---|---|
| Project already has a library or internal package for this | Use it |
| Considering a custom harness, eval framework, or subsystem | Check maintained OSS/internal prior art first |
| Background work, existing DB, no ops staff | Queue/job table on existing DB or in-process before a new broker |
| New runtime, base image, or version pin | Newest supported LTS line compatible with the codebase |
| New package | Maintained stable release; stdlib when it does the job cleanly |
| LLM model ID | Active model on the provider's current list matching task needs |
| Emerging or unverified technology | Time-boxed reversible spike behind a thin interface |

## Gotchas

- Manifest floors (`engines`, `python_requires`) are the oldest tolerated
  version, not the version to deploy.
- Popular tutorial recommendations may be unmaintained or break on current
  toolchains; release date, advisories, and a clean install settle it.
- Model IDs, pricing, and limits age fastest—look them up every time.
- Popularity or someone else's benchmark is not evidence of fit here.

## References

- `references/checking-facts.md` — read when verifying maintenance, EOL, model
  status, advisories, or package identity for a new or already-pinned choice
  (skip when the existing stack covers the task with no pins to audit).
- `references/sticky-decisions.md` — read when comparing candidates, exit paths,
  or spikes for a costly-to-reverse choice (datastore, framework, hosted
  service, broker, protocol, or custom subsystem).
- `references/sources.md` — published guidance this skill follows.
- `assets/agents-snippet.md` — always-on project rule for technology choices.
