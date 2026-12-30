## Verification

- Before saying a change works, run the real entry point (command, endpoint,
  browser UI) after the final edit and read its output; tests alone are not proof.
- When `.riff/verify.toml` exists, use `--probe <id>` / `--tier fast` for fast
  iteration, re-trust via `riff verify trust` after authorized harness edits, and
  run `riff verify run` FIRST then `riff contract check` SECOND after the last edit.
- Before handing a live local/staging app to a human, verify real login, seeded
  accounts/credits, CORS/Origin match, live calls on every external/LLM key, and
  that dev servers remain alive after verification.
- Report exact commands/outputs and explicitly list `Not verified` items.
