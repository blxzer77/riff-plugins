# Web browser verification harnesses

Read this only when the app has a browser UI (SPA, multi-role web app, or
canvas/WebGL pages). Skip it for pure CLIs, libraries, or headless APIs.
Verified on 2026-12-30.

## Dual backend: isolated local build plus optional URL override

- **Boot the real same-origin build on throwaway data.** Build or serve the real
  frontend bundle with its backend against a throwaway data directory or isolated
  test database on an ephemeral loopback port. Avoid relying on a fragile dev HMR
  watcher or hitting shared staging data when verifying local changes.
- **Support an optional external URL override without weakening local gates.**
  Allow pointing the harness at an already-running staging or preview URL (for
  example `--target-url` / `RIFF_TARGET_URL`, marking local services
  `skip_if_env_set = "RIFF_TARGET_URL"` in `.riff/verify.toml`). Treat external-URL
  runs as deployment checks—they do not prove uncommitted local edits.

## Real browser runtime checks, not curl proxies

- **Match end-user desktop Chrome fidelity (headed-first, desktop-parity fallback).**
  Plain Linux headless flags without desktop pointer settings report
  `@media (hover: hover)` and `(pointer: fine)` as `false` and `window.outerWidth`
  as `0`, hiding hover menus, tooltips, and desktop layout bugs. Prefer real
  headed desktop Chrome (via isolated `BrowserContext` attachment to a local
  headed CDP instance or a native GUI window, which `riff verify` uses
  automatically in `auto` mode; pass `--headed` to require headed execution), and
  ensure headless CI fallbacks enable desktop pointer/hover settings, software
  WebGL fallback (`--enable-unsafe-swiftshader` on GPU-less hosts), focus
  emulation, and standard desktop User-Agent strings.
- **Combine live exploratory inspection with deterministic sweeps and flows.**
  Static manifests catch regressions on known selectors; when adding or changing
  pages, also inspect the live rendered accessibility/DOM snapshot in an
  interactive browser driver to exercise newly rendered drawers, dialogs, hover
  actions, and validation states, then fold durable paths into `browser_sweep` /
  `browser_flow`.
- **Assert browser health on every visited route.** Drive the UI in a real
  Chrome browser (using `riff` `browser_sweep` / `browser_flow` when `riff` is
  installed, or a real Chrome helper script when absent). Require:
  - zero uncaught `pageerror` exceptions and zero `console.error` messages,
  - zero unexpected HTTP 4xx/5xx or failed network requests,
  - non-empty rendered UI (not a blank shell or error boundary) with expected
    domain text or selectors, and
  - state persistence across a full page reload after every UI mutation
    (create, edit, delete), not only client-side state updates.
- **Check Canvas and WebGL pages for actual drawn pixels.** A `<canvas>` element
  can mount in the DOM while WebGL context creation failed or rendered transparent.
  On canvas-heavy routes, verify non-uniform rendered pixels (for example
  `require_canvas_non_blank = true` in `browser_sweep` or comparing a canvas
  render capture) instead of only checking element existence.

## Multi-role auth isolation

- **Give every role its own isolated browser context.** Never reuse one browser
  session, cookie jar, or `localStorage` across roles (anonymous, member, admin).
  Declare separate `[[browser_profiles]]` (`login_http` or `login_steps`) in
  `.riff/verify.toml`—or separate ephemeral browser profiles/contexts in helper
  scripts—seeded with throwaway credentials, never production secrets.
- **Verify both positive access and negative boundaries.** Confirm each role can
  reach and operate its own routes, and confirm unauthorized roles are rejected
  (redirected to login or receiving HTTP 403 / access-denied UI) rather than
  leaking restricted data behind a hidden navigation link.

## Dual-mode execution and route coverage

- **Separate fast incremental checks from full pre-release audits.** Run core
  smoke flows and path-scoped sweeps (`watch_paths`) on every edit so local loops
  stay fast, and provide a full-site audit mode (`riff verify --full` or a `--full`
  harness flag) that sweeps every declared route across all roles before release.
- **Bind route completeness to the app's route source of truth.** Pair full-site
  sweeps with a generated or checked-in route manifest (for example
  `[route_coverage]` in `.riff/verify.toml`) so newly added pages cannot silently
  escape verification. Keep sweep routes read-only or idempotent; isolate state
  mutations in explicit multi-step flows with cleanup steps.

## Failure evidence and visual review

- **Capture screenshots and redacted logs that survive cleanup.** Record
  screenshots on failure by default (and unconditionally only for a few key visual
  surfaces), along with console errors, failed network requests, and a concise
  summary (`browser-report.md` when using `riff`) inside the evidence folder so an
  agent can inspect failed renders directly without an external vision API.
- **Never paper over browser failures.** Do not add blanket console/status
  ignores, skip broken routes, or replace a browser check with `curl` just to turn
  the harness green; classify broken app behavior as a product bug and keep the
  failing assertion and screenshot intact.
