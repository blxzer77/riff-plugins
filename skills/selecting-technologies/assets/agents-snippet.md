## Technology choices

Before adding a dependency, picking a runtime/base image/LLM model, or building
a custom subsystem, harness, or eval framework from scratch, check the existing
stack and maintained OSS/internal prior art first. Verify age-sensitive facts
live (`riff web` or primary docs): last release date, EOL status, active model
list, and advisories; install fresh and run tests. Audit existing pins in
touched files and warn with dates if any are deprecated or past EOL. For sticky
choices, compare 2–4 candidates with exit paths and emit an Escalation Packet
or time-boxed reversible spike behind a thin interface instead of stalling.
