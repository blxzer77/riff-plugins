## Debugging

- Reproduce the reported failure *before* editing production code (running existing
  passing tests does not count): run the failing command or write and run a minimal
  failing test first, and observe it fail for the reported reason.
- Treat the reporter's guess or suggested band-aid as a hypothesis; refute it first
  when evidence contradicts it.
- Fix where the wrong state is produced, not where it surfaces. Keep `catch` and
  retry conditions narrow; do not swallow errors or add lossy defaults to hide a bug.
- Search other callers of the faulty code and report who else was affected.
- Re-run the original failing reproduction after the fix and show before/after output.
