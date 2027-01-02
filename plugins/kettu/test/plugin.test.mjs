import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import vm from 'node:vm'

const REPO_DIR = path.resolve(import.meta.dirname, '..', '..', '..')
const SCRIPT_PATH = path.resolve(import.meta.dirname, '..', 'sh.kettu', 'main.js')
const BUILT_PLUGIN_DIR = process.env.KETTU_TEST_PLUGIN_DIR
  ? path.resolve(process.env.KETTU_TEST_PLUGIN_DIR)
  : path.join(REPO_DIR, 'target', 'kettu-plugin', 'riff')

/**
 * Self-contained `node:vm` fake Kettu sandbox so `node --test plugins/kettu/test/plugin.test.mjs`
 * runs cleanly in CI and fresh checkouts with zero external `node_modules`.
 */
function createSandboxHarness(options = {}) {
  const listeners = new Map()
  const commands = []
  const settings = Object.assign({ protectDefaultBranch: true, riffBin: 'riff' }, options.settings || {})
  const filesBySession = options.sessionFiles || {}
  const gitStatus = options.gitStatus || null
  const settingsDelayMs = options.settingsDelayMs || 0

  const kettu = {
    on(event, fn) {
      const list = listeners.get(event) || []
      list.push(fn)
      listeners.set(event, list)
    },
    async call(method, arg) {
      if (method === 'settings.get') {
        if (settingsDelayMs > 0) {
          await new Promise((r) => setTimeout(r, settingsDelayMs))
        }
        return settings[arg]
      }
      if (method === 'git.status') {
        return gitStatus
      }
      if (method === 'files.stat') {
        const table = arg?.session ? filesBySession[arg.session] : null
        const content = table ? table[arg.path] : undefined
        if (typeof content !== 'string') return null
        return { kind: 'file', size: Buffer.byteLength(content, 'utf8') }
      }
      if (method === 'files.read') {
        const table = arg?.session ? filesBySession[arg.session] : null
        const content = table ? table[arg.path] : undefined
        if (typeof content !== 'string') throw new Error('ENOENT')
        const buf = Buffer.from(content, 'utf8')
        const offset = typeof arg.offset === 'number' ? arg.offset : 0
        const len = typeof arg.length === 'number' ? arg.length : 262144
        const slice = buf.subarray(offset, offset + len)
        const nextOffset = offset + slice.length < buf.length ? offset + slice.length : null
        return {
          text: slice.toString('utf8'),
          nextOffset,
          truncated: nextOffset !== null,
        }
      }
      if (method === 'process.run') {
        const normalized = JSON.parse(JSON.stringify(arg))
        commands.push(normalized)
        if (options.processRun) return options.processRun(normalized)
        return { exitCode: 0, stdout: 'OK\n', stderr: '', timedOut: false }
      }
      if (method === 'views.refresh') {
        return {}
      }
      throw new Error(`Unexpected kettu.call: ${method}`)
    },
  }

  const exportsObj = {}
  const code = fs.readFileSync(SCRIPT_PATH, 'utf8')
  const ctx = vm.createContext({
    kettu,
    exports: exportsObj,
    Promise,
    Set,
    Map,
    Object,
    Array,
    String,
    Number,
    Boolean,
    JSON,
    RegExp,
    Math,
  })
  vm.runInContext(code, ctx, { filename: SCRIPT_PATH })

  return {
    exports: exportsObj,
    commands,
    async hook(event, payload) {
      const fns = listeners.get(event) || []
      for (const fn of fns) {
        const res = await fn(payload)
        if (res !== undefined) return JSON.parse(JSON.stringify(res))
      }
      return undefined
    },
  }
}

test('git safety guard blocks all force pushes, main/master pushes, redirection/quoting/wrapper bypasses, and avoids false positives', async () => {
  const harness = createSandboxHarness()

  const blockedAnyBranch = [
    'git push --force',
    'git push -f origin feat/ui',
    'git push -uf origin feat/ui',
    'git push -4f origin feat/ui',
    'git push -6f origin feat/ui',
    'git push --force-with-lease origin feat/ui',
    'git push --force-if-includes origin feat/ui',
    'git push --mirror origin',
    'git push --all origin',
    'git push --branches origin',
    'git push origin +HEAD:feat/ui',
    'git push origin main',
    'git push origin master',
    'git push origin HEAD:main',
    'git push origin feat/x:refs/heads/main',
    'git push -d origin main',
    'git push origin :main',
    'git status && git push -u origin main',
    'cd app; env GIT_TERMINAL_PROMPT=0 git -C /tmp/repo push --force',
    'sudo -u root git push --force',
    'env -u GIT_DIR -C /tmp git push --force',
    'bash -c "git push --force"',
    "sh -lc 'git push origin main'",
    'eval "git push -f origin feat/x"',
    'g\\it push --force',
    'gi"t" push --force',
    'git push 2>&1 --force',
    'git push 2>&1 origin main',
    '2>&1 git push --force',
    'git \\\n  push --force',
    'git push --for\\\nce',
    'echo "$(git push --force)"',
    'echo "`git push --force`"',
    "git push $'--force'",
    'git -c remote.origin.push=+HEAD:refs/heads/main push origin',
    'git -c push.default=mirror push origin',
    'git checkout main && git push',
    'git switch master && git push -u origin HEAD',
    'git commit -m "wip" --no-verify',
    'git commit -n -m "wip"',
    'git commit -an -m "wip"',
    'git commit -nm "wip"',
    'git merge --no-verify feat/x',
    'git push --no-verify origin feat/x',
    'if true; then git push --force; fi',
    'if false; then :; else git push --force; fi',
    'for x in 1; do git push --force; done',
    'while true; do git push origin main; break; done',
    '{ git push --force; }',
    '! git push --force',
    'exec git push --force',
    'exec -a gitwrap git push --force',
    'coproc git push --force',
    'case x in *) git push --force ;; esac',
    '# innocent comment \\\ngit push --force',
  ]

  for (const cmd of blockedAnyBranch) {
    const permRes = await harness.hook('session.permissionRequested', {
      sessionId: 's1',
      session: { id: 's1', branch: 'feat/work' },
      request: { tool: 'Bash', kind: 'execute', command: cmd, paths: [] },
      canApprove: false,
    })
    assert.ok(permRes && typeof permRes.deny === 'string', `expected blocked command: ${cmd}`)

    const beforeRes = await harness.hook('session.beforeTool', {
      sessionId: 's1',
      session: { id: 's1', branch: 'feat/work' },
      request: { tool: 'Bash', kind: 'execute', command: cmd, paths: [] },
    })
    assert.ok(beforeRes && typeof beforeRes.deny === 'string', `expected beforeTool block: ${cmd}`)
  }

  // Commands run while checked out on `main` or `master`
  const blockedOnMainBranch = [
    'git push',
    'git push origin',
    'git push -u origin HEAD',
    'git push origin @',
    'git push origin HEAD:',
    'git push origin >/dev/null 2>&1',
  ]
  for (const cmd of blockedOnMainBranch) {
    const res = await harness.hook('session.permissionRequested', {
      sessionId: 's-main',
      session: { id: 's-main', branch: 'main' },
      request: { tool: 'Bash', kind: 'execute', command: cmd, paths: [] },
    })
    assert.ok(res && typeof res.deny === 'string', `expected blocked on main branch: ${cmd}`)
  }

  const allowed = [
    'git status',
    'git branch --show-current',
    'command -v git',
    'git push',
    'git push -u origin HEAD',
    'git push -u origin feat/browser-verification-engine',
    'git push origin feat/main-navigation',
    'git push origin fix/master-detail-layout',
    'git push origin refs/tags/v0.5.3',
    'git push origin HEAD@{0}:feat/reflog-branch',
    'git push -ofoo=bar origin feat/x',
    'git push -o merge_request.create origin feat/x',
    'git commit -m "fix main layout and --force parser edge case"',
    'git commit -mn',
    '# note; git push --force is forbidden\ngit status',
    'echo "never run git push --force origin main"',
    'grep "git push --force" docs/guide.md',
    'riff verify run --full',
  ]
  for (const cmd of allowed) {
    const permRes = await harness.hook('session.permissionRequested', {
      sessionId: 's1',
      session: { id: 's1', branch: 'feat/work' },
      request: { tool: 'Bash', kind: 'execute', command: cmd, paths: [] },
      canApprove: false,
    })
    assert.equal(permRes, undefined, `expected allowed command: ${cmd} (got ${JSON.stringify(permRes)})`)
  }

  // Switching off `main` to a new feature branch in the same command allows pushing HEAD
  const switchAndPush = await harness.hook('session.permissionRequested', {
    sessionId: 's-main',
    session: { id: 's-main', branch: 'main' },
    request: { tool: 'Bash', kind: 'execute', command: 'git checkout -b feat/new && git push -u origin HEAD' },
  })
  assert.equal(switchAndPush, undefined)
})

