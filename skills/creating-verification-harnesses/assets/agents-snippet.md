## Verifying behavior

- Use `.riff/verify.toml` (`riff verify run`) as the canonical end-to-end
  verification harness when `riff` is available (fall back to the repo's scripted
  verify command only when `riff` is absent). Do not add `.agents/skills/verify-*`
  wrapper skills.
- Never point verification at real data or kill pre-existing interactive dev
  servers; use throwaway scratch data and ephemeral loopback ports.
- If a harness probe fails due to intentional app drift, fix the harness and run
  `riff verify trust` + `riff verify run`; if it exposes a product bug, keep the
  failing assertion intact.
