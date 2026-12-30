## Invariant checks

- Model core concurrency, retry, lease, or state-machine hazards *before*
  writing code—never write a trivial post-hoc spec just to rubber-stamp a diff.
- Wire `.tla` specs into `.riff/verify.toml` as `kind = "tla"` probes; if TLC is
  unavailable in an unattended run, fall back immediately to bounded state-space
  enumeration instead of stalling on downloads.
- Never weaken an invariant, drop an action, or constrain the environment to get
  green; replay every counterexample on real code as a test before calling it a bug.