test('cold-start protectDefaultBranch=false setting resolves without race false-denial', async () => {
  const coldDisabled = createSandboxHarness({
    settings: { protectDefaultBranch: false },
    settingsDelayMs: 25,
  })
  const res = await coldDisabled.hook('session.permissionRequested', {
    sessionId: 's1',
    session: { id: 's1', branch: 'main' },
    request: { tool: 'Bash', kind: 'execute', command: 'git push --force origin main' },
  })
  assert.equal(res, undefined)
})

test('verify pane paginates >256 KiB latest.json and renders SKIP, BLOCKED, PASS, FAIL, contract/weakening findings, and stripped digest', async () => {
  const bigNote = 'x'.repeat(290000)
  const receipt = {
    verdict: 'FAIL',
    runId: '20261229T080000Z-abcd1234',
    durationMs: 1840,
    workspaceDigest: 'ws-sha256:45ce4cc61bb899001122334455',
    externalTarget: true,
    targetUrlHint: 'http://127.0.0.1:43123',
    contractViolations: ['modified forbidden file deploy/prod.yaml'],
    unmetCriteria: ['criterion C2 requires passing probe auth_flow'],
    weakeningFindings: [{ file: 'tests/auth.spec.ts', kind: 'test_skip', detail: 'added it.skip' }],
    probes: [
      { id: 'unit_tests', kind: 'command', passed: true, summary: 'Ran 14 tests OK' },
      { id: 'cached_lint', kind: 'command', passed: true, skipped: true, skipReason: 'unchanged inputs' },
      { id: 'tla_model', kind: 'tla', passed: false, blocked: true, summary: 'java not found' },
      { id: 'auth_flow', kind: 'browser_flow', passed: false, summary: '401 after reload', pad: bigNote },
    ],
  }

  const harness = createSandboxHarness({
    sessionFiles: {
      'sess-wt-1': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/task-contract.toml': 'version = 1\ngoal = "demo"\n',
        '.riff/evidence/latest.json': JSON.stringify(receipt),
        '.riff/evidence/runs/20261229T080000Z-abcd1234/browser-report.json': JSON.stringify({
          runId: '20261229T080000Z-abcd1234',
          browserBackend: 'attached-headed',
          browserVersion: 'Chrome/159.0.8154.58',
          probes: [],
        }),
        '.riff/evidence/runs/20261229T080000Z-abcd1234/browser-report.md':
          '### Browser Audit\nCaptured failure screenshot on /dashboard.',
      },
    },
    gitStatus: {
      branch: 'feat/web-verify',
      detached: false,
      changes: { files: 2 },
    },
    processRun: () => ({
      exitCode: 0,
      stdout: 'riff verify: PASS (4/4 probes passed)\n',
      stderr: '',
      timedOut: false,
    }),
  })

  const ctx = {
    session: { id: 'sess-wt-1', projectName: 'wz-gem', title: 'Verify UI' },
    project: { projectKey: 'proj-wz', projectName: 'wz-gem' },
  }
  const verifyView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'zh-CN',
    context: ctx,
  })

  assert.equal(verifyView.badges[0].text, 'FAIL')
  assert.ok(verifyView.badges.some((b) => b.text.includes('外部 URL')))
  assert.ok(verifyView.badges.some((b) => b.text === '有头真浏览器'))
  const engineField = verifyView.fields.find((f) => f.label === '浏览器引擎')
  assert.equal(engineField?.value, 'attached-headed (Chrome/159.0.8154.58)')
  const digestField = verifyView.fields.find((f) => f.label === 'Digest')
  assert.equal(digestField?.value, '45ce4cc61bb89900')
  const probesField = verifyView.fields.find((f) => f.label === '探针统计')
  assert.equal(probesField?.value, '1/4 passed (1 failed, 1 blocked, 1 skipped)')
  assert.ok(verifyView.body.includes('**PASS** `unit_tests`'))
  assert.ok(verifyView.body.includes('**SKIP** `cached_lint`'))
  assert.ok(verifyView.body.includes('**BLOCKED** `tla_model`'))
  assert.ok(verifyView.body.includes('**FAIL** `auth_flow`'))
  assert.ok(verifyView.body.includes('deploy/prod.yaml'))
  assert.ok(verifyView.body.includes('criterion C2'))
  assert.ok(verifyView.body.includes('tests/auth.spec.ts'))
  assert.ok(verifyView.body.includes('Captured failure screenshot on /dashboard.'))

  const actRes = await harness.hook('view.action', {
    view: 'verify',
    action: 'run-full',
    params: {},
    locale: 'zh-CN',
    context: ctx,
  })
  assert.match(actRes.notice, /riff verify: PASS/)
  assert.equal(harness.commands.length, 1)
  assert.equal(harness.commands[0].session, 'sess-wt-1')
  assert.deepEqual(harness.commands[0].args, ['verify', 'run', '--full'])

  const headedActRes = await harness.hook('view.action', {
    view: 'verify',
    action: 'run-headed',
    params: {},
    locale: 'zh-CN',
    context: ctx,
  })
  assert.match(headedActRes.notice, /riff verify: PASS/)
  assert.deepEqual(harness.commands[1].args, ['verify', 'run', '--full', '--headed'])

  const searchRes = await harness.hook('action.run', { action: 'open-verify', locale: 'en' })
  assert.deepEqual(searchRes, { open: { view: 'verify' } })
})

test('verify pane renders review.json verdict, round, roundCapExceeded banner, and High severity / removed-guard alerts', async () => {
  const latest = {
    verdict: 'PASS',
    runId: '20270101T100000Z-feedbeef',
    durationMs: 420,
    workspaceDigest: 'ws-sha256:00112233445566778899',
    probes: [{ id: 'unit_tests', kind: 'command', passed: true, summary: 'all green' }],
  }
  const reviewFailExceeded = {
    schemaVersion: 1,
    verdict: 'FAIL',
    riskTier: 'security_or_concurrency',
    round: 3,
    roundCapExceeded: true,
    deterministicFindings: [
      {
        file: 'src/api/orders.rs',
        line: 42,
        category: 'removed_auth_guard',
        severity: 'high',
        source: 'deterministic',
        message: 'Removed require_auth(req) without replacement guard in hunk',
      },
      {
        file: 'src/db/invoices.rs',
        line: 91,
        category: 'removed_tenant_isolation',
        severity: 'high',
        source: 'deterministic',
        message: 'Removed tenant_id filter in SQL query without equivalent guard',
      },
      {
        file: 'src/util/http.rs',
        line: 15,
        category: 'removed_error_or_timeout_guard',
        severity: 'medium',
        source: 'deterministic',
        message: 'Removed request timeout wrapper',
      },
    ],
    externalFindings: [
      {
        file: 'src/auth/jwt.rs',
        line: 108,
        category: 'token_validation',
        severity: 'High',
        source: 'external',
        message: 'Signature verification skipped when alg is none',
      },
    ],
    findings: [
      {
        id: 'F-1',
        severity: 'high',
        path: 'src/api/orders.rs',
        line: 42,
        summary: 'Removed require_auth(req) without replacement guard in hunk',
        status: 'open',
        round: 3,
      },
      {
        id: 'F-2',
        severity: 'high',
        path: 'src/api/billing.rs',
        line: 17,
        summary: 'Already fixed in round 2',
        status: 'resolved',
        round: 2,
      },
      {
        id: 'removed_security_guard-3',
        severity: 'high',
        path: 'src/config/schema.rs',
        line: 29,
        summary: 'Deleted deny_unknown_fields attribute',
        status: 'open',
        round: 3,
      },
    ],
  }

  const harness = createSandboxHarness({
    sessionFiles: {
      'sess-rev-1': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/review.json': JSON.stringify(reviewFailExceeded),
      },
    },
    gitStatus: { branch: 'feat/auth-refactor', detached: false, changes: { files: 0 } },
  })

  const ctx = {
    session: { id: 'sess-rev-1', projectName: 'demo', title: 'Auth Refactor' },
    project: { projectKey: 'proj-demo', projectName: 'demo' },
  }

  // English locale assertions
  const viewEn = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: ctx,
  })
  assert.equal(viewEn.badges[0].text, 'PASS')
  assert.ok(viewEn.badges.some((b) => b.text === 'Review FAIL' && b.tone === 'danger'))
  assert.ok(viewEn.badges.some((b) => b.text === 'Round Cap Exceeded (R3)' && b.tone === 'warning'))
  assert.ok(viewEn.badges.some((b) => b.text === 'Removed Guard ×3' && b.tone === 'danger'))
  assert.equal(viewEn.fields.find((f) => f.label === 'Review Verdict')?.value, 'FAIL')
  assert.equal(viewEn.fields.find((f) => f.label === 'Review Round')?.value, '3 / 2 (cap exceeded)')
  assert.ok(viewEn.body.includes('WARNING (roundCapExceeded)'))
  assert.ok(viewEn.body.includes('High Severity Findings (4)'))
  assert.ok(viewEn.body.includes('[REMOVED GUARD]'))
  assert.ok(viewEn.body.includes('`src/api/orders.rs:42` (`removed_auth_guard`)'))
  assert.ok(viewEn.body.includes('`src/db/invoices.rs:91` (`removed_tenant_isolation`)'))
  assert.ok(viewEn.body.includes('`src/auth/jwt.rs:108` (`token_validation`)'))
  assert.ok(viewEn.body.includes('`src/config/schema.rs:29` (`removed_security_guard-3`)'))
  // Resolved ledger findings and medium-only findings must not pollute the High severity list.
  assert.ok(!viewEn.body.includes('Already fixed in round 2'))
  assert.ok(!viewEn.body.includes('Removed request timeout wrapper'))

  // zh-CN locale assertions
  const viewZh = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'zh-CN',
    context: ctx,
  })
  assert.ok(viewZh.badges.some((b) => b.text === '审查 FAIL' && b.tone === 'danger'))
  assert.ok(viewZh.badges.some((b) => b.text === '轮次超限 (R3)' && b.tone === 'warning'))
  assert.ok(viewZh.badges.some((b) => b.text === '移除守卫告警 ×3' && b.tone === 'danger'))
  assert.equal(viewZh.fields.find((f) => f.label === '审查结论')?.value, 'FAIL')
  assert.equal(viewZh.fields.find((f) => f.label === '审查轮次')?.value, '3 / 2 (超限)')
  assert.ok(viewZh.body.includes('警告 (roundCapExceeded)'))
  assert.ok(viewZh.body.includes('[移除守卫告警]'))
})

test('verify pane handles clean PASS review.json, inferred >2 WARN round cap, and corrupt review.json gracefully', async () => {
  const latest = {
    verdict: 'PASS',
    runId: '20270101T100500Z-11223344',
    durationMs: 120,
    workspaceDigest: 'ws-sha256:aabbccddeeff0011',
    probes: [{ id: 'tests', kind: 'command', passed: true, summary: 'ok' }],
  }

  const harness = createSandboxHarness({
    sessionFiles: {
      'sess-pass': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/review.json': JSON.stringify({
          verdict: 'PASS',
          round: 2,
          deterministicFindings: [],
          findings: [],
        }),
      },
      'sess-warn-inferred': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/review.json': JSON.stringify({
          verdict: 'WARN',
          findings: [
            {
              id: 'W-1',
              severity: 'high',
              path: 'src/rate_limit.rs',
              line: 55,
              summary: 'Rate limiter bypassed on retry path',
              status: 'open',
              round: 4,
            },
          ],
        }),
      },
      'sess-corrupt': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/review.json': '{not valid json',
      },
    },
    gitStatus: { branch: 'feat/cleanup', detached: false, changes: { files: 0 } },
  })

  // 1. Clean PASS at round 2 -> no roundCapExceeded banner, no High findings block
  const passView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-pass', projectName: 'demo' } },
  })
  assert.ok(passView.badges.some((b) => b.text === 'Review PASS' && b.tone === 'success'))
  assert.ok(!passView.badges.some((b) => b.text.includes('Round Cap Exceeded')))
  assert.equal(passView.fields.find((f) => f.label === 'Review Round')?.value, '2 / 2')
  assert.ok(!passView.body.includes('roundCapExceeded'))
  assert.ok(!passView.body.includes('High Severity Findings'))

  // 2. Older review.json with WARN + ledger round 4 (no root roundCapExceeded) -> infers cap exceeded
  const warnView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-warn-inferred', projectName: 'demo' } },
  })
  assert.ok(warnView.badges.some((b) => b.text === 'Review WARN' && b.tone === 'warning'))
  assert.ok(warnView.badges.some((b) => b.text === 'Round Cap Exceeded (R4)' && b.tone === 'warning'))
  assert.equal(warnView.fields.find((f) => f.label === 'Review Round')?.value, '4 / 2 (cap exceeded)')
  assert.ok(warnView.body.includes('WARNING (roundCapExceeded)'))
  assert.ok(warnView.body.includes('`src/rate_limit.rs:55` (`W-1`)'))

  // 3. Corrupt review.json preserves main latest.json verify pane cleanly
  const corruptView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-corrupt', projectName: 'demo' } },
  })
  assert.equal(corruptView.badges[0].text, 'PASS')
  assert.ok(corruptView.badges.some((b) => b.text === 'Review JSON error' && b.tone === 'warning'))
  assert.ok(corruptView.body.includes('**PASS** `tests`'))
  assert.ok(corruptView.body.includes('Could not parse `.riff/evidence/review.json`'))
})

test('verify pane renders Vault/SiblingMain evidence and review-only repos without local .riff/verify.toml', async () => {
  const latest = {
    verdict: 'PASS',
    runId: '20270101T110000Z-a1b2c3d4',
    durationMs: 310,
    workspaceDigest: 'ws-sha256:1234567890abcdef',
    probes: [{ id: 'vault_unit', kind: 'command', passed: true, summary: 'passed via vault' }],
  }
  const reviewFail = {
    schemaVersion: 1,
    verdict: 'FAIL',
    riskTier: 'security_or_concurrency',
    round: 3,
    roundCapExceeded: true,
    deterministicFindings: [
      {
        file: 'billing/calc.py',
        line: 12,
        category: 'removed_auth_guard',
        severity: 'high',
        source: 'deterministic',
        message: 'Removed require_auth(req) without replacement guard',
      },
    ],
    findings: [],
  }

  const harness = createSandboxHarness({
    sessionFiles: {
      // Vault / SiblingMain worktree: NO local .riff/verify.toml, has latest.json + review.json
      'sess-vault-wt': {
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/review.json': JSON.stringify(reviewFail),
      },
      // Review-only workspace: NO local .riff/verify.toml and NO latest.json, ONLY review.json
      'sess-review-only': {
        '.riff/evidence/review.json': JSON.stringify(reviewFail),
      },
      // Truly unconfigured repo: none of the three files exist
      'sess-empty': {},
    },
    gitStatus: { branch: 'feat/vault-wt', detached: false, changes: { files: 1 } },
  })

  // 1. Vault / SiblingMain worktree renders probes, review FAIL, roundCapExceeded, and [REMOVED GUARD]
  const vaultView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-vault-wt', projectName: 'demo' } },
  })
  assert.equal(vaultView.title, 'Verification: PASS')
  assert.equal(vaultView.badges[0].text, 'PASS')
  assert.ok(vaultView.badges.some((b) => b.text === 'Review FAIL' && b.tone === 'danger'))
  assert.ok(vaultView.badges.some((b) => b.text === 'Round Cap Exceeded (R3)' && b.tone === 'warning'))
  assert.ok(vaultView.badges.some((b) => b.text === 'Removed Guard ×1' && b.tone === 'danger'))
  assert.ok(vaultView.body.includes('**PASS** `vault_unit`'))
  assert.ok(vaultView.body.includes('[REMOVED GUARD]'))
  assert.ok(vaultView.body.includes('`billing/calc.py:12`'))
  assert.ok(Array.isArray(vaultView.actions) && vaultView.actions.length > 0)

  // 2. Review-only repo surfaces review.json without falsely claiming `.riff/verify.toml` exists
  const reviewOnlyView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-review-only', projectName: 'demo' } },
  })
  assert.equal(reviewOnlyView.title, 'Code Review: FAIL')
  assert.equal(reviewOnlyView.icon, 'alert')
  assert.ok(reviewOnlyView.badges.some((b) => b.text === 'Review FAIL' && b.tone === 'danger'))
  assert.ok(reviewOnlyView.body.includes('WARNING (roundCapExceeded)'))
  assert.ok(reviewOnlyView.body.includes('[REMOVED GUARD]'))
  assert.ok(!reviewOnlyView.body.includes('Detected `.riff/verify.toml`'))

  // 3. Truly unconfigured repo still shows "No .riff/verify.toml Found"
  const emptyView = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-empty', projectName: 'demo' } },
  })
  assert.equal(emptyView.title, 'No .riff/verify.toml Found')
})

test('evaluateSwarmHealth detects stalls, targets who can unstick, skips working/[done], and deduplicates per headSeq', () => {
  const harness = createSandboxHarness()
  const evaluate = harness.exports.evaluateSwarmHealth
  assert.equal(typeof evaluate, 'function')

  const baseMs = Date.parse('2027-01-01T10:00:00Z')
  const stallMs = 300_000

  // 1. Healthy working swarm never alerts even past stall threshold
  const working = evaluate(
    {
      roster: [
        { name: 'coordinator', state: 'waiting' },
        { name: 'worker-1', state: 'working' },
      ],
      messages: [
        { seq: 5, sender: 'coordinator', ts: '2027-01-01T10:00:00Z', text: '@worker-1 build module' },
      ],
    },
    baseMs + 900_000,
    stallMs,
  )
  assert.equal(working.stalled, false)
  assert.equal(working.action, 'noop')
  assert.deepEqual(Array.from(working.activeWorkers), ['worker-1'])

  // 2. [done] finished swarm never alerts
  const finished = evaluate(
    {
      roster: { coordinator: 'waiting', 'worker-1': 'waiting' },
      messages: [
        { seq: 8, sender: 'worker-1', ts: '2027-01-01T10:00:00Z', text: '@coordinator [done] all tests pass' },
      ],
    },
    baseMs + 1_200_000,
    stallMs,
  )
  assert.equal(finished.stalled, false)
  assert.equal(finished.action, 'noop')
  assert.match(finished.reason, /\[done\]/)

  // 3. Idle below threshold is noop
  const fresh = evaluate(
    {
      roster: { coordinator: 'waiting', 'worker-1': 'waiting' },
      messages: [
        { seq: 9, sender: 'worker-1', ts: baseMs, text: 'waiting on follow-up' },
      ],
    },
    baseMs + 120_000,
    stallMs,
  )
  assert.equal(fresh.stalled, false)
  assert.equal(fresh.action, 'noop')
  assert.equal(fresh.idleSeconds, 120)

  // 4. Unanswered @mention targets idle worker (ignoring npm scopes and backticked [done] instructions)
  const mentionStall = evaluate(
    {
      roster: { coordinator: 'waiting', verifier: 'waiting' },
      messages: [
        {
          seq: 12,
          sender: 'coordinator',
          ts: '2027-01-01T10:00:00Z',
          text: '@verifier check @kettuai/plugin-api and post `@coordinator [done]` when ready.',
        },
      ],
    },
    baseMs + 360_000,
    stallMs,
  )
  assert.equal(mentionStall.stalled, true)
  assert.equal(mentionStall.action, 'nudge')
  assert.equal(mentionStall.target, '@verifier')
  assert.equal(mentionStall.headSeq, 12)
  assert.equal(mentionStall.deduplicated, false)

  // 5. Deduplication on same headSeq suppresses repeat nudge; new headSeq resets it
  const deduped = evaluate(
    {
      roster: { coordinator: 'waiting', verifier: 'waiting' },
      lastNudgedSeq: 12,
      messages: [
        { seq: 12, sender: 'coordinator', ts: '2027-01-01T10:00:00Z', text: '@verifier check build' },
      ],
    },
    baseMs + 600_000,
    stallMs,
  )
  assert.equal(deduped.stalled, true)
  assert.equal(deduped.action, 'noop')
  assert.equal(deduped.deduplicated, true)

  const afterNewSeq = evaluate(
    {
      roster: { coordinator: 'waiting', verifier: 'killed' },
      lastNudgedSeq: 12,
      messages: [
        { seq: 13, sender: 'worker-2', ts: '2027-01-01T10:00:00Z', text: 'mail dev@example.com; @verifier ping' },
      ],
    },
    baseMs + 400_000,
    stallMs,
  )
  assert.equal(afterNewSeq.stalled, true)
  assert.equal(afterNewSeq.action, 'nudge')
  assert.equal(afterNewSeq.target, '@coordinator')
  assert.equal(afterNewSeq.headSeq, 13)
  assert.equal(afterNewSeq.deduplicated, false)

  // 6. Empty/null board state is safe noop
  assert.equal(evaluate(null, baseMs, stallMs).action, 'noop')
  assert.equal(evaluate({ messages: [] }, baseMs, stallMs).action, 'noop')
})

test('health view surfaces Vault/local harness, verify.review.mode readiness, doctor bloat warnings, and swarm watchdog', async () => {
  const doctorWithBloat = [
    'riff 0.7.2 (/root/.riff)',
    '  [ok  ] core       config             /root/.riff/config.json (verify.review.mode=advisory)',
    '  [WARN] hosts      skill_duplicates   claude-code: 3 duplicate skill(s) (~600 wasted tokens/turn)',
    '  [opt ] hosts      prompt_shadowing   shadowing prompt file(s) may cause duplicate rules: ~/.gemini/GEMINI.md',
    '  [ok  ] hosts      hook_duplicates    no duplicate global Stop hooks across plugins and user configs',
  ].join('\n')

  const harness = createSandboxHarness({
    sessionFiles: {
      'sess-vault': {
        '.riff/evidence/review.json': JSON.stringify({ verdict: 'PASS', round: 1, findings: [] }),
        '.riff/swarm-board.json': JSON.stringify({
          roster: { coordinator: 'waiting', verifier: 'waiting' },
          messages: [
            {
              seq: 42,
              sender: 'coordinator',
              ts: '2027-01-01T10:00:00Z',
              text: '@verifier inspect vault health patch',
            },
          ],
        }),
      },
      'sess-local': {
        '.riff/verify.toml': 'version = 1\n',
      },
    },
    processRun: ({ args, session }) => {
      if (args?.[0] === '--version') {
        return { exitCode: 0, stdout: 'riff 0.7.2\n', stderr: '', timedOut: false }
      }
      if (args?.[0] === 'doctor') {
        return { exitCode: 0, stdout: `${doctorWithBloat}\n`, stderr: '', timedOut: false }
      }
      if (args?.[0] === 'verify' && args?.[1] === 'status') {
        if (session === 'sess-vault') {
          return {
            exitCode: 0,
            stdout: JSON.stringify({
              harnessPresent: true,
              harnessSource: 'vault',
              harnessTrusted: true,
            }),
            stderr: '',
            timedOut: false,
          }
        }
        return {
          exitCode: 0,
          stdout: JSON.stringify({
            harnessPresent: true,
            harnessSource: 'local',
            harnessTrusted: true,
            reviewMode: 'enforce',
          }),
          stderr: '',
          timedOut: false,
        }
      }
      return { exitCode: 0, stdout: 'OK\n', stderr: '', timedOut: false }
    },
  })

  // 1. Vault harness + advisory review mode + bloat warnings + stalled swarm board (EN)
  const vaultHealth = await harness.hook('view.data', {
    view: 'health',
    params: { nowMs: Date.parse('2027-01-01T10:10:00Z'), stallMs: 300_000 },
    locale: 'en',
    context: { session: { id: 'sess-vault', projectName: 'demo' } },
  })
  assert.equal(vaultHealth.title, 'riff 0.7.2')
  assert.equal(vaultHealth.badges[0].tone, 'success')
  assert.ok(vaultHealth.badges.some((b) => b.text === 'Context bloat risk (2)' && b.tone === 'warning'))
  assert.ok(vaultHealth.badges.some((b) => b.text === 'Vault harness active'))
  assert.ok(vaultHealth.badges.some((b) => b.text === 'review.mode=advisory'))
  assert.ok(vaultHealth.badges.some((b) => b.text === 'Swarm stalled -> @verifier' && b.tone === 'warning'))
  assert.match(
    vaultHealth.fields.find((f) => f.label === 'Verify Harness')?.value || '',
    /Host Vault.*trusted/,
  )
  assert.match(
    vaultHealth.fields.find((f) => f.label === 'Review Mode (verify.review.mode)')?.value || '',
    /advisory.*review\.json: PASS R1/,
  )
  assert.ok(vaultHealth.body.includes('Detected context/hook bloat warnings'))
  assert.ok(vaultHealth.body.includes('skill_duplicates'))
  assert.ok(vaultHealth.body.includes('scripts/swarm-watchdog.py'))

  // 2. Local .riff/verify.toml + enforce review mode (zh-CN)
  const localHealthZh = await harness.hook('view.data', {
    view: 'health',
    params: {},
    locale: 'zh-CN',
    context: { session: { id: 'sess-local', projectName: 'demo' } },
  })
  assert.ok(localHealthZh.badges.some((b) => b.text === '验证基建就绪'))
  assert.ok(localHealthZh.badges.some((b) => b.text === 'review.mode=enforce'))
  assert.match(
    localHealthZh.fields.find((f) => f.label === '验证基建 (Harness)')?.value || '',
    /本地 \(\.riff\/verify\.toml\)/,
  )
  assert.ok(localHealthZh.body.includes('会话卫生、基建与看门狗建议'))

  // 3. Settings/Marketplace view without project context stays clean and non-throwing
  const standaloneHealth = await harness.hook('view.data', {
    view: 'health',
    params: {},
    locale: 'en',
  })
  assert.equal(standaloneHealth.title, 'riff 0.7.2')
  assert.equal(standaloneHealth.badges[0].tone, 'success')
  assert.ok(standaloneHealth.body.includes('Session Hygiene, Harness & Watchdog Guidance'))
})

test('health view parses riff verify status --json when exitCode is 1 (dirty/untrusted Vault harness)', async () => {
  const harness = createSandboxHarness({
    sessionFiles: {
      'sess-untrusted': {},
      'sess-dirty-trusted': {},
    },
    processRun: ({ args, session }) => {
      if (args?.[0] === '--version') {
        return { exitCode: 0, stdout: 'riff 0.8.0\n', stderr: '', timedOut: false }
      }
      if (args?.[0] === 'doctor') {
        return { exitCode: 0, stdout: 'riff 0.8.0 (/root/.riff)\n', stderr: '', timedOut: false }
      }
      if (args?.[0] === 'verify' && args?.[1] === 'status') {
        if (session === 'sess-untrusted') {
          return {
            exitCode: 1,
            stdout: JSON.stringify({
              harnessPresent: true,
              harnessSource: 'vault',
              harnessTrusted: false,
              receiptFresh: false,
            }),
            stderr: '',
            timedOut: false,
          }
        }
        return {
          exitCode: 1,
          stdout: JSON.stringify({
            harnessPresent: true,
            harnessSource: 'vault',
            harnessTrusted: true,
            receiptFresh: false,
          }),
          stderr: '',
          timedOut: false,
        }
      }
      return { exitCode: 0, stdout: 'OK\n', stderr: '', timedOut: false }
    },
  })

  // Untrusted Vault harness (riff verify status intentionally exits 1 with valid JSON)
  const untrusted = await harness.hook('view.data', {
    view: 'health',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-untrusted', projectName: 'demo' } },
  })
  const untrustedField = untrusted.fields.find((f) => f.label === 'Verify Harness')?.value || ''
  assert.match(untrustedField, /Host Vault.*untrusted — run riff verify trust/)
  assert.ok(!untrustedField.includes('No local .riff/verify.toml'))

  // Trusted Vault harness with stale/dirty workspace (riff verify status also exits 1)
  const dirtyTrusted = await harness.hook('view.data', {
    view: 'health',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-dirty-trusted', projectName: 'demo' } },
  })
  assert.ok(dirtyTrusted.badges.some((b) => b.text === 'Vault harness active'))
  const dirtyField = dirtyTrusted.fields.find((f) => f.label === 'Verify Harness')?.value || ''
  assert.match(dirtyField, /Host Vault.*\(trusted\)/)
})

test('official @kettuai/plugin-api/testing loadPlugin passes when built package and SDK are present', async (t) => {
  let testingMod = null
  try {
    testingMod = await import('@kettuai/plugin-api/testing')
  } catch {
    t.skip('@kettuai/plugin-api/testing not installed in current NODE_PATH')
    return
  }
  if (!fs.existsSync(path.join(BUILT_PLUGIN_DIR, 'plugin.json'))) {
    t.skip(`built package not found at ${BUILT_PLUGIN_DIR}`)
    return
  }

  const plugin = testingMod.loadPlugin(BUILT_PLUGIN_DIR, {
    processRun: ({ args }) => {
      if (args?.[0] === '--version') {
        return { exitCode: 0, stdout: 'riff 0.5.3\n', stderr: '', durationMs: 5 }
      }
      return { exitCode: 0, stdout: 'doctor: all checks ok\n', stderr: '', durationMs: 12 }
    },
  })
  const health = await plugin.hook('view.data', { view: 'health', params: {}, locale: 'en' })
  assert.equal(health.title, 'riff 0.5.3')
  assert.equal(health.badges[0].tone, 'success')
})

test('buildCrossRepoHandoffPacket builds structured packet, scrubs secrets/tokens, and handles missing fields', () => {
  const harness = createSandboxHarness()
  const buildPacket = harness.exports.buildCrossRepoHandoffPacket
  assert.equal(typeof buildPacket, 'function')

  // 1. Clean structured packet preserves git SHA and ws-sha256 receipt digest untouched
  const clean = buildPacket({
    sourceRepo: 'blxzer77/riff-plugins',
    sourceBranch: 'feat/p4-kettu-dispatch',
    sourceSha: '5992801abcdef',
    targetRepo: 'blxzer77/downstream-app',
    goal: 'Adopt riff v0.9.0 auto-merge gate and verify downstream canary',
    contractOrEvidence: 'ws-sha256:45ce4cc61bb89900; canary: riff verify canary --all',
    acceptanceCriteria: [
      'riff verify run --tier full passes with 0 failures',
      'riff verify gate --auto-merge-eligible reports AUTO_MERGE_ELIGIBLE',
    ],
    nonGoals: ['Do not edit billing or auth routes'],
  })
  assert.equal(clean.schemaVersion, 1)
  assert.equal(clean.valid, true)
  assert.deepEqual(Array.from(clean.missingFields), [])
  assert.equal(clean.redactedCount, 0)
  assert.equal(clean.sourceRepo, 'blxzer77/riff-plugins')
  assert.equal(clean.sourceBranch, 'feat/p4-kettu-dispatch')
  assert.equal(clean.sourceSha, '5992801abcdef')
  assert.equal(clean.targetRepo, 'blxzer77/downstream-app')
  assert.equal(clean.contractOrEvidence, 'ws-sha256:45ce4cc61bb89900; canary: riff verify canary --all')
  assert.equal(clean.acceptanceCriteria.length, 2)
  assert.equal(clean.nonGoals.length, 1)
  assert.ok(clean.markdown.includes('blxzer77/riff-plugins'))
  assert.ok(clean.markdown.includes('blxzer77/downstream-app'))
  assert.ok(clean.markdown.includes('5992801abcdef'))
  assert.ok(clean.handoffPrompt.includes('Cross-repo handoff dispatched from blxzer77/riff-plugins'))
  assert.ok(clean.handoffPrompt.includes('ws-sha256:45ce4cc61bb89900'))
  assert.ok(clean.handoffPrompt.includes('Do not edit billing or auth routes'))

  // 2. Scrubs tokens, API keys, JWTs, credentialed URLs, env vars, and private keys
  const rawSecrets = [
    'ghp_1234567890abcdef1234567890abcdef1234',
    'sk-proj-abc1234567890XYZ987654321',
    'xoxb-1234567890-1234567890-abcdef123456',
    'AKIAIOSFODNN7EXAMPLE',
    'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature12345678',
    'supersecretpass',
    'tok_secret_999',
    'my-db-secret-pass',
    'MIIE_FAKE_PRIVATE_KEY_BODY',
  ]
  const leaky = buildPacket({
    source_repo: 'org/upstream',
    source_branch: 'main',
    source_sha: '5992801',
    target_repo: 'org/downstream',
    goal: `Sync with https://alice:${rawSecrets[5]}@git.example.com/org/repo.git?token=${rawSecrets[6]} using ${rawSecrets[0]}`,
    contract_or_evidence: `Authorization: Bearer ${rawSecrets[4]}; OPENAI_API_KEY=${rawSecrets[1]}; DATABASE_URL=postgres://admin:${rawSecrets[7]}@db.internal:5432/prod; ws-sha256:45ce4cc61bb89900`,
    acceptance_criteria: [
      `Verify Slack webhook ${rawSecrets[2]} and AWS ${rawSecrets[3]} are never logged`,
      `-----BEGIN RSA PRIVATE KEY-----\n${rawSecrets[8]}\n-----END RSA PRIVATE KEY-----`,
    ],
    non_goals: '- Never rotate api_key: "inline-secret-value-42"\n- Leave migrations untouched',
  })
  assert.equal(leaky.valid, true)
  assert.ok(leaky.redactedCount >= 8, `expected >= 8 redactions, got ${leaky.redactedCount}`)
  const serialized = JSON.stringify(leaky)
  for (const secret of rawSecrets) {
    assert.ok(!serialized.includes(secret), `raw secret leaked into packet: ${secret}`)
  }
  assert.ok(!serialized.includes('inline-secret-value-42'))
  // Preserves legitimate non-secrets
  assert.equal(leaky.sourceSha, '5992801')
  assert.ok(leaky.contractOrEvidence.includes('ws-sha256:45ce4cc61bb89900'))
  assert.ok(leaky.contractOrEvidence.includes('Authorization: Bearer [REDACTED]'))
  assert.ok(leaky.markdown.includes('Redacted'))
  assert.deepEqual(Array.from(leaky.nonGoals), ['Never rotate api_key: [REDACTED]', 'Leave migrations untouched'])

  // 3. Missing / null / malformed input fails gracefully without throwing
  const empty = buildPacket(null)
  assert.equal(empty.valid, false)
  assert.deepEqual(Array.from(empty.missingFields), ['sourceRepo', 'targetRepo', 'goal'])
  assert.deepEqual(Array.from(empty.acceptanceCriteria), [])
  assert.deepEqual(Array.from(empty.nonGoals), [])
  assert.ok(empty.handoffPrompt.includes('(unspecified)'))
})

test('summarizePolicyApprovals parses activeApprovals, activeLeases, killSwitch, and renders read-only guidance', () => {
  const harness = createSandboxHarness()
  const summarize = harness.exports.summarizePolicyApprovals
  assert.equal(typeof summarize, 'function')

  const nowSecs = 1_800_000_000
  const policyJson = JSON.stringify({
    policyPath: '/root/.riff/policy.toml',
    policyPresent: true,
    valid: true,
    killSwitch: true,
    ruleCount: 3,
    denyRuleCount: 1,
    requireApprovalRuleCount: 2,
    ruleIds: ['block-prod-delete', 'approve-deploy', 'approve-release'],
    activeApprovals: [
      {
        workspaceHash: 'ws-aabb1122',
        digest: 'deadbeef1234',
        createdAt: nowSecs - 60,
        expiresAt: nowSecs + 240,
        note: 'human verified staging push',
      },
    ],
    activeLeases: [
      {
        id: 'lease-01',
        workspaceHash: 'ws-aabb1122',
        ruleId: 'approve-deploy',
        commandPrefix: 'terraform plan',
        createdAt: nowSecs - 300,
        expiresAt: nowSecs + 1500,
        useCount: 3,
        note: 'release window',
      },
      {
        id: 'lease-02',
        workspaceHash: 'ws-ccdd3344',
        ruleId: 'approve-release',
        commandPrefix: null,
        createdAt: nowSecs - 100,
        expiresAt: nowSecs + 5400,
        useCount: 0,
      },
    ],
  })

  const en = summarize(policyJson, 'en', nowSecs)
  assert.equal(en.available, true)
  assert.equal(en.parseError, null)
  assert.equal(en.killSwitch, true)
  assert.equal(en.activeApprovals.length, 1)
  assert.equal(en.activeLeases.length, 2)
  assert.ok(en.badges.some((b) => b.text === 'Kill Switch ACTIVE' && b.tone === 'danger'))
  assert.ok(en.badges.some((b) => b.text === 'Active Leases ×2' && b.tone === 'info'))
  assert.ok(en.badges.some((b) => b.text === 'Single-Use Approvals ×1' && b.tone === 'info'))
  assert.ok(en.markdown.includes('Async Approval & Lease Status'))
  assert.ok(en.markdown.includes('KILL SWITCH ACTIVE'))
  assert.ok(en.markdown.includes('`deadbeef1234`'))
  assert.ok(en.markdown.includes('TTL `4m`'))
  assert.ok(en.markdown.includes('`lease-01` · rule `approve-deploy` · prefix `terraform plan`'))
  assert.ok(en.markdown.includes('TTL `25m` · uses `3`'))
  assert.ok(en.markdown.includes('`lease-02` · rule `approve-release`'))
  assert.ok(en.markdown.includes('TTL `1h 30m` · uses `0`'))
  assert.ok(en.markdown.includes('riff approve <digest> --cwd <workspace>'))
  assert.ok(en.markdown.includes('riff approve --lease --rule <rule_id>'))
  assert.ok(en.markdown.includes('Read-only inspector (never self-approves)'))

  // zh-CN parity + snake_case input support
  const zh = summarize(
    {
      policy_present: true,
      valid: true,
      kill_switch: false,
      rule_count: 1,
      deny_rule_count: 0,
      require_approval_rule_count: 1,
      rule_ids: ['approve-deploy'],
      active_approvals: [],
      active_leases: [
        {
          id: 'lease-zh',
          workspace_hash: 'ws-9988',
          rule_id: 'approve-deploy',
          command_prefix: 'helm upgrade',
          expires_at: nowSecs + 90,
          use_count: 2,
        },
      ],
    },
    'zh-CN',
    nowSecs,
  )
  assert.equal(zh.available, true)
  assert.ok(zh.badges.some((b) => b.text === '能力租约 ×1' && b.tone === 'info'))
  assert.ok(zh.markdown.includes('异步审批与能力租约状态'))
  assert.ok(zh.markdown.includes('绝不自动审批'))
  assert.ok(zh.markdown.includes('riff approve --lease --rule approve-deploy'))
  assert.ok(zh.markdown.includes('TTL `1m 30s` · uses `2`'))

  // Malformed JSON and null inputs degrade cleanly without throwing
  const bad = summarize('{not json', 'en', nowSecs)
  assert.equal(bad.available, false)
  assert.ok(typeof bad.parseError === 'string' && bad.parseError.length > 0)
  assert.equal(summarize(null, 'en', nowSecs).available, false)
})

test('health page and verify pane surface policy status approvals/leases and auto-merge.json eligibility badges', async () => {
  const nowSecs = 1_800_000_000
  const latest = {
    verdict: 'PASS',
    runId: '20270101T120000Z-aaaa1111',
    durationMs: 250,
    workspaceDigest: 'ws-sha256:0011223344556677',
    probes: [{ id: 'unit', kind: 'command', passed: true, summary: 'all pass' }],
  }
  const policyStatus = {
    policyPath: '/root/.riff/policy.toml',
    policyPresent: true,
    valid: true,
    killSwitch: false,
    ruleCount: 2,
    denyRuleCount: 1,
    requireApprovalRuleCount: 1,
    ruleIds: ['deny-rm', 'approve-deploy'],
    activeApprovals: [
      {
        workspaceHash: 'ws-1122',
        digest: 'a1b2c3d4e5f6',
        createdAt: nowSecs - 30,
        expiresAt: nowSecs + 270,
      },
    ],
    activeLeases: [
      {
        id: 'lease-abc',
        workspaceHash: 'ws-1122',
        ruleId: 'approve-deploy',
        commandPrefix: 'deploy --staging',
        createdAt: nowSecs - 60,
        expiresAt: nowSecs + 1740,
        useCount: 1,
      },
    ],
  }

  const harness = createSandboxHarness({
    sessionFiles: {
      'sess-auto-ok': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/auto-merge.json': JSON.stringify({
          eligible: true,
          decision: 'AUTO_MERGE_ELIGIBLE',
          workspaceDigest: 'ws-sha256:0011223344556677',
          riskTier: 'low',
          changedFiles: ['src/format.ts', 'tests/format.test.ts'],
          diffLines: 48,
          maxDiffLines: 400,
          highRiskFindings: 0,
          removedGuardFindings: 0,
          reasons: [],
        }),
      },
      'sess-auto-human': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/auto-merge.json': JSON.stringify({
          eligible: false,
          decision: 'HUMAN_REVIEW_REQUIRED',
          risk_tier: 'high',
          changed_files: ['.github/workflows/ci.yml', 'src/auth/jwt.rs'],
          diff_lines: 460,
          max_diff_lines: 400,
          high_risk_findings: 1,
          removed_guard_findings: 1,
          reasons: [
            'touches sensitive path .github/workflows/ci.yml',
            'diff size 460 exceeds max_diff_lines 400',
          ],
        }),
      },
      'sess-auto-corrupt': {
        '.riff/verify.toml': 'version = 1\n',
        '.riff/evidence/latest.json': JSON.stringify(latest),
        '.riff/evidence/auto-merge.json': '{bad json',
      },
    },
    gitStatus: { branch: 'feat/p4-ux', detached: false, changes: { files: 0 } },
    processRun: ({ args }) => {
      if (args?.[0] === '--version') {
        return { exitCode: 0, stdout: 'riff 0.9.0\n', stderr: '', timedOut: false }
      }
      if (args?.[0] === 'doctor') {
        return { exitCode: 0, stdout: 'riff 0.9.0 (/root/.riff)\n', stderr: '', timedOut: false }
      }
      if (args?.[0] === 'policy' && args?.[1] === 'status') {
        return { exitCode: 0, stdout: JSON.stringify(policyStatus), stderr: '', timedOut: false }
      }
      return { exitCode: 1, stdout: '', stderr: 'unsupported', timedOut: false }
    },
  })

  // 1. Health page renders policy approvals/leases + Auto-Merge Eligible badge
  const healthEn = await harness.hook('view.data', {
    view: 'health',
    params: { nowSecs },
    locale: 'en',
    context: { session: { id: 'sess-auto-ok', projectName: 'demo' } },
  })
  assert.equal(healthEn.badges[0].tone, 'success')
  assert.ok(healthEn.badges.some((b) => b.text === 'Active Leases ×1' && b.tone === 'info'))
  assert.ok(healthEn.badges.some((b) => b.text === 'Single-Use Approvals ×1' && b.tone === 'info'))
  assert.ok(healthEn.badges.some((b) => b.text === 'Auto-Merge Eligible' && b.tone === 'success'))
  assert.ok(healthEn.fields.some((f) => f.label === 'Policy & Approvals' && f.value.includes('1 lease(s)')))
  assert.ok(healthEn.fields.some((f) => f.label === 'Auto-Merge' && f.value.includes('AUTO_MERGE_ELIGIBLE')))
  assert.ok(healthEn.body.includes('Async Approval & Lease Status'))
  assert.ok(healthEn.body.includes('`lease-abc` · rule `approve-deploy` · prefix `deploy --staging`'))
  assert.ok(healthEn.body.includes('`a1b2c3d4e5f6`'))

  // 2. Verify pane renders AUTO_MERGE_ELIGIBLE (en & zh-CN) while keeping verdict at badges[0]
  const verifyOk = await harness.hook('view.data', {
    view: 'verify',
    params: { policyStatus, nowSecs },
    locale: 'en',
    context: { session: { id: 'sess-auto-ok', projectName: 'demo' } },
  })
  assert.equal(verifyOk.badges[0].text, 'PASS')
  assert.ok(verifyOk.badges.some((b) => b.text === 'Auto-Merge Eligible' && b.tone === 'success'))
  assert.ok(verifyOk.badges.some((b) => b.text === 'Active Leases ×1' && b.tone === 'info'))
  assert.ok(verifyOk.fields.some((f) => f.label === 'Auto-Merge' && f.value.includes('48/400 LOC')))
  assert.ok(verifyOk.body.includes('Auto-Merge Eligibility'))
  assert.ok(verifyOk.body.includes('Async Approval & Lease Status'))

  const verifyOkZh = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'zh-CN',
    context: { session: { id: 'sess-auto-ok', projectName: 'demo' } },
  })
  assert.ok(verifyOkZh.badges.some((b) => b.text === '可自动合并 (AUTO_MERGE)' && b.tone === 'success'))

  // 3. Verify pane renders HUMAN_REVIEW_REQUIRED with reasons and snake_case fields
  const verifyHuman = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-auto-human', projectName: 'demo' } },
  })
  assert.equal(verifyHuman.badges[0].text, 'PASS')
  assert.ok(verifyHuman.badges.some((b) => b.text === 'Human Review Required' && b.tone === 'warning'))
  assert.ok(verifyHuman.body.includes('touches sensitive path .github/workflows/ci.yml'))
  assert.ok(verifyHuman.body.includes('diff size 460 exceeds max_diff_lines 400'))
  assert.ok(verifyHuman.body.includes('removed_guard=1'))

  // 4. Corrupt auto-merge.json degrades gracefully without breaking main verify probes
  const verifyCorrupt = await harness.hook('view.data', {
    view: 'verify',
    params: {},
    locale: 'en',
    context: { session: { id: 'sess-auto-corrupt', projectName: 'demo' } },
  })
  assert.equal(verifyCorrupt.badges[0].text, 'PASS')
  assert.ok(verifyCorrupt.badges.some((b) => b.text === 'Auto-Merge JSON error' && b.tone === 'warning'))
  assert.ok(verifyCorrupt.body.includes('**PASS** `unit`'))
  assert.ok(verifyCorrupt.body.includes('Could not parse `.riff/evidence/auto-merge.json`'))

  // 5. Missing/non-zero policy status command degrades cleanly in Health page
  const noPolicyHarness = createSandboxHarness({
    processRun: ({ args }) => {
      if (args?.[0] === '--version') {
        return { exitCode: 0, stdout: 'riff 0.7.0\n', stderr: '', timedOut: false }
      }
      if (args?.[0] === 'doctor') {
        return { exitCode: 0, stdout: 'riff 0.7.0 (/root/.riff)\n', stderr: '', timedOut: false }
      }
      return { exitCode: 2, stdout: '', stderr: 'unknown subcommand policy', timedOut: false }
    },
  })
  const fallbackHealth = await noPolicyHarness.hook('view.data', {
    view: 'health',
    params: {},
    locale: 'en',
  })
  assert.equal(fallbackHealth.title, 'riff 0.7.0')
  assert.equal(fallbackHealth.badges[0].tone, 'success')
  assert.ok(!fallbackHealth.body.includes('Async Approval & Lease Status'))
})
