// @ts-check
/// <reference types="@kettuai/plugin-api" />

// Riff Engineering Suite — Kettu sandbox script.
// Runs with zero Node.js, DOM, import, or eval dependencies.
// Registers all listeners synchronously at top level so 0.5s hooks answer immediately.

const PROTECTED_BRANCHES = new Set(['main', 'master'])
const FORCE_PUSH_LONG_FLAGS = new Set([
  '--force',
  '--force-with-lease',
  '--force-if-includes',
  '--mirror',
])
const GIT_GLOBAL_OPTS_WITH_VALUE = new Set([
  '-C',
  '-c',
  '--git-dir',
  '--work-tree',
  '--namespace',
  '--super-prefix',
  '--config-env',
  '--exec-path',
])
const PUSH_LONG_OPTS_WITH_VALUE = new Set([
  '--repo',
  '--receive-pack',
  '--exec',
  '--push-option',
])
const COMMIT_LONG_OPTS_WITH_VALUE = new Set([
  '--message',
  '--file',
  '--reuse-message',
  '--reedit-message',
  '--fixup',
  '--squash',
  '--author',
  '--date',
  '--cleanup',
  '--template',
  '--pathspec-from-file',
])
const SUDO_OPTS_WITH_VALUE = new Set([
  '-C',
  '-D',
  '-g',
  '-h',
  '-p',
  '-R',
  '-r',
  '-T',
  '-t',
  '-U',
  '-u',
  '--user',
  '--group',
  '--chdir',
  '--chroot',
  '--host',
  '--prompt',
  '--role',
  '--type',
  '--other-user',
  '--command-timeout',
  '--close-from',
])
const ENV_OPTS_WITH_VALUE = new Set([
  '-u',
  '-C',
  '-P',
  '-S',
  '--unset',
  '--chdir',
  '--alt-path',
  '--split-string',
])
const SHELL_NAMES = new Set(['sh', 'bash', 'zsh', 'dash', 'ksh', 'ash'])
const SHELL_CLAUSE_KEYWORDS = new Set([
  'if',
  'then',
  'elif',
  'else',
  'fi',
  'while',
  'until',
  'do',
  'done',
  '{',
  '}',
  '!',
  'coproc',
])
const MAX_RECEIPT_BYTES = 2 * 1024 * 1024
const READ_CHUNK_BYTES = 262144
const MAX_REVIEW_ROUNDS = 2
const DEFAULT_SWARM_STALL_MS = 300000
const SWARM_ACTIVE_STATES = new Set(['working', 'running', 'busy', 'active'])
const SWARM_KILLED_STATES = new Set(['killed', 'dead', 'removed', 'exited'])
const SWARM_DONE_STATES = new Set(['done', 'completed', 'finished', 'closed'])
const SWARM_LEADING_DONE_RE = /^\s*(?:@[A-Za-z0-9][A-Za-z0-9_-]*[:,]?\s*)*\[done\](?:$|\s|[.,:;!?)])/i
const SWARM_MENTION_RE = /(?:^|[^A-Za-z0-9._%+-])@([A-Za-z0-9][A-Za-z0-9_-]{0,63})(?![A-Za-z0-9_-]|\/)/g
const HANDOFF_PRIVATE_KEY_RE =
  /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g
const HANDOFF_URL_CREDS_RE = /\b([a-z][a-z0-9+.-]*:\/\/)([^/\s:@]+):([^/\s@]+)@/gi
const HANDOFF_SENSITIVE_QUERY_RE =
  /([?&](?:token|access_token|refresh_token|api_key|apikey|secret|password|passwd|auth|key|sig|signature|session|cookie)=)([^&#\s]+)/gi
const HANDOFF_AUTH_SCHEME_RE = /(\b(?:Bearer|Basic)\s+)([A-Za-z0-9._~+/=-]{8,})/gi
const HANDOFF_ENV_SECRET_RE =
  /(\b(?:[A-Z][A-Z0-9_]*_)?(?:API_KEY|SECRET|TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|ACCESS_KEY|CLIENT_SECRET|AUTH_HEADER|DATABASE_URL|DSN)\s*[:=]\s*)(?:"([^"\r\n]*)"|'([^'\r\n]*)'|([^\s,;]+))/g
const HANDOFF_KV_SECRET_RE =
  /(\b(?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|client[_-]?secret|private[_-]?key|secret[_-]?key|password|passwd|authorization)\s*[:=]\s*)(?:"([^"\r\n]*)"|'([^'\r\n]*)'|([^\s,;]+))/gi
const HANDOFF_TOKEN_PREFIX_RE =
  /\b(?:gh[pousr]_[A-Za-z0-9_]{16,}|github_pat_[A-Za-z0-9_]{16,}|sk-(?:proj-[A-Za-z0-9_-]{8,}|ant-[A-Za-z0-9_-]{8,}|[A-Za-z0-9_-]{12,})|sk_(?:live|test)_[A-Za-z0-9]{12,}|rk_(?:live|test)_[A-Za-z0-9]{12,}|xox[baprs]-[A-Za-z0-9-]{10,}|A(?:KIA|SIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{16,}|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})\b/g

/**
 * Pick localized text based on the caller's locale.
 * @param {string | undefined} locale
 * @param {string} zh
 * @param {string} en
 */
function t(locale, zh, en) {
  return typeof locale === 'string' && locale.toLowerCase().startsWith('zh') ? zh : en
}

/**
 * Normalize a ref or branch name (`refs/heads/main` -> `main`), returning null for non-branch refs.
 * @param {string | null | undefined} ref
 * @returns {string | null}
 */
function normalizeRefToBranch(ref) {
  if (!ref || typeof ref !== 'string') return null
  const trimmed = ref.trim()
  if (!trimmed || trimmed === 'HEAD' || trimmed === '@') return null
  if (trimmed.startsWith('refs/tags/') || trimmed.startsWith('refs/remotes/') || trimmed.startsWith('refs/notes/')) {
    return null
  }
  if (trimmed.startsWith('refs/heads/')) return trimmed.slice('refs/heads/'.length)
  if (trimmed.startsWith('refs/')) return trimmed
  return trimmed
}

/**
 * Skip zero or more backslash-newline (`\<LF>` / `\<CRLF>`) line continuations starting at `idx`.
 *
 * @param {string} src
 * @param {number} idx
 * @returns {number}
 */
function skipLineCont(src, idx) {
  let k = idx
  while (k < src.length && src[k] === '\\') {
    if (src[k + 1] === '\n') {
      k += 2
    } else if (src[k + 1] === '\r' && src[k + 2] === '\n') {
      k += 3
    } else {
      break
    }
  }
  return k
}

/**
 * Recursively tokenize a shell command segment up to `stopChar` (`null`, `')'`, or `` '`' ``),
 * stripping comments, IO redirections, and heredoc bodies while extracting nested `$(...)`,
 * `` `...` ``, and `(...)` subshells in execution order.
 *
 * @param {string} src
 * @param {number} startIdx
 * @param {null | ')' | '`'} stopChar
 * @returns {{ commands: string[][], nextIdx: number, pendingHeredocs: { delimiter: string, stripTabs: boolean, isQuoted: boolean }[] }}
 */
function parseShellSegment(src, startIdx, stopChar) {
  /** @type {string[][]} */
  const commands = []
  /** @type {string[]} */
  let current = []
  let token = ''
  let inToken = false
  /** @type {null | "'" | "$'" | '"'} */
  let quote = null
  /** @type {{ delimiter: string, stripTabs: boolean, isQuoted: boolean }[]} */
  const pendingHeredocs = []

  const flushToken = () => {
    if (inToken) {
      current.push(token)
      token = ''
      inToken = false
    }
  }
  const flushCommand = () => {
    flushToken()
    if (current.length > 0) {
      commands.push(current)
      current = []
    }
  }

  /**
   * Scan an unquoted heredoc body for unescaped `$(...)` and backtick command substitutions.
   * Per POSIX 2.7.4, single and double quotes do not suppress expansion in unquoted heredocs;
   * only `\`, `\$`, `` \` ``, and `\<newline>` are special.
   *
   * @param {string} rawBody
   */
  const scanUnquotedHeredocBody = (rawBody) => {
    let body = ''
    for (let k = 0; k < rawBody.length; k += 1) {
      if (rawBody[k] === '\\') {
        if (rawBody[k + 1] === '\n') {
          k += 1
          continue
        }
        if (rawBody[k + 1] === '\r' && rawBody[k + 2] === '\n') {
          k += 2
          continue
        }
        if (k + 1 < rawBody.length) {
          body += rawBody[k] + rawBody[k + 1]
          k += 1
          continue
        }
      }
      body += rawBody[k]
    }

    let j = 0
    while (j < body.length) {
      const c = body[j]
      if (c === '\\' && j + 1 < body.length) {
        const next = body[j + 1]
        if (next === '\\' || next === '$' || next === '`') {
          j += 2
          continue
        }
        j += 1
        continue
      }
      if (c === '$' && body[j + 1] === '(') {
        const sub = parseShellSegment(body, j + 2, ')')
        for (const cmd of sub.commands) commands.push(cmd)
        j = sub.nextIdx
        continue
      }
      if (c === '`') {
        const sub = parseShellSegment(body, j + 1, '`')
        for (const cmd of sub.commands) commands.push(cmd)
        j = sub.nextIdx
        continue
      }
      j += 1
    }
  }

  /**
   * Parse the delimiter word following `<<` or `<<-`. Any quoting or backslash-escaping
   * (excluding `\<newline>` line continuations) marks the heredoc as quoted (`isQuoted: true`).
   *
   * @param {number} idx
   * @param {boolean} stripTabs
   * @returns {{ delimiter: string, stripTabs: boolean, isQuoted: boolean, hasDelimiter: boolean, nextIdx: number }}
   */
  const parseHeredocDelimiter = (idx, stripTabs) => {
    let j = idx
    while (j < src.length) {
      const nextJ = skipLineCont(src, j)
      if (nextJ !== j) {
        j = nextJ
        continue
      }
      if (src[j] === ' ' || src[j] === '\t') {
        j += 1
        continue
      }
      break
    }

    let delimiter = ''
    let isQuoted = false
    let hasDelimiter = false
    /** @type {null | "'" | "$'" | '"'} */
    let dq = null

    while (j < src.length) {
      const c = src[j]
      if (dq === "'") {
        if (c === "'") {
          dq = null
        } else {
          delimiter += c
        }
        j += 1
        continue
      }
      if (dq === "$'") {
        if (c === '\\' && j + 1 < src.length) {
          const esc = src[j + 1]
          if (esc === 'n') delimiter += '\n'
          else if (esc === 't') delimiter += '\t'
          else if (esc === 'r') delimiter += '\r'
          else delimiter += esc
          j += 2
          continue
        }
        if (c === "'") {
          dq = null
        } else {
          delimiter += c
        }
        j += 1
        continue
      }
      if (dq === '"') {
        if (c === '\\' && j + 1 < src.length) {
          const next = src[j + 1]
          if (next === '\n') {
            j += 2
            continue
          }
          if (next === '\r' && src[j + 2] === '\n') {
            j += 3
            continue
          }
          if (next === '"' || next === '\\' || next === '$' || next === '`') {
            delimiter += next
          } else {
            delimiter += c + next
          }
          j += 2
          continue
        }
        if (c === '"') {
          dq = null
          j += 1
          continue
        }
        delimiter += c
        j += 1
        continue
      }

      if (stopChar !== null && c === stopChar) break
      if (
        c === ' ' ||
        c === '\t' ||
        c === '\r' ||
        c === '\n' ||
        c === ';' ||
        c === '&' ||
        c === '|' ||
        c === '(' ||
        c === ')' ||
        c === '>' ||
        c === '<'
      ) {
        break
      }
      if (c === '\\') {
        const afterCont = skipLineCont(src, j)
        if (afterCont !== j) {
          j = afterCont
          continue
        }
        if (j + 1 < src.length) {
          isQuoted = true
          hasDelimiter = true
          delimiter += src[j + 1]
          j += 2
          continue
        }
      }
      if (c === '$') {
        const afterDollar = skipLineCont(src, j + 1)
        if (src[afterDollar] === "'") {
          isQuoted = true
          hasDelimiter = true
          dq = "$'"
          j = afterDollar + 1
          continue
        }
        if (src[afterDollar] === '"') {
          isQuoted = true
          hasDelimiter = true
          dq = '"'
          j = afterDollar + 1
          continue
        }
      }
      if (c === "'" || c === '"') {
        isQuoted = true
        hasDelimiter = true
        dq = c
        j += 1
        continue
      }
      hasDelimiter = true
      delimiter += c
      j += 1
    }

    return { delimiter, stripTabs, isQuoted, hasDelimiter, nextIdx: j }
  }

  /**
   * Consume all queued heredoc bodies starting immediately after an unquoted newline.
   *
   * @param {number} startPos
   * @returns {number}
   */
  const consumePendingHeredocs = (startPos) => {
    let pos = startPos
    const queue = pendingHeredocs.splice(0, pendingHeredocs.length)
    for (const hd of queue) {
      let body = ''
      while (pos < src.length) {
        const nlIdx = src.indexOf('\n', pos)
        const lineEnd = nlIdx === -1 ? src.length : nlIdx
        let line = src.slice(pos, lineEnd)
        if (line.endsWith('\r')) line = line.slice(0, -1)
        pos = nlIdx === -1 ? src.length : nlIdx + 1
        const candidate = hd.stripTabs ? line.replace(/^\t+/, '') : line
        if (candidate === hd.delimiter) {
          break
        }
        body += (hd.stripTabs ? candidate : line) + '\n'
      }
      if (!hd.isQuoted && body.length > 0) {
        scanUnquotedHeredocBody(body)
      }
    }
    return pos
  }

  /**
   * Consume one redirection target word starting at `idx`, extracting any embedded
   * command substitutions into `commands` without pushing the target path into `current`.
   * @param {number} idx
   * @returns {number}
   */
  const consumeRedirectionTarget = (idx) => {
    let j = idx
    while (j < src.length) {
      const nextJ = skipLineCont(src, j)
      if (nextJ !== j) {
        j = nextJ
        continue
      }
      if (src[j] === ' ' || src[j] === '\t') {
        j += 1
        continue
      }
      break
    }
    /** @type {null | "'" | "$'" | '"'} */
    let rq = null
    while (j < src.length) {
      const c = src[j]
      if (rq === "'") {
        if (c === "'") rq = null
        j += 1
        continue
      }
      if (rq === "$'") {
        if (c === '\\' && j + 1 < src.length) {
          j += 2
          continue
        }
        if (c === "'") rq = null
        j += 1
        continue
      }
      if (rq === '"') {
        if (c === '\\' && j + 1 < src.length) {
          if (src[j + 1] === '\r' && src[j + 2] === '\n') {
            j += 3
            continue
          }
          j += 2
          continue
        }
        if (c === '"') {
          rq = null
          j += 1
          continue
        }
        if (c === '$') {
          const afterDollar = skipLineCont(src, j + 1)
          if (src[afterDollar] === '(') {
            const sub = parseShellSegment(src, afterDollar + 1, ')')
            for (const cmd of sub.commands) commands.push(cmd)
            j = sub.nextIdx
            continue
          }
        }
        if (c === '`') {
          const sub = parseShellSegment(src, j + 1, '`')
          for (const cmd of sub.commands) commands.push(cmd)
          j = sub.nextIdx
          continue
        }
        j += 1
        continue
      }

      if (stopChar !== null && c === stopChar) break
      if (
        c === ' ' ||
        c === '\t' ||
        c === '\r' ||
        c === '\n' ||
        c === ';' ||
        c === '&' ||
        c === '|' ||
        c === '(' ||
        c === ')' ||
        c === '>' ||
        c === '<'
      ) {
        break
      }
      if (c === '\\') {
        const afterCont = skipLineCont(src, j)
        if (afterCont !== j) {
          j = afterCont
          continue
        }
        if (j + 1 < src.length) {
          j += 2
          continue
        }
      }
      if (c === '$') {
        const afterDollar = skipLineCont(src, j + 1)
        if (src[afterDollar] === "'") {
          rq = "$'"
          j = afterDollar + 1
          continue
        }
        if (src[afterDollar] === '"') {
          rq = '"'
          j = afterDollar + 1
          continue
        }
        if (src[afterDollar] === '(') {
          const sub = parseShellSegment(src, afterDollar + 1, ')')
          for (const cmd of sub.commands) commands.push(cmd)
          j = sub.nextIdx
          continue
        }
      }
      if (c === "'" || c === '"') {
        rq = c
        j += 1
        continue
      }
      if (c === '`') {
        const sub = parseShellSegment(src, j + 1, '`')
        for (const cmd of sub.commands) commands.push(cmd)
        j = sub.nextIdx
        continue
      }
      j += 1
    }
    return j
  }

  let i = startIdx
  while (i < src.length) {
    const ch = src[i]

    if (quote === "'") {
      if (ch === "'") {
        quote = null
      } else {
        token += ch
      }
      i += 1
      continue
    }

    if (quote === "$'") {
      if (ch === '\\' && i + 1 < src.length) {
        const esc = src[i + 1]
        if (esc === 'n') token += '\n'
        else if (esc === 't') token += '\t'
        else if (esc === 'r') token += '\r'
        else token += esc
        i += 2
        continue
      }
      if (ch === "'") {
        quote = null
      } else {
        token += ch
      }
      i += 1
      continue
    }

    if (quote === '"') {
      if (stopChar === '`' && ch === '\\' && src[i + 1] === '`') {
        token += '`'
        i += 2
        continue
      }
      if (ch === '\\' && i + 1 < src.length) {
        const next = src[i + 1]
        if (next === '\n') {
          i += 2
          continue
        }
        if (next === '\r' && src[i + 2] === '\n') {
          i += 3
          continue
        }
        if (next === '"' || next === '\\' || next === '$' || next === '`') {
          token += next
        } else {
          token += ch + next
        }
        i += 2
        continue
      }
      if (ch === '"') {
        quote = null
        i += 1
        continue
      }
      if (ch === '$') {
        const afterDollar = skipLineCont(src, i + 1)
        if (src[afterDollar] === '(') {
          const sub = parseShellSegment(src, afterDollar + 1, ')')
          for (const cmd of sub.commands) commands.push(cmd)
          token += '__SUB__'
          i = sub.nextIdx
          continue
        }
      }
      if (ch === '`') {
        const sub = parseShellSegment(src, i + 1, '`')
        for (const cmd of sub.commands) commands.push(cmd)
        token += '__SUB__'
        i = sub.nextIdx
        continue
      }
      token += ch
      i += 1
      continue
    }

    // Unquoted context
    if (stopChar !== null && ch === stopChar) {
      flushCommand()
      return { commands, nextIdx: i + 1, pendingHeredocs }
    }

    if (!inToken && ch === '#') {
      while (i < src.length && src[i] !== '\n') i += 1
      continue
    }

    if (ch === '\\' && i + 1 < src.length) {
      if (src[i + 1] === '\n') {
        i += 2
        continue
      }
      if (src[i + 1] === '\r' && src[i + 2] === '\n') {
        i += 3
        continue
      }
      if (stopChar === '`' && (src[i + 1] === '`' || src[i + 1] === '$' || src[i + 1] === '\\')) {
        i += 1
        continue
      }
      inToken = true
      token += src[i + 1]
      i += 2
      continue
    }

    if (ch === '$') {
      const afterDollar = skipLineCont(src, i + 1)
      if (src[afterDollar] === "'") {
        inToken = true
        quote = "$'"
        i = afterDollar + 1
        continue
      }
      if (src[afterDollar] === '"') {
        inToken = true
        quote = '"'
        i = afterDollar + 1
        continue
      }
      if (src[afterDollar] === '(') {
        inToken = true
        const sub = parseShellSegment(src, afterDollar + 1, ')')
        for (const cmd of sub.commands) commands.push(cmd)
        token += '__SUB__'
        i = sub.nextIdx
        continue
      }
    }
    if (ch === "'" || ch === '"') {
      inToken = true
      quote = ch
      i += 1
      continue
    }

    if (ch === ' ' || ch === '\t' || ch === '\r') {
      flushToken()
      i += 1
      continue
    }

    if (ch === '\n') {
      flushCommand()
      i += 1
      if (pendingHeredocs.length > 0) {
        i = consumePendingHeredocs(i)
      }
      continue
    }

    if (ch === ';') {
      flushCommand()
      i += 1
      continue
    }

    if (ch === '`') {
      inToken = true
      const sub = parseShellSegment(src, i + 1, '`')
      for (const cmd of sub.commands) commands.push(cmd)
      token += '__SUB__'
      i = sub.nextIdx
      continue
    }

    if (ch === '(') {
      flushCommand()
      const sub = parseShellSegment(src, i + 1, ')')
      for (const cmd of sub.commands) commands.push(cmd)
      for (const hd of sub.pendingHeredocs) pendingHeredocs.push(hd)
      i = sub.nextIdx
      continue
    }
    if (ch === ')') {
      flushCommand()
      i += 1
      continue
    }
    if (!inToken && (ch === '{' || ch === '}')) {
      const nxt = src[i + 1]
      if (nxt === undefined || nxt === ' ' || nxt === '\t' || nxt === '\r' || nxt === '\n' || nxt === ';' || nxt === '&' || nxt === '|' || nxt === ')') {
        flushCommand()
        i += 1
        continue
      }
    }

    // IO redirections: `&>` / `&>>` (stdout+stderr), `[fd]<<` / `[fd]<<-` heredocs, `[fd]<<<` here-strings, `[fd]>...` / `[fd]<...`
    if (ch === '&') {
      const afterAmp = skipLineCont(src, i + 1)
      if (src[afterAmp] === '>') {
        flushToken()
        const afterGt = skipLineCont(src, afterAmp + 1)
        const targetStart = src[afterGt] === '>' ? afterGt + 1 : afterAmp + 1
        i = consumeRedirectionTarget(targetStart)
        continue
      }
      flushCommand()
      i = src[afterAmp] === '&' ? afterAmp + 1 : i + 1
      continue
    }
    if (ch === '>' || ch === '<') {
      if (inToken && /^\d+$/.test(token)) {
        token = ''
        inToken = false
      } else {
        flushToken()
      }
      const afterOp = skipLineCont(src, i + 1)
      const next = src[afterOp]
      if (ch === '<' && next === '<') {
        const afterSecond = skipLineCont(src, afterOp + 1)
        if (src[afterSecond] === '<') {
          i = consumeRedirectionTarget(afterSecond + 1)
          continue
        }
        const stripTabs = src[afterSecond] === '-'
        const delimStart = stripTabs ? afterSecond + 1 : afterOp + 1
        const hd = parseHeredocDelimiter(delimStart, stripTabs)
        if (hd.hasDelimiter) {
          pendingHeredocs.push({
            delimiter: hd.delimiter,
            stripTabs: hd.stripTabs,
            isQuoted: hd.isQuoted,
          })
        }
        i = hd.nextIdx
        continue
      }
      if (ch === '>' && (next === '>' || next === '&' || next === '|')) {
        i = consumeRedirectionTarget(afterOp + 1)
        continue
      }
      if (ch === '<' && (next === '&' || next === '>')) {
        i = consumeRedirectionTarget(afterOp + 1)
        continue
      }
      i = consumeRedirectionTarget(i + 1)
      continue
    }

    if (ch === '|') {
      const afterPipe = skipLineCont(src, i + 1)
      flushCommand()
      i = src[afterPipe] === '|' || src[afterPipe] === '&' ? afterPipe + 1 : i + 1
      continue
    }

    inToken = true
    token += ch
    i += 1
  }

  flushCommand()
  return { commands, nextIdx: i, pendingHeredocs }
}

/**
 * Tokenize a raw shell command string into ordered argv arrays.
 * @param {string} input
 * @returns {string[][]}
 */
function tokenizeShellCommands(input) {
  return parseShellSegment(input, 0, null).commands
}

/**
 * Return true when a ref expression contains an unresolved shell expansion (`$var`, `${...}`,
 * positional/special `$1`/`$@`, or command substitution `__SUB__`).
 *
 * @param {string | null | undefined} ref
 * @returns {boolean}
 */
function isDynamicRef(ref) {
  if (!ref || typeof ref !== 'string') return false
  if (ref.includes('__SUB__')) return true
  return /\$(?:[A-Za-z_][A-Za-z0-9_]*|\{|[0-9@*#?$!-])/.test(ref)
}

/**
 * Extract the raw destination/target ref expression from a git push refspec (before branch normalization).
 * Returns null for empty input or the bare matching refspec `:`.
 *
 * @param {string} refspec
 * @returns {string | null}
 */
function extractPushTargetRaw(refspec) {
  const cleaned = refspec.startsWith('+') ? refspec.slice(1) : refspec
  if (!cleaned || cleaned === ':') return null
  const colonIdx = cleaned.indexOf(':')
  if (colonIdx < 0) return cleaned
  const src = cleaned.slice(0, colonIdx)
  const dst = cleaned.slice(colonIdx + 1)
  return dst || src || null
}

/**
 * Return true when a wildcard refspec pattern (containing `*`) can match a protected branch
 * (`main`, `master`, `refs/heads/main`, `refs/heads/master`).
 *
 * @param {string | null | undefined} pattern
 * @returns {boolean}
 */
function wildcardMatchesProtectedBranch(pattern) {
  if (!pattern || !pattern.includes('*')) return false
  const escaped = pattern.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*')
  const re = new RegExp(`^${escaped}$`)
  const hasRefsPrefix = pattern.startsWith('refs/')
  for (const branch of PROTECTED_BRANCHES) {
    const fullRef = `refs/heads/${branch}`
    if (re.test(fullRef)) return true
    if (!hasRefsPrefix && re.test(branch)) return true
  }
  return false
}

/**
 * Resolve a git push refspec (`HEAD:main`, `refs/heads/main`, `main`, `HEAD`, `@`, `HEAD:`)
 * to its target remote branch name, using `activeBranch` when the target refers to HEAD.
 *
 * @param {string} refspec
 * @param {string | null} activeBranch
 * @returns {string | null}
 */
function extractPushTargetBranch(refspec, activeBranch) {
  const cleaned = refspec.startsWith('+') ? refspec.slice(1) : refspec
  if (!cleaned || cleaned === ':') return null
  const colonIdx = cleaned.indexOf(':')
  if (colonIdx < 0) {
    if (cleaned === 'HEAD' || cleaned === '@') return activeBranch
    return normalizeRefToBranch(cleaned)
  }
  const src = cleaned.slice(0, colonIdx)
  const dst = cleaned.slice(colonIdx + 1)
  if (!dst) {
    if (!src || src === 'HEAD' || src === '@') return activeBranch
    return normalizeRefToBranch(src)
  }
  if (dst === 'HEAD' || dst === '@') return activeBranch
  return normalizeRefToBranch(dst)
}

/**
 * Update tracked `state.branch` when a command runs `git checkout` or `git switch`.
 * Preserves the tracked branch on file-restore invocations such as `git checkout HEAD -- <pathspec>`.
 *
 * @param {string} sub
 * @param {string[]} rest
 * @param {{ branch: string | null }} state
 */
function updateTrackedBranchFromGit(sub, rest, state) {
  if (sub === 'switch') {
    for (let i = 0; i < rest.length; i += 1) {
      const arg = rest[i]
      if (arg === '--') break
      if (arg === '-d' || arg === '--detach') {
        state.branch = null
        return
      }
      if (arg === '-c' || arg === '-C' || arg === '--create' || arg === '--force-create' || arg === '--orphan') {
        state.branch = normalizeRefToBranch(rest[i + 1])
        return
      }
      if (arg.startsWith('--create=')) {
        state.branch = normalizeRefToBranch(arg.slice('--create='.length))
        return
      }
      if (arg.startsWith('--force-create=')) {
        state.branch = normalizeRefToBranch(arg.slice('--force-create='.length))
        return
      }
      if (arg.startsWith('--orphan=')) {
        state.branch = normalizeRefToBranch(arg.slice('--orphan='.length))
        return
      }
      if ((arg.startsWith('-c') || arg.startsWith('-C')) && arg.length > 2) {
        state.branch = normalizeRefToBranch(arg.slice(2))
        return
      }
      if (arg === '--conflict') {
        i += 1
        continue
      }
      if (arg.startsWith('-')) continue
      if (arg !== '-' && arg !== 'HEAD' && arg !== '@') {
        state.branch = normalizeRefToBranch(arg)
      }
      return
    }
    return
  }

  if (sub === 'checkout') {
    const dashIdx = rest.indexOf('--')
    // `git checkout [<tree-ish>] -- <pathspec>...` restores files without changing HEAD/branch.
    if (dashIdx >= 0 && (dashIdx === 0 || dashIdx < rest.length - 1)) {
      return
    }
    const preDash = dashIdx >= 0 ? rest.slice(0, dashIdx) : rest
    for (let i = 0; i < preDash.length; i += 1) {
      const arg = preDash[i]
      if (
        arg === '-p' ||
        arg === '--patch' ||
        arg === '--ours' ||
        arg === '--theirs' ||
        arg === '--pathspec-from-file' ||
        arg.startsWith('--pathspec-from-file=')
      ) {
        return
      }
    }
    for (let i = 0; i < preDash.length; i += 1) {
      const arg = preDash[i]
      if (arg === '--detach') {
        state.branch = null
        return
      }
      if (arg === '-b' || arg === '-B' || arg === '--orphan') {
        state.branch = normalizeRefToBranch(preDash[i + 1])
        return
      }
      if (arg.startsWith('--orphan=')) {
        state.branch = normalizeRefToBranch(arg.slice('--orphan='.length))
        return
      }
      if ((arg.startsWith('-b') || arg.startsWith('-B')) && arg.length > 2) {
        state.branch = normalizeRefToBranch(arg.slice(2))
        return
      }
      if (arg === '--conflict' || arg === '-U' || arg === '--unified' || arg === '--inter-hunk-context') {
        i += 1
        continue
      }
      if (arg.startsWith('-')) continue
      // `git checkout HEAD` (without `--detach`) keeps the current branch intact.
      if (arg !== '-' && arg !== 'HEAD' && arg !== '@') {
        state.branch = normalizeRefToBranch(arg)
      }
      return
    }
  }
}

/**
 * Return the basename of a command binary (`'/usr/bin/git'` -> `'git'`).
 * @param {string} bin
 * @returns {string}
 */
function baseCommandName(bin) {
  const slash = bin.lastIndexOf('/')
  return slash >= 0 ? bin.slice(slash + 1) : bin
}

/**
 * Inspect one parsed argv command (unwrapping env/sudo/shell wrappers and tracking active branch).
 *
 * @param {string[]} argv
 * @param {{ branch: string | null }} state
 * @param {number} depth
 * @returns {string | null}
 */
function checkSingleArgv(argv, state, depth) {
  if (depth > 6) return null
  let idx = 0

  // Peel leading `VAR=val` assignments and command wrappers (`env`, `command`, `sudo`, `nohup`, `nice`, `stdbuf`, `timeout`).
  while (idx < argv.length) {
    const head = argv[idx]
    if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(head)) {
      idx += 1
      continue
    }
    const base = baseCommandName(head)
    if (SHELL_CLAUSE_KEYWORDS.has(head)) {
      idx += 1
      continue
    }
    if (base === 'builtin') {
      idx += 1
      if (argv[idx] === '--') idx += 1
      continue
    }
    if (base === 'exec') {
      idx += 1
      while (idx < argv.length && argv[idx].startsWith('-')) {
        const opt = argv[idx]
        if (opt === '--') {
          idx += 1
          break
        }
        if (opt === '-a') {
          idx += 2
          continue
        }
        idx += 1
      }
      continue
    }
    if (base === 'command') {
      idx += 1
      while (idx < argv.length && argv[idx].startsWith('-')) {
        const opt = argv[idx]
        idx += 1
        if (opt === '--') break
        // `command -v git` / `command -V git` only queries PATH and never executes git.
        if (/^-[A-Za-z]*[vV]/.test(opt)) return null
      }
      continue
    }
    if (base === 'env') {
      idx += 1
      while (idx < argv.length) {
        const opt = argv[idx]
        if (opt === '--') {
          idx += 1
          break
        }
        if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(opt)) {
          idx += 1
          continue
        }
        if (!opt.startsWith('-')) break
        const eq = opt.indexOf('=')
        const optName = eq >= 0 ? opt.slice(0, eq) : opt
        if (optName === '-S' || optName === '--split-string') {
          const splitCmd = eq >= 0 ? opt.slice(eq + 1) : argv[idx + 1]
          if (splitCmd) {
            const inner = inspectShellWithState(splitCmd, state, depth + 1)
            if (inner) return inner
          }
          idx += eq >= 0 ? 1 : 2
          continue
        }
        if (opt.startsWith('-S') && opt.length > 2) {
          const inner = inspectShellWithState(opt.slice(2), state, depth + 1)
          if (inner) return inner
          idx += 1
          continue
        }
        if (eq < 0 && ENV_OPTS_WITH_VALUE.has(optName)) {
          idx += 2
          continue
        }
        idx += 1
      }
      continue
    }
    if (base === 'sudo') {
      idx += 1
      while (idx < argv.length && argv[idx].startsWith('-')) {
        const opt = argv[idx]
        if (opt === '--') {
          idx += 1
          break
        }
        const eq = opt.indexOf('=')
        const optName = eq >= 0 ? opt.slice(0, eq) : opt
        if (eq < 0 && SUDO_OPTS_WITH_VALUE.has(optName)) {
          idx += 2
          continue
        }
        idx += 1
      }
      continue
    }
    if (base === 'nohup' || base === 'time') {
      idx += 1
      continue
    }
    if (base === 'nice') {
      idx += 1
      while (idx < argv.length && argv[idx].startsWith('-')) {
        const opt = argv[idx]
        if (opt === '--') {
          idx += 1
          break
        }
        if (opt === '-n' || opt === '--adjustment') {
          idx += 2
          continue
        }
        idx += 1
      }
      continue
    }
    if (base === 'stdbuf') {
      idx += 1
      while (idx < argv.length && argv[idx].startsWith('-')) {
        const opt = argv[idx]
        if (opt === '--') {
          idx += 1
          break
        }
        if (opt === '-i' || opt === '-o' || opt === '-e' || opt === '--input' || opt === '--output' || opt === '--error') {
          idx += 2
          continue
        }
        idx += 1
      }
      continue
    }
    if (base === 'timeout') {
      idx += 1
      while (idx < argv.length && argv[idx].startsWith('-')) {
        const opt = argv[idx]
        if (opt === '--') {
          idx += 1
          break
        }
        if (opt === '-k' || opt === '-s' || opt === '--kill-after' || opt === '--signal') {
          idx += 2
          continue
        }
        idx += 1
      }
      if (idx < argv.length) idx += 1 // skip duration argument
      continue
    }
    break
  }

  if (idx >= argv.length) return null
  const bin = argv[idx]
  const base = baseCommandName(bin)

  // Recurse into `eval ...` and `sh`/`bash`/`zsh` `-c <script>`.
  if (base === 'eval') {
    const script = argv.slice(idx + 1).join(' ')
    return inspectShellWithState(script, state, depth + 1)
  }
  if (SHELL_NAMES.has(base)) {
    let j = idx + 1
    let hasCommandFlag = false
    while (j < argv.length) {
      const opt = argv[j]
      if (opt === '--') {
        j += 1
        break
      }
      if (opt === '--command') {
        hasCommandFlag = true
        j += 1
        break
      }
      if (opt.startsWith('--command=')) {
        return inspectShellWithState(opt.slice('--command='.length), state, depth + 1)
      }
      if (opt === '-o' || opt === '+o') {
        j += 2
        continue
      }
      if ((opt.startsWith('-') || opt.startsWith('+')) && !opt.startsWith('--') && opt.length > 1) {
        if (opt.slice(1).includes('c')) {
          hasCommandFlag = true
          j += 1
          break
        }
        j += 1
        continue
      }
      if (opt.startsWith('--')) {
        j += 1
        continue
      }
      break
    }
    if (hasCommandFlag && j < argv.length) {
      return inspectShellWithState(argv[j], state, depth + 1)
    }
    return null
  }

  if (base !== 'git') return null
  idx += 1

  /** @type {string[]} */
  const configuredPushSpecs = []
  let configuredPushDefaultMirror = false
  let configuredPushDefaultMatching = false
  /** @type {Map<string, boolean>} */
  const configuredRemoteMirrors = new Map()

  // Advance past global `git` flags (`-C dir`, `-c k=v`, `--no-pager`, etc.) to find the subcommand.
  while (idx < argv.length) {
    const arg = argv[idx]
    if (arg === '--') return null
    if (!arg.startsWith('-')) break

    let cfgPair = null
    if (arg === '-c' && idx + 1 < argv.length) {
      cfgPair = argv[idx + 1]
      idx += 2
    } else if (arg.startsWith('-c') && arg.length > 2 && !arg.startsWith('--')) {
      cfgPair = arg.slice(2)
      idx += 1
    } else {
      const eq = arg.indexOf('=')
      const flagName = eq >= 0 ? arg.slice(0, eq) : arg
      if (eq < 0 && GIT_GLOBAL_OPTS_WITH_VALUE.has(flagName)) {
        idx += 2
      } else {
        idx += 1
      }
    }

    if (cfgPair) {
      const eqIdx = cfgPair.indexOf('=')
      const cfgKey = (eqIdx >= 0 ? cfgPair.slice(0, eqIdx) : cfgPair).trim().toLowerCase()
      const cfgVal = eqIdx >= 0 ? cfgPair.slice(eqIdx + 1).trim() : null
      if (cfgKey.startsWith('remote.') && cfgKey.endsWith('.push') && cfgKey.length > 'remote..push'.length && cfgVal) {
        configuredPushSpecs.push(cfgVal)
      } else if (cfgKey.startsWith('remote.') && cfgKey.endsWith('.mirror') && cfgKey.length > 'remote..mirror'.length) {
        const remoteName = cfgKey.slice('remote.'.length, -'.mirror'.length)
        const lowerVal = cfgVal === null ? 'true' : cfgVal.toLowerCase()
        const isTruthy =
          lowerVal === 'true' ||
          lowerVal === 'yes' ||
          lowerVal === 'on' ||
          (/^[+-]?\d+$/.test(lowerVal) && Number(lowerVal) !== 0)
        configuredRemoteMirrors.set(remoteName, isTruthy)
      } else if (cfgKey === 'push.default' && cfgVal !== null) {
        const lowerVal = cfgVal.toLowerCase()
        configuredPushDefaultMirror = lowerVal === 'mirror'
        configuredPushDefaultMatching = lowerVal === 'matching'
      }
    }
  }

  if (idx >= argv.length) return null
  const sub = argv[idx]
  const rest = argv.slice(idx + 1)

  if (sub === 'checkout' || sub === 'switch') {
    updateTrackedBranchFromGit(sub, rest, state)
    return null
  }

  if (sub === 'commit' || sub === 'merge' || sub === 'cherry-pick' || sub === 'am' || sub === 'rebase') {
    for (let i = 0; i < rest.length; i += 1) {
      const arg = rest[i]
      if (arg === '--') break
      if (arg === '--no-verify') {
        return `Riff safety guard: '${ bin } ${ sub } --no-verify' is blocked (never bypass verification hooks).`
      }
      if (sub === 'commit') {
        if (arg.startsWith('--')) {
          const eq = arg.indexOf('=')
          const flagName = eq >= 0 ? arg.slice(0, eq) : arg
          if (eq < 0 && COMMIT_LONG_OPTS_WITH_VALUE.has(flagName)) i += 1
          continue
        }
        if (arg.startsWith('-') && arg.length >= 2) {
          for (let k = 1; k < arg.length; k += 1) {
            const ch = arg[k]
            if (ch === 'n') {
              return `Riff safety guard: '${ bin } commit ${ arg }' is blocked (never bypass verification hooks with -n/--no-verify).`
            }
            if (ch === 'm' || ch === 'c' || ch === 'C' || ch === 'F' || ch === 't') {
              if (k === arg.length - 1) i += 1
              break
            }
          }
        }
      }
    }
    return null
  }

  if (sub !== 'push') return null

  if (configuredPushDefaultMirror) {
    return "Riff safety guard: 'git -c push.default=mirror push' is blocked."
  }
  for (const [remoteName, enabled] of configuredRemoteMirrors.entries()) {
    if (enabled) {
      return `Riff safety guard: 'git -c remote.${ remoteName }.mirror=true push' is blocked.`
    }
  }

  /** @type {string[]} */
  const positionals = []
  let afterDoubleDash = false
  let hasDeleteFlag = false

  for (let i = 0; i < rest.length; i += 1) {
    const arg = rest[i]
    if (!afterDoubleDash && arg === '--') {
      afterDoubleDash = true
      continue
    }
    if (!afterDoubleDash && arg.startsWith('--')) {
      const eqPos = arg.indexOf('=')
      const flagName = eqPos >= 0 ? arg.slice(0, eqPos) : arg
      if (FORCE_PUSH_LONG_FLAGS.has(flagName)) {
        return `Riff safety guard: force push ('${ arg }') is blocked.`
      }
      if (flagName === '--no-verify') {
        return "Riff safety guard: 'git push --no-verify' is blocked (never bypass pre-push hooks)."
      }
      if (flagName === '--all' || flagName === '--branches') {
        return `Riff safety guard: 'git push ${ flagName }' is blocked because it may push protected branches main/master; push an explicit feature branch instead.`
      }
      if (flagName === '--delete') {
        hasDeleteFlag = true
      }
      if (eqPos < 0 && PUSH_LONG_OPTS_WITH_VALUE.has(flagName)) {
        i += 1
      }
      continue
    }
    if (!afterDoubleDash && arg.startsWith('-') && arg.length >= 2) {
      for (let k = 1; k < arg.length; k += 1) {
        const ch = arg[k]
        if (ch === 'f') {
          return `Riff safety guard: force push ('${ arg }') is blocked.`
        }
        if (ch === 'd') {
          hasDeleteFlag = true
          continue
        }
        if (ch === 'o') {
          if (k === arg.length - 1) i += 1
          break
        }
      }
      continue
    }
    positionals.push(arg)
  }

  // Positionals of `git push`: `[<repository> [<refspec>...]]`
  const explicitSpecs = positionals.length >= 2 ? positionals.slice(1) : []
  const allSpecs = configuredPushSpecs.concat(explicitSpecs)

  if (allSpecs.length === 0) {
    if (configuredPushDefaultMatching) {
      return "Riff safety guard: 'git -c push.default=matching push' is blocked because it may push protected branches main/master; push an explicit feature branch instead."
    }
    if (isDynamicRef(state.branch)) {
      return `Riff safety guard: push from dynamic/unresolvable branch ('${ state.branch }') is blocked; push an explicit literal feature branch instead.`
    }
    if (state.branch && PROTECTED_BRANCHES.has(state.branch)) {
      return `Riff safety guard: direct push while checked out on protected branch '${ state.branch }' is blocked; switch to and push a feature branch instead.`
    }
    return null
  }

  for (const spec of allSpecs) {
    if (spec.startsWith('+')) {
      return `Riff safety guard: force-push refspec ('${ spec }') is blocked.`
    }
    if (spec === ':') {
      return "Riff safety guard: matching push refspec (':') is blocked because it may push protected branches main/master; push an explicit feature branch instead."
    }
    const colonIdx = spec.indexOf(':')
    const isColonDelete = colonIdx === 0 && spec.length > 1
    const targetRaw = extractPushTargetRaw(spec)
    if (isDynamicRef(targetRaw)) {
      return `Riff safety guard: dynamic push target refspec ('${ spec }') is blocked; push an explicit literal feature branch instead.`
    }
    if (wildcardMatchesProtectedBranch(targetRaw)) {
      return `Riff safety guard: wildcard push refspec ('${ spec }') may target protected branches main/master and is blocked; push an explicit feature branch instead.`
    }
    const branch = extractPushTargetBranch(spec, state.branch)
    if (isDynamicRef(branch)) {
      return `Riff safety guard: dynamic push target ('${ spec }' -> '${ branch }') is blocked; push an explicit literal feature branch instead.`
    }
    if (branch && PROTECTED_BRANCHES.has(branch)) {
      return hasDeleteFlag || isColonDelete
        ? `Riff safety guard: deleting protected branch '${ branch }' is blocked.`
        : `Riff safety guard: direct push to protected branch '${ branch }' is blocked; push a feature branch instead.`
    }
  }

  return null
}

/**
 * Inspect a shell command string while mutating `state.branch` across sequential commands.
 *
 * @param {string} command
 * @param {{ branch: string | null }} state
 * @param {number} depth
 * @returns {string | null}
 */
function inspectShellWithState(command, state, depth) {
  if (!command || typeof command !== 'string' || depth > 6) return null
  const commands = tokenizeShellCommands(command)
  for (const argv of commands) {
    const denial = checkSingleArgv(argv, state, depth)
    if (denial) return denial
  }
  return null
}

/**
 * Check an entire command line for unsafe Git mutations.
 * Exposed on `exports` for direct unit testing.
 *
 * @param {string | null | undefined} command
 * @param {string | null | undefined} [sessionBranch]
 * @returns {string | null}
 */
function inspectGitCommand(command, sessionBranch) {
  if (!command || typeof command !== 'string') return null
  const state = { branch: normalizeRefToBranch(sessionBranch) }
  return inspectShellWithState(command, state, 0)
}

exports.inspectGitCommand = inspectGitCommand

// Cache `protectDefaultBranch` synchronously for the 99.9% allow path, while awaiting
// `protectSettingReady` ONLY when a cold-start invocation hits a denial candidate.
let protectDefaultBranch = true
let protectSettingLoaded = false
const protectSettingReady = kettu
  .call('settings.get', 'protectDefaultBranch')
  .then((val) => {
    if (typeof val === 'boolean') protectDefaultBranch = val
    protectSettingLoaded = true
  })
  .catch(() => {
    protectSettingLoaded = true
  })

kettu.on('settings.changed', ({ key, value }) => {
  if (key === 'protectDefaultBranch' && typeof value === 'boolean') {
    protectDefaultBranch = value
    protectSettingLoaded = true
  }
})

/**
 * Evaluate a tool permission / pre-tool hook within the 0.5s budget.
 * Normal allowed commands return synchronously with zero async IPC.
 *
 * @param {{ request?: { command?: string | null }, session?: { branch?: string | null } }} payload
 */
function evaluateGitGuardHook(payload) {
  if (protectSettingLoaded && !protectDefaultBranch) return
  const reason = inspectGitCommand(payload?.request?.command, payload?.session?.branch)
  if (!reason) return
  if (protectSettingLoaded) {
    return protectDefaultBranch ? { deny: reason } : undefined
  }
  return protectSettingReady.then(() => (protectDefaultBranch ? { deny: reason } : undefined))
}

kettu.on('session.permissionRequested', (payload) => evaluateGitGuardHook(payload))
kettu.on('session.beforeTool', (payload) => evaluateGitGuardHook(payload))

/**
 * Resolve the active session worktree or project target for `files.*`, `git.*`, and `process.run`.
 * Prefers `session` when present so session worktrees show their own `.riff/` state.
 *
 * @param {import('@kettuai/plugin-api').ViewContext | undefined} context
 * @returns {{ place: { session: string } | { project: string }, label: string } | null}
 */
function resolveTargetPlace(context) {
  const sessionId = context?.session?.id
  const projectName = context?.project?.projectName || context?.session?.projectName || null
  if (sessionId) {
    return {
      place: { session: sessionId },
      label: projectName || context?.session?.title || sessionId,
    }
  }
  const projectKey = context?.project?.projectKey
  if (projectKey) {
    return {
      place: { project: projectKey },
      label: projectName || projectKey,
    }
  }
  return null
}

/**
 * Paginate `files.read` up to `maxBytes` so large `latest.json` receipts (> 256 KiB)
 * are read in full instead of failing `JSON.parse` on chunk truncation.
 *
 * @param {{ session: string } | { project: string }} place
 * @param {string} relPath
 * @param {number} [maxBytes]
 * @returns {Promise<{ exists: boolean, text: string | null, truncated: boolean, error: string | null }>}
 */
async function readFilePaginated(place, relPath, maxBytes = MAX_RECEIPT_BYTES) {
  const target = Object.assign({}, place, { path: relPath })
  const stat = await kettu.call('files.stat', target).catch(() => null)
  if (!stat || stat.kind !== 'file') {
    return { exists: false, text: null, truncated: false, error: null }
  }
  if (typeof stat.size === 'number' && stat.size > maxBytes) {
    return {
      exists: true,
      text: null,
      truncated: true,
      error: `file size ${ stat.size } bytes exceeds ${ maxBytes } byte panel limit`,
    }
  }

  let offset = 0
  let out = ''
  let truncated = false
  while (offset < maxBytes) {
    const remaining = maxBytes - offset
    const chunkLen = remaining < READ_CHUNK_BYTES ? remaining : READ_CHUNK_BYTES
    const part = await kettu
      .call('files.read', Object.assign({}, target, { offset, length: chunkLen }))
      .catch((err) => ({ __err: String(err?.message || err) }))
    if (!part || typeof part !== 'object') {
      return { exists: true, text: null, truncated: false, error: 'empty read response' }
    }
    if ('__err' in part) {
      return { exists: true, text: null, truncated: false, error: part.__err }
    }
    if (typeof part.text === 'string') {
      out += part.text
    }
    const nextOffset = typeof part.nextOffset === 'number' ? part.nextOffset : null
    if (nextOffset === null || nextOffset <= offset) {
      break
    }
    offset = nextOffset
    if (offset >= maxBytes) {
      truncated = true
      break
    }
  }

  return { exists: true, text: out, truncated, error: null }
}

/**
 * Classify a `ProbeReceipt` into `'SKIP' | 'BLOCKED' | 'PASS' | 'FAIL'`.
 *
 * @param {Record<string, any> | null | undefined} p
 * @returns {'SKIP' | 'BLOCKED' | 'PASS' | 'FAIL'}
 */
function classifyProbeStatus(p) {
  if (!p || typeof p !== 'object') return 'FAIL'
  if (p.skipped === true) return 'SKIP'
  if (p.blocked === true) return 'BLOCKED'
  if (typeof p.passed === 'boolean') return p.passed ? 'PASS' : 'FAIL'
  const raw = String(p.status || p.verdict || '').toUpperCase()
  if (raw === 'SKIP' || raw === 'SKIPPED') return 'SKIP'
  if (raw === 'BLOCKED') return 'BLOCKED'
  if (raw === 'PASS' || raw === 'PASSED') return 'PASS'
  return 'FAIL'
}

/**
 * Return true when a review finding severity represents a blocking High/Critical severity.
 * @param {unknown} severity
 * @returns {boolean}
 */
function isHighSeverity(severity) {
  if (typeof severity !== 'string') return false
  const norm = severity.trim().toLowerCase()
  return norm === 'high' || norm === 'critical' || norm === 'error'
}

/**
 * Return true when a review finding category or id signals a removed-guard alert.
 * @param {unknown} category
 * @param {unknown} [id]
 * @returns {boolean}
 */
function isRemovedGuardFinding(category, id) {
  const cat = typeof category === 'string' ? category.trim().toLowerCase() : ''
  if (cat.startsWith('removed_') || cat.includes('removed_guard') || cat.includes('removed-guard')) {
    return true
  }
  const fid = typeof id === 'string' ? id.trim().toLowerCase() : ''
  return fid.startsWith('removed_') || fid.includes('removed-guard')
}

/**
 * Parse and summarize `.riff/evidence/review.json` into verdict, round, `roundCapExceeded`,
 * and deduplicated High-severity findings (including removed-guard alerts).
 *
 * @param {Record<string, any>} review
 * @returns {{
 *   verdict: string | null,
 *   round: number | null,
 *   roundCapExceeded: boolean,
 *   riskTier: string | null,
 *   highFindings: { file: string, line: number | null, category: string | null, message: string, removedGuard: boolean }[],
 *   removedGuardCount: number,
 * }}
 */
function summarizeReviewReceipt(review) {
  const rawVerdict = typeof review?.verdict === 'string' ? review.verdict.trim().toUpperCase() : ''
  const verdict = rawVerdict || null

  const rawRisk = review?.riskTier ?? review?.risk_tier
  const riskTier = typeof rawRisk === 'string' && rawRisk.trim() ? rawRisk.trim() : null

  /** @type {any[]} */
  const detFindings = Array.isArray(review?.deterministicFindings)
    ? review.deterministicFindings
    : Array.isArray(review?.deterministic_findings)
      ? review.deterministic_findings
      : []
  /** @type {any[]} */
  const extFindings = Array.isArray(review?.externalFindings)
    ? review.externalFindings
    : Array.isArray(review?.external_findings)
      ? review.external_findings
      : []
  /** @type {any[]} */
  const ledgerFindings = Array.isArray(review?.findings) ? review.findings : []

  /** @type {number | null} */
  let round = null
  const directRound = review?.round ?? review?.reviewRound ?? review?.review_round
  if (typeof directRound === 'number' && Number.isFinite(directRound) && directRound > 0) {
    round = Math.floor(directRound)
  } else {
    let maxLedgerRound = 0
    for (const f of ledgerFindings) {
      if (typeof f?.round === 'number' && Number.isFinite(f.round) && f.round > maxLedgerRound) {
        maxLedgerRound = Math.floor(f.round)
      }
    }
    if (maxLedgerRound > 0) round = maxLedgerRound
  }

  const explicitCapTrue = review?.roundCapExceeded === true || review?.round_cap_exceeded === true
  const explicitCapFalse = review?.roundCapExceeded === false || review?.round_cap_exceeded === false
  const roundCapExceeded =
    explicitCapTrue ||
    (!explicitCapFalse && round !== null && round > MAX_REVIEW_ROUNDS && verdict !== 'PASS')

  /** @type {{ file: string, line: number | null, category: string | null, message: string, removedGuard: boolean }[]} */
  const highFindings = []
  /** @type {Set<string>} */
  const seen = new Set()

  /**
   * @param {string} file
   * @param {number | null} line
   * @param {string | null} category
   * @param {string} message
   * @param {boolean} removedGuard
   */
  const pushFinding = (file, line, category, message, removedGuard) => {
    const cleanFile = file || 'unknown'
    const cleanMsg = String(message || '')
      .replace(/\r?\n/g, ' ')
      .trim()
      .slice(0, 200)
    const dedupKey = `${ cleanFile }|${ line ?? '' }|${ cleanMsg }`
    if (seen.has(dedupKey)) return
    seen.add(dedupKey)
    highFindings.push({
      file: cleanFile,
      line,
      category,
      message: cleanMsg,
      removedGuard,
    })
  }

  for (const f of detFindings.concat(extFindings)) {
    if (!f || typeof f !== 'object') continue
    if (!isHighSeverity(f.severity)) continue
    const file = typeof f.file === 'string' ? f.file : typeof f.path === 'string' ? f.path : ''
    const line = typeof f.line === 'number' && Number.isFinite(f.line) ? f.line : null
    const category = typeof f.category === 'string' && f.category.trim() ? f.category.trim() : null
    const msg = typeof f.message === 'string' ? f.message : typeof f.summary === 'string' ? f.summary : ''
    pushFinding(file, line, category, msg, isRemovedGuardFinding(category))
  }

  for (const f of ledgerFindings) {
    if (!f || typeof f !== 'object') continue
    const status = typeof f.status === 'string' ? f.status.trim().toLowerCase() : 'open'
    if (status && status !== 'open') continue
    if (!isHighSeverity(f.severity)) continue
    const file = typeof f.path === 'string' ? f.path : typeof f.file === 'string' ? f.file : ''
    const line = typeof f.line === 'number' && Number.isFinite(f.line) ? f.line : null
    const category =
      typeof f.category === 'string' && f.category.trim()
        ? f.category.trim()
        : typeof f.id === 'string' && f.id.trim()
          ? f.id.trim()
          : null
    const msg = typeof f.summary === 'string' ? f.summary : typeof f.message === 'string' ? f.message : ''
    pushFinding(file, line, category, msg, isRemovedGuardFinding(f.category, f.id))
  }

  let removedGuardCount = 0
  for (const f of highFindings) {
    if (f.removedGuard) removedGuardCount += 1
  }

  return {
    verdict,
    round,
    roundCapExceeded,
    riskTier,
    highFindings,
    removedGuardCount,
  }
}

exports.summarizeReviewReceipt = summarizeReviewReceipt

/**
 * Scrub obvious secrets, API keys, JWTs, PEM blocks, and credentialed URLs from text
 * while preserving normal git SHAs and `ws-sha256:` verification digests.
 *
 * @param {string} raw
 * @returns {{ text: string, count: number }}
 */
function scrubHandoffText(raw) {
  if (typeof raw !== 'string' || !raw) return { text: '', count: 0 }
  let text = raw
  let count = 0

  text = text.replace(HANDOFF_PRIVATE_KEY_RE, () => {
    count += 1
    return '[REDACTED_PRIVATE_KEY]'
  })
  text = text.replace(HANDOFF_URL_CREDS_RE, (match, scheme, user, pass) => {
    if (user === '[REDACTED]' && pass === '[REDACTED]') return match
    count += 1
    return `${ scheme }[REDACTED]@`
  })
  text = text.replace(HANDOFF_SENSITIVE_QUERY_RE, (match, prefix, val) => {
    if (val === '[REDACTED]') return match
    count += 1
    return `${ prefix }[REDACTED]`
  })
  text = text.replace(HANDOFF_AUTH_SCHEME_RE, (match, prefix, val) => {
    if (val === '[REDACTED]') return match
    count += 1
    return `${ prefix }[REDACTED]`
  })

  /**
   * @param {string} match
   * @param {string} prefix
   * @param {string | undefined} q1
   * @param {string | undefined} q2
   * @param {string | undefined} unquoted
   */
  const redactAssignedSecret = (match, prefix, q1, q2, unquoted) => {
    const val = q1 !== undefined ? q1 : q2 !== undefined ? q2 : unquoted || ''
    const trimmed = val.trim()
    if (
      !trimmed ||
      trimmed === '[REDACTED]' ||
      trimmed === '[REDACTED_PRIVATE_KEY]' ||
      /^(?:Bearer|Basic)(?:\s+\[REDACTED\])?$/i.test(trimmed)
    ) {
      return match
    }
    count += 1
    return `${ prefix }[REDACTED]`
  }

  text = text.replace(HANDOFF_ENV_SECRET_RE, redactAssignedSecret)
  text = text.replace(HANDOFF_KV_SECRET_RE, redactAssignedSecret)
  text = text.replace(HANDOFF_TOKEN_PREFIX_RE, () => {
    count += 1
    return '[REDACTED]'
  })

  return { text, count }
}

/**
 * Sanitize and redact a single-line handoff metadata field.
 *
 * @param {unknown} value
 * @param {number} maxLen
 * @returns {{ text: string, count: number }}
 */
function sanitizeHandoffField(value, maxLen) {
  if (value === null || value === undefined) return { text: '', count: 0 }
  let raw = ''
  if (typeof value === 'string') {
    raw = value
  } else if (typeof value === 'number' || typeof value === 'boolean') {
    raw = String(value)
  } else if (Array.isArray(value)) {
    raw = value
      .map((item) => (item === null || item === undefined ? '' : String(item).trim()))
      .filter(Boolean)
      .join('; ')
  } else if (typeof value === 'object') {
    try {
      raw = JSON.stringify(value)
    } catch {
      raw = String(value)
    }
  }
  const scrubbed = scrubHandoffText(raw)
  const clean = scrubbed.text.replace(/\r?\n/g, ' ').replace(/\s+/g, ' ').trim().slice(0, maxLen)
  return { text: clean, count: scrubbed.count }
}

/**
 * Normalize an array or newline-delimited list of handoff criteria/non-goals with secret scrubbing.
 *
 * @param {unknown} raw
 * @returns {{ items: string[], count: number }}
 */
function sanitizeHandoffList(raw) {
  /** @type {string[]} */
  const rawItems = []
  if (Array.isArray(raw)) {
    for (const item of raw) {
      if (item === null || item === undefined) continue
      rawItems.push(String(item))
    }
  } else if (typeof raw === 'string' && raw.trim()) {
    for (const line of raw.split(/\r?\n/)) {
      rawItems.push(line)
    }
  }

  /** @type {string[]} */
  const items = []
  let count = 0
  for (const item of rawItems) {
    if (items.length >= 20) break
    const scrubbed = scrubHandoffText(item)
    count += scrubbed.count
    const cleaned = scrubbed.text
      .replace(/^\s*[-*•]\s+/, '')
      .replace(/\r?\n/g, ' ')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 300)
    if (cleaned) items.push(cleaned)
  }
  return { items, count }
}

/**
 * Build a compact, redacted, structured cross-repo handoff packet ready for `start_session`
 * or Bot dispatch, scrubbing obvious secrets/tokens and avoiding manual prompt/UUID copy-paste.
 * Exported on `exports.buildCrossRepoHandoffPacket` for unit tests.
 *
 * @param {Record<string, any> | null | undefined} input
 * @returns {{
 *   schemaVersion: 1,
 *   sourceRepo: string,
 *   sourceBranch: string,
 *   sourceSha: string,
 *   targetRepo: string,
 *   goal: string,
 *   contractOrEvidence: string,
 *   acceptanceCriteria: string[],
 *   nonGoals: string[],
 *   redactedCount: number,
 *   missingFields: string[],
 *   valid: boolean,
 *   markdown: string,
 *   handoffPrompt: string,
 * }}
 */
function buildCrossRepoHandoffPacket(input) {
  const src = input && typeof input === 'object' ? input : {}

  const sourceRepoRes = sanitizeHandoffField(src.sourceRepo ?? src.source_repo, 200)
  const sourceBranchRes = sanitizeHandoffField(src.sourceBranch ?? src.source_branch, 200)
  const sourceShaRes = sanitizeHandoffField(src.sourceSha ?? src.source_sha, 64)
  const targetRepoRes = sanitizeHandoffField(src.targetRepo ?? src.target_repo, 200)
  const goalRes = sanitizeHandoffField(src.goal, 1200)
  const evidenceRes = sanitizeHandoffField(
    src.contractOrEvidence ?? src.contract_or_evidence ?? src.evidence,
    1200,
  )
  const criteriaRes = sanitizeHandoffList(src.acceptanceCriteria ?? src.acceptance_criteria)
  const nonGoalsRes = sanitizeHandoffList(src.nonGoals ?? src.non_goals)

  const sourceRepo = sourceRepoRes.text
  const sourceBranch = sourceBranchRes.text
  const sourceSha = sourceShaRes.text
  const targetRepo = targetRepoRes.text
  const goal = goalRes.text
  const contractOrEvidence = evidenceRes.text
  const acceptanceCriteria = criteriaRes.items
  const nonGoals = nonGoalsRes.items
  const redactedCount =
    sourceRepoRes.count +
    sourceBranchRes.count +
    sourceShaRes.count +
    targetRepoRes.count +
    goalRes.count +
    evidenceRes.count +
    criteriaRes.count +
    nonGoalsRes.count

  /** @type {string[]} */
  const missingFields = []
  if (!sourceRepo) missingFields.push('sourceRepo')
  if (!targetRepo) missingFields.push('targetRepo')
  if (!goal) missingFields.push('goal')
  const valid = missingFields.length === 0

  const sourceDisplay = sourceRepo || '(unspecified)'
  const targetDisplay = targetRepo || '(unspecified)'
  const branchDisplay = sourceBranch || '(unspecified)'
  const shaDisplay = sourceSha || '(unpinned)'
  const goalDisplay = goal || '(unspecified)'

  const mdLines = [
    `## Cross-Repo Handoff: \`${ sourceDisplay }\` -> \`${ targetDisplay }\``,
    '',
    `- **Source:** \`${ sourceDisplay }\` · branch \`${ branchDisplay }\` · SHA \`${ shaDisplay }\``,
    `- **Target:** \`${ targetDisplay }\``,
    `- **Goal:** ${ goalDisplay }`,
  ]
  if (contractOrEvidence) {
    mdLines.push(`- **Contract / Evidence:** ${ contractOrEvidence }`)
  }
  mdLines.push('')
  mdLines.push('### Acceptance Criteria')
  if (acceptanceCriteria.length > 0) {
    for (const c of acceptanceCriteria) mdLines.push(`- ${ c }`)
  } else {
    mdLines.push('- (none specified — frame `.riff/task-contract.toml` before editing)')
  }
  mdLines.push('')
  mdLines.push('### Non-Goals')
  if (nonGoals.length > 0) {
    for (const n of nonGoals) mdLines.push(`- ${ n }`)
  } else {
    mdLines.push('- (stay strictly within target repository scope; do not touch unrelated subsystems)')
  }
  if (redactedCount > 0) {
    mdLines.push('')
    mdLines.push(`> Redacted ${ redactedCount } secret/token match(es) before dispatch.`)
  }
  const markdown = mdLines.join('\n')

  const promptLines = [
    `Cross-repo handoff dispatched from ${ sourceDisplay } (branch ${ branchDisplay }, SHA ${ shaDisplay }) to ${ targetDisplay }.`,
    '',
    `Goal: ${ goalDisplay }`,
  ]
  if (contractOrEvidence) {
    promptLines.push(`Upstream contract/evidence: ${ contractOrEvidence }`)
  }
  if (acceptanceCriteria.length > 0) {
    promptLines.push('')
    promptLines.push('Acceptance criteria:')
    for (const c of acceptanceCriteria) promptLines.push(`- ${ c }`)
  }
  if (nonGoals.length > 0) {
    promptLines.push('')
    promptLines.push('Non-goals (leave untouched):')
    for (const n of nonGoals) promptLines.push(`- ${ n }`)
  }
  promptLines.push('')
  promptLines.push(
    'Execution constraints: verify against real entry points (`riff verify run` and `riff contract check` when configured), keep changes strictly inside target repo scope, and report the landed SHA/receipt digest and any `Not verified` gaps without exposing raw tokens or secrets.',
  )
  const handoffPrompt = promptLines.join('\n')

  return {
    schemaVersion: 1,
    sourceRepo,
    sourceBranch,
    sourceSha,
    targetRepo,
    goal,
    contractOrEvidence,
    acceptanceCriteria,
    nonGoals,
    redactedCount,
    missingFields,
    valid,
    markdown,
    handoffPrompt,
  }
}

exports.buildCrossRepoHandoffPacket = buildCrossRepoHandoffPacket

/**
 * Format a remaining TTL duration in seconds into a compact human-readable label.
 *
 * @param {number | null} secs
 * @param {string | undefined} locale
 * @returns {string}
 */
function formatTtlRemaining(secs, locale) {
  if (secs === null || !Number.isFinite(secs)) return t(locale, '未知', 'unknown')
  if (secs <= 0) return t(locale, '已过期', 'expired')
  if (secs < 60) return `${ Math.floor(secs) }s`
  if (secs < 3600) {
    const m = Math.floor(secs / 60)
    const s = Math.floor(secs % 60)
    return s > 0 ? `${ m }m ${ s }s` : `${ m }m`
  }
  const h = Math.floor(secs / 3600)
  const m = Math.floor((secs % 3600) / 60)
  return m > 0 ? `${ h }h ${ m }m` : `${ h }h`
}

/**
 * Parse `riff policy status --json` (supporting both `activeApprovals` and Phase 4 `activeLeases`)
 * and render a strictly read-only **Async Approval & Lease Status** summary for Health / Verify panes.
 * NEVER self-approves or invokes mutating commands.
 *
 * @param {string | Record<string, any> | null | undefined} policyStatusJson
 * @param {string} [locale]
 * @param {number} [nowSecs]
 * @returns {{
 *   available: boolean,
 *   parseError: string | null,
 *   policyPresent: boolean,
 *   valid: boolean,
 *   error: string | null,
 *   killSwitch: boolean,
 *   ruleCount: number,
 *   denyRuleCount: number,
 *   requireApprovalRuleCount: number,
 *   ruleIds: string[],
 *   activeApprovals: { digest: string, workspaceHash: string, expiresAt: number | null, remainingSecs: number | null, note: string | null }[],
 *   activeLeases: { id: string, ruleId: string, workspaceHash: string, commandPrefix: string | null, expiresAt: number | null, remainingSecs: number | null, useCount: number, note: string | null }[],
 *   badges: import('@kettuai/plugin-api').ViewBadge[],
 *   fieldValue: string,
 *   markdown: string,
 * }}
 */
function summarizePolicyApprovals(policyStatusJson, locale, nowSecs) {
  const effectiveNowSecs =
    typeof nowSecs === 'number' && Number.isFinite(nowSecs)
      ? Math.floor(nowSecs)
      : Math.floor(Date.now() / 1000)

  const emptyResult = (/** @type {string | null} */ parseError) => ({
    available: false,
    parseError,
    policyPresent: false,
    valid: true,
    error: null,
    killSwitch: false,
    ruleCount: 0,
    denyRuleCount: 0,
    requireApprovalRuleCount: 0,
    ruleIds: [],
    activeApprovals: [],
    activeLeases: [],
    badges: [],
    fieldValue: parseError
      ? t(locale, '策略状态解析失败', 'Policy status unavailable')
      : t(locale, '未查询到策略状态', 'Policy status unavailable'),
    markdown: '',
  })

  if (policyStatusJson === null || policyStatusJson === undefined) {
    return emptyResult(null)
  }

  /** @type {Record<string, any> | null} */
  let data = null
  if (typeof policyStatusJson === 'string') {
    const trimmed = policyStatusJson.trim()
    if (!trimmed) return emptyResult(null)
    try {
      const parsed = JSON.parse(trimmed)
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        return emptyResult('policy status JSON must be an object')
      }
      data = parsed
    } catch (err) {
      return emptyResult(String(/** @type {any} */ (err)?.message || err))
    }
  } else if (typeof policyStatusJson === 'object' && !Array.isArray(policyStatusJson)) {
    data = policyStatusJson
  } else {
    return emptyResult('policy status must be a JSON string or object')
  }

  const policyPresent = Boolean(data.policyPresent ?? data.policy_present)
  const valid = data.valid !== false
  const error =
    typeof data.error === 'string' && data.error.trim()
      ? data.error.replace(/\r?\n/g, ' ').trim().slice(0, 240)
      : null
  const killSwitch = Boolean(data.killSwitch ?? data.kill_switch)
  const ruleCountRaw = Number(data.ruleCount ?? data.rule_count ?? 0)
  const denyRuleCountRaw = Number(data.denyRuleCount ?? data.deny_rule_count ?? 0)
  const reqRuleCountRaw = Number(data.requireApprovalRuleCount ?? data.require_approval_rule_count ?? 0)
  const ruleCount = Number.isFinite(ruleCountRaw) ? Math.max(0, Math.floor(ruleCountRaw)) : 0
  const denyRuleCount = Number.isFinite(denyRuleCountRaw) ? Math.max(0, Math.floor(denyRuleCountRaw)) : 0
  const requireApprovalRuleCount = Number.isFinite(reqRuleCountRaw)
    ? Math.max(0, Math.floor(reqRuleCountRaw))
    : 0
  const rawRuleIds = data.ruleIds ?? data.rule_ids
  const ruleIds = Array.isArray(rawRuleIds)
    ? rawRuleIds
        .filter((r) => typeof r === 'string' && r.trim())
        .map((r) => r.trim())
        .slice(0, 20)
    : []

  const rawApprovals = data.activeApprovals ?? data.active_approvals
  /** @type {{ digest: string, workspaceHash: string, expiresAt: number | null, remainingSecs: number | null, note: string | null }[]} */
  const activeApprovals = []
  if (Array.isArray(rawApprovals)) {
    for (const item of rawApprovals.slice(0, 25)) {
      if (!item || typeof item !== 'object') continue
      const digest = typeof item.digest === 'string' ? item.digest.trim() : ''
      if (!digest) continue
      const workspaceHash = String(item.workspaceHash ?? item.workspace_hash ?? 'unknown').trim() || 'unknown'
      const expRaw = item.expiresAt ?? item.expires_at
      const expiresAt = typeof expRaw === 'number' && Number.isFinite(expRaw) ? Math.floor(expRaw) : null
      const remainingSecs = expiresAt !== null ? Math.max(0, expiresAt - effectiveNowSecs) : null
      const note =
        typeof item.note === 'string' && item.note.trim()
          ? item.note.replace(/\r?\n/g, ' ').trim().slice(0, 120)
          : null
      activeApprovals.push({ digest, workspaceHash, expiresAt, remainingSecs, note })
    }
  }

  const rawLeases = data.activeLeases ?? data.active_leases
  /** @type {{ id: string, ruleId: string, workspaceHash: string, commandPrefix: string | null, expiresAt: number | null, remainingSecs: number | null, useCount: number, note: string | null }[]} */
  const activeLeases = []
  if (Array.isArray(rawLeases)) {
    for (const item of rawLeases.slice(0, 25)) {
      if (!item || typeof item !== 'object') continue
      const id = String(item.id ?? item.leaseId ?? item.lease_id ?? '').trim() || 'lease'
      const ruleId = String(item.ruleId ?? item.rule_id ?? '').trim() || 'unknown-rule'
      const workspaceHash = String(item.workspaceHash ?? item.workspace_hash ?? 'unknown').trim() || 'unknown'
      const rawPrefix = item.commandPrefix ?? item.command_prefix
      const commandPrefix =
        typeof rawPrefix === 'string' && rawPrefix.trim()
          ? rawPrefix.replace(/\r?\n/g, ' ').trim().slice(0, 120)
          : null
      const expRaw = item.expiresAt ?? item.expires_at
      const expiresAt = typeof expRaw === 'number' && Number.isFinite(expRaw) ? Math.floor(expRaw) : null
      const remainingSecs = expiresAt !== null ? Math.max(0, expiresAt - effectiveNowSecs) : null
      const useCountRaw = Number(item.useCount ?? item.use_count ?? 0)
      const useCount = Number.isFinite(useCountRaw) ? Math.max(0, Math.floor(useCountRaw)) : 0
      const note =
        typeof item.note === 'string' && item.note.trim()
          ? item.note.replace(/\r?\n/g, ' ').trim().slice(0, 120)
          : null
      activeLeases.push({ id, ruleId, workspaceHash, commandPrefix, expiresAt, remainingSecs, useCount, note })
    }
  }

  /** @type {import('@kettuai/plugin-api').ViewBadge[]} */
  const badges = []
  if (killSwitch) {
    badges.push({
      text: t(locale, '急停开关已启用 (Kill Switch)', 'Kill Switch ACTIVE'),
      tone: 'danger',
    })
  }
  if (policyPresent && !valid) {
    badges.push({
      text: t(locale, '策略配置无效', 'Policy INVALID'),
      tone: 'danger',
    })
  }
  if (activeLeases.length > 0) {
    badges.push({
      text: t(locale, `能力租约 ×${ activeLeases.length }`, `Active Leases ×${ activeLeases.length }`),
      tone: 'info',
    })
  }
  if (activeApprovals.length > 0) {
    badges.push({
      text: t(locale, `单次授权 ×${ activeApprovals.length }`, `Single-Use Approvals ×${ activeApprovals.length }`),
      tone: 'info',
    })
  }

  let fieldValue = ''
  if (killSwitch) {
    fieldValue = t(
      locale,
      `KILL SWITCH 已启用 · ${ activeApprovals.length } 单次授权 · ${ activeLeases.length } 能力租约`,
      `KILL SWITCH ACTIVE · ${ activeApprovals.length } approval(s) · ${ activeLeases.length } lease(s)`,
    )
  } else if (policyPresent && !valid) {
    fieldValue = t(locale, 'INVALID (fail-closed)', 'INVALID (fail-closed)')
  } else if (policyPresent) {
    fieldValue = t(
      locale,
      `${ ruleCount } 条规则 · ${ activeApprovals.length } 单次授权 · ${ activeLeases.length } 能力租约`,
      `${ ruleCount } rule(s) · ${ activeApprovals.length } approval(s) · ${ activeLeases.length } lease(s)`,
    )
  } else if (activeApprovals.length > 0 || activeLeases.length > 0) {
    fieldValue = t(
      locale,
      `无 policy.toml · ${ activeApprovals.length } 单次授权 · ${ activeLeases.length } 能力租约`,
      `no policy.toml · ${ activeApprovals.length } approval(s) · ${ activeLeases.length } lease(s)`,
    )
  } else {
    fieldValue = t(locale, '未配置 ($RIFF_HOME/policy.toml 不存在)', 'not configured ($RIFF_HOME/policy.toml absent)')
  }

  const lines = [
    `### ${ t(locale, '异步审批与能力租约状态 (Async Approval & Lease Status)', 'Async Approval & Lease Status') }`,
    '',
  ]
  if (killSwitch) {
    lines.push(
      t(
        locale,
        '> **KILL SWITCH 已启用：** `$RIFF_HOME/policy.toml` 当前阻断所有非只读命令（单次授权与能力租约均无法绕过急停开关）。',
        '> **KILL SWITCH ACTIVE:** `$RIFF_HOME/policy.toml` currently blocks all non-read-only commands (neither approvals nor capability leases bypass the kill switch).',
      ),
    )
    lines.push('')
  }
  if (policyPresent && !valid) {
    lines.push(
      t(
        locale,
        `> **策略配置解析失败（默认关闭拦截）：** ${ error || 'parse error' }`,
        `> **Policy INVALID (failing closed):** ${ error || 'parse error' }`,
      ),
    )
    lines.push('')
  } else if (policyPresent) {
    const idsText = ruleIds.length > 0 ? ` (\`${ ruleIds.join('`, `') }\`)` : ''
    lines.push(
      t(
        locale,
        `- **宿主机策略：** 已生效 — ${ ruleCount } 条规则（${ denyRuleCount } deny / ${ requireApprovalRuleCount } require_approval）${ idsText }`,
        `- **Host Policy:** active — ${ ruleCount } rule(s) (${ denyRuleCount } deny / ${ requireApprovalRuleCount } require_approval)${ idsText }`,
      ),
    )
  } else {
    lines.push(
      t(
        locale,
        '- **宿主机策略：** 未配置 `$RIFF_HOME/policy.toml`（默认放行）。',
        '- **Host Policy:** `$RIFF_HOME/policy.toml` absent (no-op).',
      ),
    )
  }

  lines.push('')
  lines.push(`#### ${ t(locale, `有效单次授权 (${ activeApprovals.length })`, `Active Single-Use Approvals (${ activeApprovals.length })`) }`)
  if (activeApprovals.length === 0) {
    lines.push(t(locale, '- 无有效单次授权。', '- None active.'))
  } else {
    for (const a of activeApprovals) {
      const ttl = formatTtlRemaining(a.remainingSecs, locale)
      const notePart = a.note ? ` · ${ a.note }` : ''
      lines.push(`- \`${ a.digest }\` · workspace \`${ a.workspaceHash }\` · TTL \`${ ttl }\`${ notePart }`)
    }
  }

  lines.push('')
  lines.push(`#### ${ t(locale, `有效作用域能力租约 (${ activeLeases.length })`, `Active Scoped Capability Leases (${ activeLeases.length })`) }`)
  if (activeLeases.length === 0) {
    lines.push(t(locale, '- 无有效能力租约。', '- None active.'))
  } else {
    for (const l of activeLeases) {
      const ttl = formatTtlRemaining(l.remainingSecs, locale)
      const prefixPart = l.commandPrefix ? ` · prefix \`${ l.commandPrefix }\`` : ''
      const notePart = l.note ? ` · ${ l.note }` : ''
      lines.push(
        `- \`${ l.id }\` · rule \`${ l.ruleId }\`${ prefixPart } · workspace \`${ l.workspaceHash }\` · TTL \`${ ttl }\` · uses \`${ l.useCount }\`${ notePart }`,
      )
    }
  }

  const exampleRule =
    denyRuleCount === 0 && requireApprovalRuleCount > 0 && ruleIds.length > 0 ? ruleIds[0] : '<rule_id>'
  lines.push('')
  lines.push(
    t(
      locale,
      '**只读面板提示（绝不自动审批）：** 如需授予或撤销授权，请在**人工终端（非 Agent 会话）**执行：',
      '**Read-only inspector (never self-approves):** Grant or revoke approvals strictly from a **human operator shell** outside any agent session:',
    ),
  )
  lines.push('```sh')
  lines.push('riff approve <digest> --cwd <workspace>')
  lines.push(`riff approve --lease --rule ${ exampleRule } --ttl-secs 1800 --cwd <workspace>`)
  lines.push('riff policy revoke <digest>   # or: riff policy revoke --lease <id-or-rule>')
  lines.push('```')

  return {
    available: true,
    parseError: null,
    policyPresent,
    valid,
    error,
    killSwitch,
    ruleCount,
    denyRuleCount,
    requireApprovalRuleCount,
    ruleIds,
    activeApprovals,
    activeLeases,
    badges,
    fieldValue,
    markdown: lines.join('\n'),
  }
}

exports.summarizePolicyApprovals = summarizePolicyApprovals

/**
 * Parse and summarize `.riff/evidence/auto-merge.json` (camelCase or snake_case).
 *
 * @param {Record<string, any>} raw
 * @returns {{
 *   eligible: boolean,
 *   decision: 'AUTO_MERGE_ELIGIBLE' | 'HUMAN_REVIEW_REQUIRED',
 *   riskTier: string | null,
 *   diffLines: number | null,
 *   maxDiffLines: number | null,
 *   changedFilesCount: number,
 *   highRiskFindings: number,
 *   removedGuardFindings: number,
 *   reasons: string[],
 *   workspaceDigest: string,
 *   receiptId: string | null,
 * }}
 */
function summarizeAutoMergeReceipt(raw) {
  const rawDecision = typeof raw?.decision === 'string' ? raw.decision.trim().toUpperCase() : ''
  const eligible =
    typeof raw?.eligible === 'boolean' ? raw.eligible : rawDecision === 'AUTO_MERGE_ELIGIBLE'
  const decision =
    rawDecision === 'AUTO_MERGE_ELIGIBLE' || (rawDecision === '' && eligible)
      ? 'AUTO_MERGE_ELIGIBLE'
      : 'HUMAN_REVIEW_REQUIRED'
  const rawRisk = raw?.riskTier ?? raw?.risk_tier
  const riskTier = typeof rawRisk === 'string' && rawRisk.trim() ? rawRisk.trim() : null
  const diffRaw = raw?.diffLines ?? raw?.diff_lines
  const maxRaw = raw?.maxDiffLines ?? raw?.max_diff_lines
  const diffLines = typeof diffRaw === 'number' && Number.isFinite(diffRaw) ? Math.floor(diffRaw) : null
  const maxDiffLines = typeof maxRaw === 'number' && Number.isFinite(maxRaw) ? Math.floor(maxRaw) : null
  const changedFiles = raw?.changedFiles ?? raw?.changed_files
  const changedFilesCount = Array.isArray(changedFiles) ? changedFiles.length : 0
  const highRaw = Number(raw?.highRiskFindings ?? raw?.high_risk_findings ?? 0)
  const guardRaw = Number(raw?.removedGuardFindings ?? raw?.removed_guard_findings ?? 0)
  const highRiskFindings = Number.isFinite(highRaw) ? Math.max(0, Math.floor(highRaw)) : 0
  const removedGuardFindings = Number.isFinite(guardRaw) ? Math.max(0, Math.floor(guardRaw)) : 0
  const reasons = Array.isArray(raw?.reasons)
    ? raw.reasons
        .filter((r) => typeof r === 'string' && r.trim())
        .map((r) => r.replace(/\r?\n/g, ' ').trim().slice(0, 200))
        .slice(0, 12)
    : []
  const workspaceDigest = formatShortDigest(raw?.workspaceDigest ?? raw?.workspace_digest)
  const rawReceiptId = raw?.receiptId ?? raw?.receipt_id
  const receiptId = typeof rawReceiptId === 'string' && rawReceiptId.trim() ? rawReceiptId.trim() : null

  const finalEligible = eligible && decision === 'AUTO_MERGE_ELIGIBLE'
  const finalDecision = finalEligible ? 'AUTO_MERGE_ELIGIBLE' : 'HUMAN_REVIEW_REQUIRED'

  return {
    eligible: finalEligible,
    decision: finalDecision,
    riskTier,
    diffLines,
    maxDiffLines,
    changedFilesCount,
    highRiskFindings,
    removedGuardFindings,
    reasons,
    workspaceDigest,
    receiptId,
  }
}

exports.summarizeAutoMergeReceipt = summarizeAutoMergeReceipt

/**
 * Format an `autoMerge` badge and concise field value for Verify / Health panes.
 *
 * @param {ReturnType<typeof summarizeAutoMergeReceipt>} summary
 * @param {string | undefined} locale
 * @returns {{ badge: import('@kettuai/plugin-api').ViewBadge, fieldValue: string }}
 */
function formatAutoMergeDisplay(summary, locale) {
  const badge = summary.eligible
    ? {
        text: t(locale, '可自动合并 (AUTO_MERGE)', 'Auto-Merge Eligible'),
        tone: /** @type {'success'} */ ('success'),
      }
    : {
        text: t(locale, '需人工审查 (HUMAN_REVIEW)', 'Human Review Required'),
        tone: /** @type {'warning'} */ ('warning'),
      }
  /** @type {string[]} */
  const parts = []
  if (summary.riskTier) parts.push(summary.riskTier)
  if (summary.diffLines !== null && summary.maxDiffLines !== null) {
    parts.push(`${ summary.diffLines }/${ summary.maxDiffLines } LOC`)
  } else if (summary.diffLines !== null) {
    parts.push(`${ summary.diffLines } LOC`)
  }
  if (!summary.eligible && summary.reasons.length > 0) {
    parts.push(t(locale, `${ summary.reasons.length } 项阻断`, `${ summary.reasons.length } reason(s)`))
  }
  const fieldValue = parts.length > 0 ? `${ summary.decision } (${ parts.join(' · ') })` : summary.decision
  return { badge, fieldValue }
}

/**
 * Strip `ws-sha256:` / `sha256:` prefix from workspace digests before display truncation.
 * @param {unknown} raw
 * @returns {string}
 */
function formatShortDigest(raw) {
  if (!raw) return ''
  return String(raw).replace(/^(?:ws-)?sha256:/i, '').slice(0, 16)
}

/**
 * Resolve configured `riff` binary name or path.
 * @returns {Promise<string>}
 */
async function resolveRiffBin() {
  const val = await kettu.call('settings.get', 'riffBin').catch(() => null)
  return typeof val === 'string' && val.trim() ? val.trim() : 'riff'
}

/**
 * Render the `verify` session side-pane detail view.
 *
 * @param {import('@kettuai/plugin-api').ViewRequest} req
 * @returns {Promise<import('@kettuai/plugin-api').DetailViewData>}
 */
async function buildVerifyPane(req) {
  const locale = req.locale
  const target = resolveTargetPlace(req.context)
  if (!target) {
    return {
      title: t(locale, '未选择项目会话', 'No Project Session Selected'),
      subtitle: t(
        locale,
        '请在某个项目会话中打开此侧边面板以查看 Riff 验证与浏览器巡检状态。',
        'Open this side panel inside a project session to inspect Riff verification and browser audit status.',
      ),
      icon: 'info',
    }
  }

  const [gitStatus, verifyFile, contractFile, taskContractFile, latestFile, reviewFile, autoMergeFile] =
    await Promise.all([
      kettu.call('git.status', target.place).catch(() => null),
      readFilePaginated(target.place, '.riff/verify.toml', READ_CHUNK_BYTES),
      readFilePaginated(target.place, '.riff/contract.toml', READ_CHUNK_BYTES),
      readFilePaginated(target.place, '.riff/task-contract.toml', READ_CHUNK_BYTES),
      readFilePaginated(target.place, '.riff/evidence/latest.json', MAX_RECEIPT_BYTES),
      readFilePaginated(target.place, '.riff/evidence/review.json', MAX_RECEIPT_BYTES),
      readFilePaginated(target.place, '.riff/evidence/auto-merge.json', READ_CHUNK_BYTES),
    ])

  const branch = gitStatus?.branch || (gitStatus?.detached ? 'detached' : 'unknown')
  const dirtyCount = gitStatus?.changes?.files ?? 0
  const hasContract = contractFile.exists || taskContractFile.exists

  /** @type {import('@kettuai/plugin-api').ViewBadge[]} */
  const badges = [{ text: branch, tone: 'neutral' }]
  if (dirtyCount > 0) {
    badges.push({
      text: t(locale, `${ dirtyCount } 个未提交变更`, `${ dirtyCount } changed`),
      tone: 'warning',
    })
  }
  if (hasContract) {
    badges.push({
      text: taskContractFile.exists
        ? t(locale, '任务契约生效', 'Task contract')
        : t(locale, '基线契约生效', 'Contract active'),
      tone: 'info',
    })
  }

  if (!verifyFile.exists && !latestFile.exists && !reviewFile.exists && !autoMergeFile.exists) {
    badges.unshift({
      text: t(locale, '未初始化', 'No verify.toml'),
      tone: 'neutral',
    })
    const contractLabel =
      contractFile.exists && taskContractFile.exists
        ? '.riff/contract.toml + .riff/task-contract.toml'
        : taskContractFile.exists
          ? '.riff/task-contract.toml'
          : contractFile.exists
            ? '.riff/contract.toml'
            : t(locale, '无', 'None')
    return {
      scope: [target.label],
      title: t(locale, '尚未配置 .riff/verify.toml', 'No .riff/verify.toml Found'),
      subtitle: t(
        locale,
        '当前仓库还未接入确定性验证清单。可在会话中运行“接入与修复端到端验证基建”工作流或执行 riff verify init。',
        'This repository does not have a .riff/verify.toml manifest yet. Run the Bootstrap Verification Harness workflow or `riff verify init`.',
      ),
      icon: 'info',
      badges,
      fields: [
        { label: t(locale, '分支', 'Branch'), value: branch, mono: true },
        {
          label: t(locale, '验收契约', 'Contract'),
          value: contractLabel,
          mono: hasContract,
        },
      ],
    }
  }

  /** @type {import('@kettuai/plugin-api').ViewAction[]} */
  const defaultActions = [
    {
      id: 'run-fast',
      label: t(locale, '运行验证 (自动有头优先)', 'Run Verify (Auto-Headed)'),
      icon: 'play',
      primary: true,
    },
    {
      id: 'run-full',
      label: t(locale, '全量巡检 (--full)', 'Full Audit (--full)'),
      icon: 'globe',
    },
    {
      id: 'run-headed',
      label: t(locale, '强制有头全巡 (--headed --full)', 'Force Headed (--headed --full)'),
      icon: 'globe',
    },
    {
      id: 'check-status',
      label: t(locale, '检查门禁状态', 'Check Gate Status'),
      icon: 'reload',
    },
  ]

  if (latestFile.exists && (latestFile.error || latestFile.truncated || !latestFile.text)) {
    badges.unshift({ text: t(locale, '回执异常', 'Receipt error'), tone: 'danger' })
    const detail = latestFile.error || (latestFile.truncated ? 'latest.json exceeds 2 MiB limit' : 'empty file')
    return {
      scope: [target.label],
      title: t(locale, '无法读取 .riff/evidence/latest.json', 'Cannot Read .riff/evidence/latest.json'),
      subtitle: detail,
      icon: 'alert',
      badges,
      fields: [{ label: t(locale, '分支', 'Branch'), value: branch, mono: true }],
      actions: defaultActions,
    }
  }

  /** @type {any} */
  let receipt = null
  let parseErr = null
  if (latestFile.exists && latestFile.text) {
    try {
      receipt = JSON.parse(latestFile.text)
    } catch (err) {
      parseErr = String(/** @type {any} */ (err)?.message || err)
    }
  }

  if (parseErr) {
    badges.unshift({ text: t(locale, '回执损坏', 'Corrupt JSON'), tone: 'danger' })
    return {
      scope: [target.label],
      title: t(locale, '验证回执 JSON 解析失败', 'Corrupt .riff/evidence/latest.json'),
      subtitle: parseErr,
      icon: 'alert',
      badges,
      fields: [{ label: t(locale, '分支', 'Branch'), value: branch, mono: true }],
      actions: defaultActions,
    }
  }

  const verdict = typeof receipt?.verdict === 'string' ? receipt.verdict.toUpperCase() : null
  if (verdict === 'PASS') {
    badges.unshift({ text: 'PASS', tone: 'success' })
  } else if (verdict) {
    badges.unshift({ text: verdict, tone: 'danger' })
  } else {
    badges.unshift({ text: t(locale, '暂无回执', 'No receipt'), tone: 'warning' })
  }

  if (receipt?.externalTarget === true) {
    badges.push({
      text: t(locale, '外部 URL 巡检', 'External URL'),
      tone: 'warning',
    })
  }

  /** @type {ReturnType<typeof summarizeReviewReceipt> | null} */
  let reviewSummary = null
  /** @type {string | null} */
  let reviewParseErr = null
  if (reviewFile.exists) {
    if (reviewFile.error || reviewFile.truncated || !reviewFile.text) {
      reviewParseErr =
        reviewFile.error || (reviewFile.truncated ? 'review.json exceeds 2 MiB limit' : 'empty review.json')
    } else {
      try {
        const parsedReview = JSON.parse(reviewFile.text)
        if (parsedReview && typeof parsedReview === 'object' && !Array.isArray(parsedReview)) {
          reviewSummary = summarizeReviewReceipt(parsedReview)
        } else {
          reviewParseErr = 'review.json must be a JSON object'
        }
      } catch (err) {
        reviewParseErr = String(/** @type {any} */ (err)?.message || err)
      }
    }
  }

  if (reviewSummary) {
    if (reviewSummary.verdict) {
      const revTone =
        reviewSummary.verdict === 'PASS'
          ? 'success'
          : reviewSummary.verdict === 'FAIL'
            ? 'danger'
            : 'warning'
      badges.push({
        text: t(locale, `审查 ${ reviewSummary.verdict }`, `Review ${ reviewSummary.verdict }`),
        tone: revTone,
      })
    }
    if (reviewSummary.roundCapExceeded) {
      const roundLabel = reviewSummary.round !== null ? `R${ reviewSummary.round }` : `>${ MAX_REVIEW_ROUNDS }`
      badges.push({
        text: t(locale, `轮次超限 (${ roundLabel })`, `Round Cap Exceeded (${ roundLabel })`),
        tone: 'warning',
      })
    }
    if (reviewSummary.removedGuardCount > 0) {
      badges.push({
        text: t(
          locale,
          `移除守卫告警 ×${ reviewSummary.removedGuardCount }`,
          `Removed Guard ×${ reviewSummary.removedGuardCount }`,
        ),
        tone: 'danger',
      })
    }
  } else if (reviewParseErr) {
    badges.push({
      text: t(locale, '审查回执异常', 'Review JSON error'),
      tone: 'warning',
    })
  }

  /** @type {ReturnType<typeof summarizeAutoMergeReceipt> | null} */
  let autoMergeSummary = null
  /** @type {string | null} */
  let autoMergeParseErr = null
  if (autoMergeFile.exists) {
    if (autoMergeFile.error || autoMergeFile.truncated || !autoMergeFile.text) {
      autoMergeParseErr =
        autoMergeFile.error ||
        (autoMergeFile.truncated ? 'auto-merge.json exceeds chunk limit' : 'empty auto-merge.json')
    } else {
      try {
        const parsedAutoMerge = JSON.parse(autoMergeFile.text)
        if (parsedAutoMerge && typeof parsedAutoMerge === 'object' && !Array.isArray(parsedAutoMerge)) {
          autoMergeSummary = summarizeAutoMergeReceipt(parsedAutoMerge)
        } else {
          autoMergeParseErr = 'auto-merge.json must be a JSON object'
        }
      } catch (err) {
        autoMergeParseErr = String(/** @type {any} */ (err)?.message || err)
      }
    }
  }

  if (autoMergeSummary) {
    badges.push(formatAutoMergeDisplay(autoMergeSummary, locale).badge)
  } else if (autoMergeParseErr) {
    badges.push({
      text: t(locale, '自动合并回执异常', 'Auto-Merge JSON error'),
      tone: 'warning',
    })
  }

  const paramPolicyStatus = /** @type {any} */ (req.params)?.policyStatus ?? null
  const paramNowSecs =
    typeof (/** @type {any} */ (req.params)?.nowSecs) === 'number'
      ? /** @type {any} */ (req.params).nowSecs
      : typeof (/** @type {any} */ (req.params)?.nowMs) === 'number'
        ? Math.floor(/** @type {any} */ (req.params).nowMs / 1000)
        : undefined
  const verifyPolicySummary =
    paramPolicyStatus !== null && paramPolicyStatus !== undefined
      ? summarizePolicyApprovals(paramPolicyStatus, locale, paramNowSecs)
      : null
  if (verifyPolicySummary?.available) {
    for (const b of verifyPolicySummary.badges) badges.push(b)
  }

  /** @type {{ label: string, value: string, mono?: boolean }[]} */
  const fields = [{ label: t(locale, '分支', 'Branch'), value: branch, mono: true }]

  let bodyMd = ''
  let browserReportMd = ''
  if (receipt) {
    /** @type {Record<string, any>[]} */
    const probes = Array.isArray(receipt.probes) ? receipt.probes : []
    let passed = 0
    let failed = 0
    let blocked = 0
    let skipped = 0
    for (const p of probes) {
      const st = classifyProbeStatus(p)
      if (st === 'PASS') passed += 1
      else if (st === 'SKIP') skipped += 1
      else if (st === 'BLOCKED') blocked += 1
      else failed += 1
    }

    const durationMs = receipt.durationMs ?? receipt.duration_ms
    const shortDigest = formatShortDigest(receipt.workspaceDigest ?? receipt.workspace_digest)
    const runId = receipt.runId ?? receipt.run_id ?? ''
    const targetUrlHint = receipt.targetUrlHint ?? receipt.target_url_hint ?? ''

    /** @type {string[]} */
    const countsExtra = []
    if (failed > 0) countsExtra.push(`${ failed } failed`)
    if (blocked > 0) countsExtra.push(`${ blocked } blocked`)
    if (skipped > 0) countsExtra.push(`${ skipped } skipped`)
    fields.push({
      label: t(locale, '探针统计', 'Probes'),
      value: `${ passed }/${ probes.length } passed${ countsExtra.length ? ` (${ countsExtra.join(', ') })` : '' }`,
    })
    if (typeof durationMs === 'number') {
      fields.push({ label: t(locale, '耗时', 'Duration'), value: `${ durationMs } ms`, mono: true })
    }
    if (shortDigest) {
      fields.push({ label: 'Digest', value: shortDigest, mono: true })
    }
    if (targetUrlHint) {
      fields.push({ label: 'Target URL', value: String(targetUrlHint), mono: true })
    }
    if (runId) {
      fields.push({ label: 'Run ID', value: String(runId), mono: true })
    }

    /** @type {unknown[]} */
    const contractViolations = Array.isArray(receipt.contractViolations) ? receipt.contractViolations : []
    /** @type {unknown[]} */
    const unmetCriteria = Array.isArray(receipt.unmetCriteria) ? receipt.unmetCriteria : []
    /** @type {any[]} */
    const weakeningFindings = Array.isArray(receipt.weakeningFindings) ? receipt.weakeningFindings : []

    if (contractViolations.length > 0) {
      bodyMd += `### ${ t(locale, '契约违规 (Contract Violations)', 'Contract Violations') }\n\n${ contractViolations
        .slice(0, 20)
        .map((v) => `- ${ String(v) }`)
        .join('\n') }\n\n`
    }
    if (unmetCriteria.length > 0) {
      bodyMd += `### ${ t(locale, '未满足验收条件 (Unmet Criteria)', 'Unmet Criteria') }\n\n${ unmetCriteria
        .slice(0, 20)
        .map((c) => `- ${ String(c) }`)
        .join('\n') }\n\n`
    }
    if (weakeningFindings.length > 0) {
      bodyMd += `### ${ t(locale, '测试反削弱告警 (Test Weakening)', 'Test Weakening Findings') }\n\n${ weakeningFindings
        .slice(0, 20)
        .map((w) => {
          if (w && typeof w === 'object') {
            return `- \`${ w.file || 'file' }\` (${ w.kind || 'weakening' }): ${ w.detail || '' }`
          }
          return `- ${ String(w) }`
        })
        .join('\n') }\n\n`
    }

    if (probes.length > 0) {
      const lines = probes.slice(0, 40).map((p) => {
        const id = p?.id || 'probe'
        const kind = p?.kind ? ` (\`${ p.kind }\`)` : ''
        const st = classifyProbeStatus(p)
        const rawNote = st === 'SKIP' && p?.skipReason ? p.skipReason : p?.summary
        const summary = rawNote ? ` — ${ String(rawNote).replace(/\r?\n/g, ' ').slice(0, 140) }` : ''
        return `- **${ st }** \`${ id }\`${ kind }${ summary }`
      })
      bodyMd += `### ${ t(locale, '最近一次探针结果', 'Latest Probe Results') }\n\n${ lines.join('\n') }\n`
    }

    if (runId && /^[A-Za-z0-9._-]+$/.test(String(runId))) {
      const [browserReportJson, browserReport] = await Promise.all([
        readFilePaginated(
          target.place,
          `.riff/evidence/runs/${ runId }/browser-report.json`,
          READ_CHUNK_BYTES,
        ),
        readFilePaginated(
          target.place,
          `.riff/evidence/runs/${ runId }/browser-report.md`,
          READ_CHUNK_BYTES,
        ),
      ])
      if (browserReportJson.exists && browserReportJson.text && !browserReportJson.truncated) {
        try {
          const parsedReport = JSON.parse(browserReportJson.text)
          const backend = typeof parsedReport?.browserBackend === 'string' ? parsedReport.browserBackend : ''
          const bver = typeof parsedReport?.browserVersion === 'string' ? parsedReport.browserVersion : ''
          if (backend) {
            const isHeaded = backend === 'attached-headed' || backend === 'spawned-headed'
            badges.push({
              text: isHeaded
                ? t(locale, '有头真浏览器', 'Headed Chrome')
                : t(locale, '桌面化无头', 'Desktop Headless'),
              tone: isHeaded ? 'info' : 'neutral',
            })
            fields.push({
              label: t(locale, '浏览器引擎', 'Browser Engine'),
              value: bver ? `${ backend } (${ bver })` : backend,
              mono: true,
            })
          }
        } catch {
          // Ignore optional browser-report.json parse errors while preserving main pane.
        }
      }
      if (browserReport.exists && browserReport.text) {
        browserReportMd = `\n---\n\n${ browserReport.text.slice(0, 12000) }`
      }
    }
  } else if (verifyFile.exists) {
    bodyMd = t(
      locale,
      '检测到 `.riff/verify.toml`，但尚未生成 `.riff/evidence/latest.json` 本地回执。点击下方按钮可直接运行验证。',
      'Detected `.riff/verify.toml`, but no `.riff/evidence/latest.json` receipt exists yet. Click an action below to run verification.',
    )
  }

  if (reviewSummary) {
    if (reviewSummary.verdict) {
      fields.push({
        label: t(locale, '审查结论', 'Review Verdict'),
        value: reviewSummary.verdict,
        mono: true,
      })
    }
    if (reviewSummary.round !== null) {
      fields.push({
        label: t(locale, '审查轮次', 'Review Round'),
        value: reviewSummary.roundCapExceeded
          ? t(
              locale,
              `${ reviewSummary.round } / ${ MAX_REVIEW_ROUNDS } (超限)`,
              `${ reviewSummary.round } / ${ MAX_REVIEW_ROUNDS } (cap exceeded)`,
            )
          : `${ reviewSummary.round } / ${ MAX_REVIEW_ROUNDS }`,
        mono: true,
      })
    }

    let reviewMd = `### ${ t(locale, '代码审查 (Code Review)', 'Code Review') }\n\n`
    if (reviewSummary.roundCapExceeded) {
      const roundLabel = reviewSummary.round !== null ? String(reviewSummary.round) : `>${ MAX_REVIEW_ROUNDS }`
      reviewMd += `${ t(
        locale,
        `> **警告 (roundCapExceeded)：** 当前已达第 ${ roundLabel } 轮审查，超过 ${ MAX_REVIEW_ROUNDS } 轮自动修复上限 — 请停止循环，升级人工裁决或重新设计。`,
        `> **WARNING (roundCapExceeded):** Review reached round ${ roundLabel }, exceeding the ${ MAX_REVIEW_ROUNDS }-round auto-fix cap — stop looping and escalate to human review or re-architect.`,
      ) }\n\n`
    }

    /** @type {string[]} */
    const metaParts = []
    if (reviewSummary.verdict) {
      metaParts.push(`${ t(locale, '结论', 'Verdict') }: **${ reviewSummary.verdict }**`)
    }
    if (reviewSummary.round !== null) {
      metaParts.push(`${ t(locale, '轮次', 'Round') }: \`${ reviewSummary.round }/${ MAX_REVIEW_ROUNDS }\``)
    }
    if (reviewSummary.riskTier) {
      metaParts.push(`${ t(locale, '风险等级', 'Risk') }: \`${ reviewSummary.riskTier }\``)
    }
    metaParts.push(
      t(
        locale,
        `高危发现: ${ reviewSummary.highFindings.length }`,
        `High findings: ${ reviewSummary.highFindings.length }`,
      ),
    )
    reviewMd += `${ metaParts.join(' · ') }\n\n`

    if (reviewSummary.highFindings.length > 0) {
      reviewMd += `#### ${ t(
        locale,
        `高危发现与移除守卫告警 (${ reviewSummary.highFindings.length })`,
        `High Severity Findings (${ reviewSummary.highFindings.length })`,
      ) }\n\n`
      const findingLines = reviewSummary.highFindings.slice(0, 20).map((f) => {
        const loc = f.line !== null ? `${ f.file }:${ f.line }` : f.file
        const guardTag = f.removedGuard
          ? ` **${ t(locale, '[移除守卫告警]', '[REMOVED GUARD]') }**`
          : ''
        const catTag = f.category ? ` (\`${ f.category }\`)` : ''
        const msg = f.message ? ` — ${ f.message }` : ''
        return `- **HIGH**${ guardTag } \`${ loc }\`${ catTag }${ msg }`
      })
      reviewMd += `${ findingLines.join('\n') }\n`
    }

    bodyMd = bodyMd ? `${ bodyMd.trimEnd() }\n\n${ reviewMd }` : reviewMd
  } else if (reviewParseErr) {
    const errMd = `### ${ t(locale, '代码审查 (Code Review)', 'Code Review') }\n\n${ t(
      locale,
      `> 无法解析 \`.riff/evidence/review.json\`：${ reviewParseErr }`,
      `> Could not parse \`.riff/evidence/review.json\`: ${ reviewParseErr }`,
    ) }\n`
    bodyMd = bodyMd ? `${ bodyMd.trimEnd() }\n\n${ errMd }` : errMd
  }

  if (autoMergeSummary) {
    const amDisplay = formatAutoMergeDisplay(autoMergeSummary, locale)
    fields.push({
      label: t(locale, '自动合并判定', 'Auto-Merge'),
      value: amDisplay.fieldValue,
      mono: true,
    })
    const amLines = [
      `### ${ t(locale, '风险分层自动合并判定 (Auto-Merge Eligibility)', 'Auto-Merge Eligibility') }`,
      '',
      `- **${ t(locale, '判定结论', 'Decision') }:** \`${ autoMergeSummary.decision }\`${ autoMergeSummary.riskTier ? ` · ${ t(locale, '风险等级', 'Risk') }: \`${ autoMergeSummary.riskTier }\`` : '' }`,
    ]
    if (autoMergeSummary.diffLines !== null) {
      const cap = autoMergeSummary.maxDiffLines !== null ? ` / ${ autoMergeSummary.maxDiffLines }` : ''
      amLines.push(
        `- **${ t(locale, '变更规模', 'Diff Size') }:** \`${ autoMergeSummary.diffLines }${ cap } LOC\` (${ autoMergeSummary.changedFilesCount } ${ t(locale, '个文件', 'file(s)') })`,
      )
    }
    if (autoMergeSummary.highRiskFindings > 0 || autoMergeSummary.removedGuardFindings > 0) {
      amLines.push(
        `- **${ t(locale, '静态安全扫描', 'Deterministic Findings') }:** high=${ autoMergeSummary.highRiskFindings }, removed_guard=${ autoMergeSummary.removedGuardFindings }`,
      )
    }
    if (autoMergeSummary.reasons.length > 0) {
      amLines.push('')
      for (const r of autoMergeSummary.reasons) {
        amLines.push(`- ${ r }`)
      }
    }
    const amMd = amLines.join('\n')
    bodyMd = bodyMd ? `${ bodyMd.trimEnd() }\n\n${ amMd }` : amMd
  } else if (autoMergeParseErr) {
    const amErrMd = `### ${ t(locale, '风险分层自动合并判定 (Auto-Merge Eligibility)', 'Auto-Merge Eligibility') }\n\n${ t(
      locale,
      `> 无法解析 \`.riff/evidence/auto-merge.json\`：${ autoMergeParseErr }`,
      `> Could not parse \`.riff/evidence/auto-merge.json\`: ${ autoMergeParseErr }`,
    ) }\n`
    bodyMd = bodyMd ? `${ bodyMd.trimEnd() }\n\n${ amErrMd }` : amErrMd
  }

  if (verifyPolicySummary?.available) {
    fields.push({
      label: t(locale, '策略与异步审批', 'Policy & Approvals'),
      value: verifyPolicySummary.fieldValue,
      mono: false,
    })
    bodyMd = bodyMd
      ? `${ bodyMd.trimEnd() }\n\n${ verifyPolicySummary.markdown }`
      : verifyPolicySummary.markdown
  }

  if (browserReportMd) {
    bodyMd += browserReportMd
  }

  const paneTitle = verdict
    ? `${ t(locale, '验证状态', 'Verification') }: ${ verdict }`
    : !verifyFile.exists && reviewSummary?.verdict
      ? `${ t(locale, '代码审查', 'Code Review') }: ${ reviewSummary.verdict }`
      : !verifyFile.exists && autoMergeSummary
        ? `${ t(locale, '自动合并判定', 'Auto-Merge') }: ${ autoMergeSummary.decision }`
        : t(locale, '等待首次验证运行', 'Awaiting First Verification Run')
  const paneIcon =
    verdict === 'PASS'
      ? 'check'
      : verdict
        ? 'alert'
        : !verifyFile.exists && reviewSummary?.verdict === 'PASS'
          ? 'check'
          : !verifyFile.exists && reviewSummary?.verdict
            ? 'alert'
            : !verifyFile.exists && autoMergeSummary
              ? autoMergeSummary.eligible
                ? 'check'
                : 'alert'
              : 'play'

  return {
    scope: [target.label],
    title: paneTitle,
    icon: paneIcon,
    badges,
    fields,
    body: bodyMd.slice(0, 19500),
    actions: defaultActions,
  }
}

/**
 * Parse a Unix-seconds, Unix-milliseconds, or ISO-8601 timestamp into epoch milliseconds.
 *
 * @param {unknown} value
 * @returns {number | null}
 */
function parseSwarmTimestampMs(value) {
  if (value === null || value === undefined || typeof value === 'boolean') return null
  if (typeof value === 'number') {
    if (!Number.isFinite(value) || value < 0) return null
    return value >= 1e11 ? value : value * 1000
  }
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    if (/^\d+(?:\.\d+)?$/.test(trimmed)) {
      const num = Number(trimmed)
      if (!Number.isFinite(num) || num < 0) return null
      return num >= 1e11 ? num : num * 1000
    }
    const parsed = Date.parse(trimmed)
    return Number.isFinite(parsed) ? parsed : null
  }
  return null
}

/**
 * Extract the first valid timestamp (in epoch ms) from a message or member object.
 *
 * @param {Record<string, any> | null | undefined} obj
 * @returns {number | null}
 */
function extractSwarmTimestampMs(obj) {
  if (!obj || typeof obj !== 'object') return null
  const keys = [
    'ts',
    'timestamp',
    'created_at',
    'createdAt',
    'updated_at',
    'updatedAt',
    'time',
    'last_activity_ts',
    'lastActivityTs',
    'last_post_ts',
    'lastPostTs',
  ]
  for (const key of keys) {
    if (key in obj) {
      const parsed = parseSwarmTimestampMs(obj[key])
      if (parsed !== null) return parsed
    }
  }
  return null
}

/**
 * Normalize a swarm member name (trim whitespace and strip any leading `@`).
 *
 * @param {unknown} raw
 * @returns {string}
 */
function cleanSwarmName(raw) {
  if (typeof raw !== 'string') return ''
  const trimmed = raw.trim()
  return trimmed.startsWith('@') ? trimmed.slice(1).trim() : trimmed
}

/**
 * Normalize array- or map-shaped swarm roster payloads into a lowercase-keyed Map.
 *
 * @param {any} rawRoster
 * @returns {Map<string, { name: string, state: string, tsMs: number | null }>}
 */
function normalizeSwarmRoster(rawRoster) {
  /** @type {Map<string, { name: string, state: string, tsMs: number | null }>} */
  const roster = new Map()
  if (!rawRoster || typeof rawRoster !== 'object') return roster

  if (Array.isArray(rawRoster)) {
    for (const item of rawRoster) {
      if (!item || typeof item !== 'object') continue
      const name = cleanSwarmName(item.name || item.id || item.agent || item.member)
      if (!name) continue
      const state = String(item.state || item.status || 'waiting').trim().toLowerCase()
      roster.set(name.toLowerCase(), { name, state, tsMs: extractSwarmTimestampMs(item) })
    }
    return roster
  }

  for (const containerKey of ['roster', 'members', 'agents', 'workers']) {
    if (rawRoster[containerKey] && typeof rawRoster[containerKey] === 'object') {
      return normalizeSwarmRoster(rawRoster[containerKey])
    }
  }

  for (const key of Object.keys(rawRoster)) {
    const name = cleanSwarmName(key)
    if (!name) continue
    const val = rawRoster[key]
    if (typeof val === 'string') {
      roster.set(name.toLowerCase(), { name, state: val.trim().toLowerCase(), tsMs: null })
    } else if (val && typeof val === 'object') {
      const state = String(val.state || val.status || 'waiting').trim().toLowerCase()
      roster.set(name.toLowerCase(), { name, state, tsMs: extractSwarmTimestampMs(val) })
    }
  }
  return roster
}

/**
 * Extract ordered unique `@mention` targets from a board message, ignoring email addresses
 * and scoped package names (`@scope/pkg`).
 *
 * @param {string} text
 * @returns {string[]}
 */
function extractSwarmMentions(text) {
  /** @type {string[]} */
  const ordered = []
  /** @type {Set<string>} */
  const seen = new Set()
  if (typeof text !== 'string' || !text) return ordered
  SWARM_MENTION_RE.lastIndex = 0
  let m = SWARM_MENTION_RE.exec(text)
  while (m !== null) {
    const raw = m[1]
    const key = raw.toLowerCase()
    if (!seen.has(key)) {
      seen.add(key)
      ordered.push(raw)
    }
    m = SWARM_MENTION_RE.exec(text)
  }
  return ordered
}

/**
 * Pure, synchronous, zero-token swarm stall evaluator mirroring `scripts/swarm-watchdog.py`.
 * Exported on `exports.evaluateSwarmHealth` for unit tests and usable inside `Riff Host Health`.
 *
 * @param {Record<string, any> | null | undefined} boardState
 * @param {number} [nowMs]
 * @param {number} [stallMs]
 * @returns {{
 *   stalled: boolean,
 *   action: 'noop' | 'nudge',
 *   target: string | null,
 *   headSeq: number,
 *   idleMs: number,
 *   idleSeconds: number,
 *   activeWorkers: string[],
 *   deduplicated: boolean,
 *   reason: string,
 * }}
 */
function evaluateSwarmHealth(boardState, nowMs, stallMs) {
  const effectiveNowMs =
    typeof nowMs === 'number' && Number.isFinite(nowMs) ? nowMs : Date.now()
  const effectiveStallMs =
    typeof stallMs === 'number' && Number.isFinite(stallMs) && stallMs >= 0
      ? stallMs
      : DEFAULT_SWARM_STALL_MS

  if (!boardState || typeof boardState !== 'object') {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq: 0,
      idleMs: 0,
      idleSeconds: 0,
      activeWorkers: [],
      deduplicated: false,
      reason: 'empty board state',
    }
  }

  const rawMessages =
    boardState.messages ?? boardState.board ?? boardState.posts ?? boardState.events ?? []
  const rawRoster =
    boardState.roster ??
    boardState.members ??
    boardState.agents ??
    boardState.workers ??
    (boardState.status && typeof boardState.status === 'object' ? boardState.status : null)

  const roster = normalizeSwarmRoster(rawRoster)

  /** @type {{ seq: number, sender: string, text: string, tsMs: number | null, order: number }[]} */
  const messages = []
  if (Array.isArray(rawMessages)) {
    for (let i = 0; i < rawMessages.length; i += 1) {
      const item = rawMessages[i]
      if (!item || typeof item !== 'object') continue
      const rawSeq = item.seq ?? item.sequence ?? item.id ?? i + 1
      const seqNum = Number(rawSeq)
      const seq = Number.isFinite(seqNum) ? Math.floor(seqNum) : i + 1
      const sender = cleanSwarmName(item.sender || item.author || item.from || item.agent || '')
      const rawText = item.text ?? item.body ?? item.content ?? item.message ?? ''
      messages.push({
        seq,
        sender,
        text: String(rawText ?? ''),
        tsMs: extractSwarmTimestampMs(item),
        order: i,
      })
    }
  }
  messages.sort((a, b) => (a.seq !== b.seq ? a.seq - b.seq : a.order - b.order))

  const headSeqRaw = messages.length > 0 ? messages[messages.length - 1].seq : Number(boardState.headSeq ?? boardState.head_seq ?? 0)
  const headSeq = Number.isFinite(headSeqRaw) ? Math.floor(headSeqRaw) : 0

  /** @type {number[]} */
  const timestamps = []
  const topTs = extractSwarmTimestampMs(boardState)
  if (topTs !== null) timestamps.push(topTs)
  for (const msg of messages) {
    if (msg.tsMs !== null) timestamps.push(msg.tsMs)
  }
  for (const member of roster.values()) {
    if (member.tsMs !== null) timestamps.push(member.tsMs)
  }

  let lastActivityMs = null
  for (const ts of timestamps) {
    if (lastActivityMs === null || ts > lastActivityMs) lastActivityMs = ts
  }

  const idleMs = lastActivityMs !== null ? Math.max(0, effectiveNowMs - lastActivityMs) : 0
  const idleSeconds = Math.floor(idleMs / 1000)

  /** @type {string[]} */
  const activeWorkers = []
  for (const member of roster.values()) {
    if (SWARM_ACTIVE_STATES.has(member.state)) activeWorkers.push(member.name)
  }
  activeWorkers.sort()

  if (activeWorkers.length > 0) {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq,
      idleMs,
      idleSeconds,
      activeWorkers,
      deduplicated: false,
      reason: `active working member(s): ${ activeWorkers.join(', ') }`,
    }
  }

  const swarmStatus = typeof boardState.status === 'string' ? boardState.status.trim().toLowerCase() : ''
  if (boardState.completed === true || boardState.done === true || SWARM_DONE_STATES.has(swarmStatus)) {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq,
      idleMs,
      idleSeconds,
      activeWorkers: [],
      deduplicated: false,
      reason: 'swarm marked completed',
    }
  }

  if (messages.length === 0) {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq,
      idleMs,
      idleSeconds,
      activeWorkers: [],
      deduplicated: false,
      reason: 'empty board (no messages)',
    }
  }

  const lastMsg = messages[messages.length - 1]
  if (SWARM_LEADING_DONE_RE.test(lastMsg.text)) {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq,
      idleMs,
      idleSeconds,
      activeWorkers: [],
      deduplicated: false,
      reason: `last board message #${ headSeq } is marked [done]`,
    }
  }

  if (lastActivityMs === null) {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq,
      idleMs: 0,
      idleSeconds: 0,
      activeWorkers: [],
      deduplicated: false,
      reason: 'no activity timestamp available',
    }
  }

  if (idleMs < effectiveStallMs) {
    return {
      stalled: false,
      action: 'noop',
      target: null,
      headSeq,
      idleMs,
      idleSeconds,
      activeWorkers: [],
      deduplicated: false,
      reason: `idle ${ idleSeconds }s below stall threshold ${ Math.floor(effectiveStallMs / 1000) }s`,
    }
  }

  let target = '@coordinator'
  let targetDetail = 'all workers idle with no unanswered worker @mention; coordinator can unstick'
  const senderKey = lastMsg.sender.toLowerCase()
  const mentions = extractSwarmMentions(lastMsg.text)

  for (const rawMention of mentions) {
    const key = rawMention.toLowerCase()
    if (key === 'all' || (senderKey && key === senderKey)) continue
    if (key === 'coordinator') {
      target = '@coordinator'
      targetDetail = 'last post addressed @coordinator and went unanswered'
      break
    }
    if (roster.size > 0) {
      const member = roster.get(key)
      if (!member || SWARM_KILLED_STATES.has(member.state)) continue
      target = `@${ member.name }`
      targetDetail = `unanswered @mention to @${ member.name }`
      break
    }
    target = `@${ rawMention }`
    targetDetail = `unanswered @mention to @${ rawMention }`
    break
  }

  const rawLastNudged = boardState.lastNudgedSeq ?? boardState.last_nudged_seq
  const lastNudgedSeq =
    typeof rawLastNudged === 'number' && Number.isFinite(rawLastNudged) ? Math.floor(rawLastNudged) : null

  if (lastNudgedSeq !== null && lastNudgedSeq === headSeq) {
    return {
      stalled: true,
      action: 'noop',
      target,
      headSeq,
      idleMs,
      idleSeconds,
      activeWorkers: [],
      deduplicated: true,
      reason: `already nudged ${ target } for seq #${ headSeq } (deduplicated)`,
    }
  }

  return {
    stalled: true,
    action: 'nudge',
    target,
    headSeq,
    idleMs,
    idleSeconds,
    activeWorkers: [],
    deduplicated: false,
    reason: `stalled ${ idleSeconds }s at seq #${ headSeq } (${ targetDetail })`,
  }
}

exports.evaluateSwarmHealth = evaluateSwarmHealth

/**
 * Parse `riff doctor` text output for session-hygiene / context-bloat signals and review-mode hints.
 *
 * @param {string} doctorOutput
 * @returns {{
 *   bloatWarnings: string[],
 *   hasBloatRisk: boolean,
 *   reviewMode: string | null,
 * }}
 */
function parseDoctorDiagnostics(doctorOutput) {
  /** @type {string[]} */
  const bloatWarnings = []
  /** @type {string | null} */
  let reviewMode = null

  if (typeof doctorOutput !== 'string' || !doctorOutput.trim()) {
    return { bloatWarnings, hasBloatRisk: false, reviewMode }
  }

  const lines = doctorOutput.split(/\r?\n/)
  for (const rawLine of lines) {
    const line = rawLine.trim()
    if (!line) continue
    const lower = line.toLowerCase()
    const isOk = /^\[ok\s*\]/i.test(line)

    if (lower.includes('skill_duplicates') && !isOk && !lower.includes('no duplicate')) {
      bloatWarnings.push(line)
    } else if (lower.includes('prompt_shadowing') && !isOk && !lower.includes('no stray')) {
      bloatWarnings.push(line)
    } else if (lower.includes('hook_duplicates') && !isOk && !lower.includes('no duplicate')) {
      bloatWarnings.push(line)
    } else if (lower.includes('provider_health') && !isOk && lower.includes('cooldown') && !lower.includes('no active')) {
      bloatWarnings.push(line)
    }

    if (reviewMode === null) {
      const modeMatch = line.match(/(?:verify\.review\.mode|review_mode|review\.mode)\s*[:=]\s*(off|advisory|enforce)\b/i)
      if (modeMatch) {
        reviewMode = modeMatch[1].toLowerCase()
      }
    }
  }

  return {
    bloatWarnings,
    hasBloatRisk: bloatWarnings.length > 0,
    reviewMode,
  }
}

exports.parseDoctorDiagnostics = parseDoctorDiagnostics

/**
 * Render the `health` view shown on the plugin's page in Settings / Marketplace.
 *
 * @param {import('@kettuai/plugin-api').ViewRequest} req
 * @returns {Promise<import('@kettuai/plugin-api').DetailViewData>}
 */
async function buildHealthPage(req) {
  const locale = req.locale
  const riffBin = await resolveRiffBin()
  const verRes = await kettu
    .call('process.run', { command: riffBin, args: ['--version'], timeoutMs: 10000 })
    .catch((err) => ({ exitCode: null, stdout: '', stderr: String(err?.message || err), timedOut: false }))

  if (verRes.exitCode !== 0) {
    return {
      title: t(locale, '未在本机找到 riff 可执行文件', 'Riff Binary Not Found on This Host'),
      subtitle: t(
        locale,
        `尝试执行 "${ riffBin } --version" 失败。请将单文件静态二进制安装至 PATH（如 /usr/local/bin/riff 或 ~/.local/bin/riff），或在插件设置中填写绝对路径。`,
        `Could not execute "${ riffBin } --version". Install the riff binary on PATH (e.g. /usr/local/bin/riff or ~/.local/bin/riff) or set its full path in plugin settings.`,
      ),
      icon: 'alert',
      badges: [{ text: t(locale, '缺失 CLI', 'Missing CLI'), tone: 'danger' }],
      fields: [
        { label: 'Command', value: riffBin, mono: true },
        { label: 'Detail', value: (verRes.stderr || verRes.stdout || 'spawn failed').trim().slice(0, 400), mono: true },
      ],
      actions: [{ id: 'refresh-health', label: t(locale, '重新检测', 'Re-check'), icon: 'reload', primary: true }],
    }
  }

  const versionLine = verRes.stdout.trim() || 'riff'
  const target = resolveTargetPlace(req.context)

  const [docRes, localVerifyFile, reviewFile, swarmBoardFile, verifyStatusRes, policyStatusRes, autoMergeFile] =
    await Promise.all([
      kettu
        .call('process.run', { command: riffBin, args: ['doctor'], timeoutMs: 15000 })
        .catch((err) => ({ exitCode: 1, stdout: '', stderr: String(err?.message || err), timedOut: false })),
      target ? readFilePaginated(target.place, '.riff/verify.toml', READ_CHUNK_BYTES) : Promise.resolve(null),
      target ? readFilePaginated(target.place, '.riff/evidence/review.json', MAX_RECEIPT_BYTES) : Promise.resolve(null),
      target ? readFilePaginated(target.place, '.riff/swarm-board.json', READ_CHUNK_BYTES) : Promise.resolve(null),
      target
        ? kettu
            .call(
              'process.run',
              Object.assign({}, target.place, {
                command: riffBin,
                args: ['verify', 'status', '--json'],
                timeoutMs: 5000,
              }),
            )
            .catch(() => null)
        : Promise.resolve(null),
      kettu
        .call('process.run', {
          command: riffBin,
          args: ['policy', 'status', '--json'],
          timeoutMs: 5000,
        })
        .catch(() => null),
      target
        ? readFilePaginated(target.place, '.riff/evidence/auto-merge.json', READ_CHUNK_BYTES)
        : Promise.resolve(null),
    ])

  const ok = docRes.exitCode === 0
  const doctorOutput = ((docRes.stdout || '') + (docRes.stderr ? `\n${ docRes.stderr }` : '')).trim()
  const doctorDiag = parseDoctorDiagnostics(doctorOutput)

  /** @type {Record<string, any> | null} */
  let verifyStatus = null
  if (
    verifyStatusRes &&
    (verifyStatusRes.exitCode === 0 || verifyStatusRes.exitCode === 1) &&
    typeof verifyStatusRes.stdout === 'string'
  ) {
    const trimmed = verifyStatusRes.stdout.trim()
    if (trimmed.startsWith('{')) {
      try {
        const parsed = JSON.parse(trimmed)
        if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
          verifyStatus = parsed
        }
      } catch {
        // Ignore non-JSON output from older binaries or mock harnesses.
      }
    }
  }

  /** @type {ReturnType<typeof summarizeReviewReceipt> | null} */
  let reviewSummary = null
  if (reviewFile?.exists && reviewFile.text && !reviewFile.truncated) {
    try {
      const parsedReview = JSON.parse(reviewFile.text)
      if (parsedReview && typeof parsedReview === 'object' && !Array.isArray(parsedReview)) {
        reviewSummary = summarizeReviewReceipt(parsedReview)
      }
    } catch {
      // Ignore corrupt optional review.json inside health view.
    }
  }

  /** @type {Record<string, any> | null} */
  let swarmBoard = null
  const paramBoard = /** @type {any} */ (req.params)?.swarmBoard ?? /** @type {any} */ (req.context)?.swarmBoard
  if (paramBoard && typeof paramBoard === 'object') {
    swarmBoard = paramBoard
  } else if (swarmBoardFile?.exists && swarmBoardFile.text && !swarmBoardFile.truncated) {
    try {
      const parsedBoard = JSON.parse(swarmBoardFile.text)
      if (parsedBoard && typeof parsedBoard === 'object') swarmBoard = parsedBoard
    } catch {
      // Ignore corrupt optional swarm-board.json.
    }
  }

  const swarmNowMs =
    typeof (/** @type {any} */ (req.params)?.nowMs) === 'number'
      ? /** @type {any} */ (req.params).nowMs
      : undefined
  const swarmStallMs =
    typeof (/** @type {any} */ (req.params)?.stallMs) === 'number'
      ? /** @type {any} */ (req.params).stallMs
      : undefined
  const swarmHealth = swarmBoard ? evaluateSwarmHealth(swarmBoard, swarmNowMs, swarmStallMs) : null

  const policyNowSecs =
    typeof (/** @type {any} */ (req.params)?.nowSecs) === 'number'
      ? /** @type {any} */ (req.params).nowSecs
      : typeof swarmNowMs === 'number'
        ? Math.floor(swarmNowMs / 1000)
        : undefined
  /** @type {ReturnType<typeof summarizePolicyApprovals> | null} */
  let policySummary = null
  const paramPolicyStatus = /** @type {any} */ (req.params)?.policyStatus ?? null
  if (paramPolicyStatus !== null && paramPolicyStatus !== undefined) {
    const parsed = summarizePolicyApprovals(paramPolicyStatus, locale, policyNowSecs)
    if (parsed.available) policySummary = parsed
  } else if (
    policyStatusRes &&
    (policyStatusRes.exitCode === 0 || policyStatusRes.exitCode === 1) &&
    typeof policyStatusRes.stdout === 'string'
  ) {
    const trimmed = policyStatusRes.stdout.trim()
    if (trimmed.startsWith('{')) {
      const parsed = summarizePolicyApprovals(trimmed, locale, policyNowSecs)
      if (parsed.available) policySummary = parsed
    }
  }

  /** @type {ReturnType<typeof summarizeAutoMergeReceipt> | null} */
  let healthAutoMerge = null
  if (autoMergeFile?.exists && autoMergeFile.text && !autoMergeFile.truncated) {
    try {
      const parsedAutoMerge = JSON.parse(autoMergeFile.text)
      if (parsedAutoMerge && typeof parsedAutoMerge === 'object' && !Array.isArray(parsedAutoMerge)) {
        healthAutoMerge = summarizeAutoMergeReceipt(parsedAutoMerge)
      }
    } catch {
      // Ignore corrupt optional auto-merge.json inside health view.
    }
  }

  // Determine workspace harness readiness (Local `.riff/verify.toml` vs Host Vault vs SiblingMain).
  /** @type {string | null} */
  let harnessLabel = null
  /** @type {'success' | 'info' | 'warning' | 'neutral'} */
  let harnessTone = 'neutral'
  if (verifyStatus && typeof verifyStatus.harnessPresent === 'boolean') {
    if (verifyStatus.harnessPresent) {
      const src = String(verifyStatus.harnessSource || (localVerifyFile?.exists ? 'local' : 'vault')).toLowerCase()
      const trusted = verifyStatus.harnessTrusted !== false
      const srcText =
        src === 'vault'
          ? t(locale, 'Host Vault ($RIFF_HOME/harnesses)', 'Host Vault ($RIFF_HOME/harnesses)')
          : src === 'sibling_main'
            ? t(locale, '主工作树继承 (SiblingMain)', 'SiblingMain checkout')
            : t(locale, '本地 (.riff/verify.toml)', 'Local (.riff/verify.toml)')
      harnessLabel = trusted
        ? t(locale, `${ srcText } · 已信任`, `${ srcText } (trusted)`)
        : t(locale, `${ srcText } · 未信任 (运行 riff verify trust)`, `${ srcText } (untrusted — run riff verify trust)`)
      harnessTone = trusted ? 'success' : 'warning'
    } else {
      harnessLabel = t(
        locale,
        '未配置（可运行 riff verify init 或 riff verify vault init）',
        'Not configured (run riff verify init or riff verify vault init)',
      )
      harnessTone = 'neutral'
    }
  } else if (target) {
    if (localVerifyFile?.exists) {
      harnessLabel = t(locale, '本地 (.riff/verify.toml)', 'Local (.riff/verify.toml)')
      harnessTone = 'info'
    } else {
      harnessLabel = t(
        locale,
        '未检测到本地 .riff/verify.toml（Vault 状态需运行 riff verify status）',
        'No local .riff/verify.toml (run riff verify status to check Host Vault)',
      )
      harnessTone = 'neutral'
    }
  }

  // Surface `verify.review.mode` readiness (`off` default | `advisory` | `enforce`).
  const rawReviewMode =
    verifyStatus?.reviewMode ??
    verifyStatus?.review?.mode ??
    doctorDiag.reviewMode ??
    /** @type {any} */ (req.params)?.reviewMode ??
    null
  const detectedReviewMode =
    typeof rawReviewMode === 'string' && rawReviewMode.trim() ? rawReviewMode.trim().toLowerCase() : null
  let reviewModeField = detectedReviewMode
    ? detectedReviewMode === 'off'
      ? t(locale, 'off（默认；高风险改动可按需执行 riff verify review）', 'off (default; run riff verify review on demand)')
      : detectedReviewMode
    : t(
        locale,
        '默认 off（可在 $RIFF_HOME/config.json 配置 verify.review.mode = advisory | enforce）',
        'default: off (set verify.review.mode = advisory | enforce in $RIFF_HOME/config.json)',
      )
  if (reviewSummary?.verdict) {
    const rSuffix = reviewSummary.round !== null ? ` R${ reviewSummary.round }` : ''
    reviewModeField += ` · review.json: ${ reviewSummary.verdict }${ rSuffix }`
  }

  /** @type {import('@kettuai/plugin-api').ViewBadge[]} */
  const badges = [
    {
      text: ok ? t(locale, '本机就绪', 'Ready') : t(locale, '有诊断提示', 'Needs attention'),
      tone: ok ? 'success' : 'warning',
    },
    {
      text: protectDefaultBranch
        ? t(locale, '主干保护已开启', 'Branch guard ON')
        : t(locale, '主干保护已关闭', 'Branch guard OFF'),
      tone: protectDefaultBranch ? 'info' : 'neutral',
    },
  ]

  if (doctorDiag.hasBloatRisk) {
    badges.push({
      text: t(
        locale,
        `上下文膨胀风险 (${ doctorDiag.bloatWarnings.length })`,
        `Context bloat risk (${ doctorDiag.bloatWarnings.length })`,
      ),
      tone: 'warning',
    })
  }
  if (harnessLabel && harnessTone === 'success') {
    const isVault = String(verifyStatus?.harnessSource || '').toLowerCase() === 'vault'
    badges.push({
      text: isVault ? t(locale, 'Vault 验证基建就绪', 'Vault harness active') : t(locale, '验证基建就绪', 'Verify harness active'),
      tone: 'info',
    })
  } else if (harnessLabel && harnessTone === 'warning') {
    badges.push({
      text: t(locale, '验证基建待信任', 'Harness untrusted'),
      tone: 'warning',
    })
  }
  if (detectedReviewMode && detectedReviewMode !== 'off') {
    badges.push({
      text: `review.mode=${ detectedReviewMode }`,
      tone: detectedReviewMode === 'enforce' ? 'info' : 'neutral',
    })
  }
  if (swarmHealth) {
    if (swarmHealth.action === 'nudge') {
      badges.push({
        text: t(locale, `Swarm 停滞 → ${ swarmHealth.target }`, `Swarm stalled -> ${ swarmHealth.target }`),
        tone: 'warning',
      })
    } else if (swarmHealth.deduplicated) {
      badges.push({
        text: t(locale, `Swarm 停滞（已提醒 #${ swarmHealth.headSeq }）`, `Swarm stalled (deduped #${ swarmHealth.headSeq })`),
        tone: 'neutral',
      })
    } else {
      badges.push({
        text: t(locale, 'Swarm 正常', 'Swarm healthy'),
        tone: 'success',
      })
    }
  }
  if (policySummary) {
    for (const b of policySummary.badges) badges.push(b)
  }
  if (healthAutoMerge) {
    badges.push(formatAutoMergeDisplay(healthAutoMerge, locale).badge)
  }

  /** @type {{ label: string, value: string, mono?: boolean }[]} */
  const fields = [
    { label: 'Binary', value: riffBin, mono: true },
    { label: 'Version', value: versionLine, mono: true },
  ]
  if (harnessLabel) {
    fields.push({
      label: t(locale, '验证基建 (Harness)', 'Verify Harness'),
      value: harnessLabel,
      mono: false,
    })
  }
  fields.push({
    label: t(locale, '审查门禁 (verify.review.mode)', 'Review Mode (verify.review.mode)'),
    value: reviewModeField,
    mono: false,
  })
  if (swarmHealth) {
    fields.push({
      label: t(locale, 'Swarm 看门狗', 'Swarm Watchdog'),
      value:
        swarmHealth.action === 'nudge'
          ? `${ swarmHealth.target } · ${ swarmHealth.reason }`
          : swarmHealth.reason,
      mono: true,
    })
  }
  if (policySummary) {
    fields.push({
      label: t(locale, '策略与异步审批', 'Policy & Approvals'),
      value: policySummary.fieldValue,
      mono: false,
    })
  }
  if (healthAutoMerge) {
    fields.push({
      label: t(locale, '自动合并判定', 'Auto-Merge'),
      value: formatAutoMergeDisplay(healthAutoMerge, locale).fieldValue,
      mono: true,
    })
  }

  const sections = []
  if (doctorOutput) {
    sections.push(`### \`riff doctor\`\n\n\`\`\`text\n${ doctorOutput.slice(0, 12000) }\n\`\`\``)
  } else {
    sections.push(t(locale, '`riff doctor` 检查通过。', '`riff doctor` completed with no warnings.'))
  }
  if (policySummary && policySummary.markdown) {
    sections.push(policySummary.markdown)
  }

  const hygieneLines = []
  if (doctorDiag.hasBloatRisk) {
    hygieneLines.push(
      t(
        locale,
        '- **检测到上下文/钩子膨胀告警（请优先清理）：**',
        '- **Detected context/hook bloat warnings (clean up first):**',
      ),
    )
    for (const w of doctorDiag.bloatWarnings.slice(0, 6)) {
      hygieneLines.push(`  - \`${ w.slice(0, 180) }\``)
    }
  } else {
    hygieneLines.push(
      t(
        locale,
        '- **宿主机上下文清洁：** `riff doctor` 未发现重复加载的 Skills、影子提示词或重复 Stop 钩子。',
        '- **Host context hygiene clean:** `riff doctor` found no duplicate skills, shadowed global prompts, or duplicate Stop hooks.',
      ),
    )
  }
  hygieneLines.push(
    t(
      locale,
      '- **避免长会话上下文膨胀：** 切换独立任务或在长工具循环后开启新会话/主动压缩，防止历史工具日志稀释指令遵循度。',
      '- **Prevent session context bloat:** Start a fresh session or compact between unrelated tasks and long tool loops so stale tool logs do not dilute instructions.',
    ),
  )
  hygieneLines.push(
    t(
      locale,
      '- **按复杂度匹配模型与免 Token 看门狗：** 小改动（<~100 LOC、1–2 文件）单会话直出免拆 Swarm；停滞检测使用确定性零 Token 看门狗（`scripts/swarm-watchdog.py` / `evaluateSwarmHealth`）替代定时 LLM 轮询。',
      '- **Match model tier & zero-token watchdog:** Fast-path small localized edits (<~100 LOC, 1–2 files) in one session; use deterministic zero-token stall detection (`scripts/swarm-watchdog.py` / `evaluateSwarmHealth`) instead of periodic LLM polling.',
    ),
  )
  hygieneLines.push(
    t(
      locale,
      '- **审查门禁就绪 (`verify.review.mode`)：** 默认 `off`（零误杀开销）；高风险仓库可在 `$RIFF_HOME/config.json` 启用 `advisory` 或 `enforce` 并配合本地 `.riff/verify.toml` 或 Host Vault 基建。',
      '- **Review gate readiness (`verify.review.mode`):** Defaults to `off` (zero false-reject drag); enable `advisory` or `enforce` in `$RIFF_HOME/config.json` alongside local `.riff/verify.toml` or Host Vault harnesses.',
    ),
  )

  sections.push(
    `### ${ t(locale, '会话卫生、基建与看门狗建议', 'Session Hygiene, Harness & Watchdog Guidance') }\n\n${ hygieneLines.join('\n') }`,
  )

  return {
    title: versionLine,
    icon: ok ? 'check' : 'info',
    badges,
    fields,
    body: sections.join('\n\n').slice(0, 19500),
    actions: [{ id: 'refresh-health', label: t(locale, '重新运行诊断', 'Run Doctor Again'), icon: 'reload', primary: true }],
  }
}

kettu.on('view.data', async (req) => {
  if (req.view === 'verify') return buildVerifyPane(req)
  if (req.view === 'health') return buildHealthPage(req)
})

kettu.on('view.action', async (req) => {
  const locale = req.locale
  if (req.view === 'health' && req.action === 'refresh-health') {
    return { notice: t(locale, '已刷新本机诊断状态', 'Refreshed host diagnostics') }
  }
  if (req.view !== 'verify') return

  const target = resolveTargetPlace(req.context)
  if (!target) {
    return { error: t(locale, '请先打开一个项目会话', 'Open a project session first') }
  }

  const riffBin = await resolveRiffBin()
  /** @type {string[] | null} */
  let args = null
  if (req.action === 'run-fast') {
    args = ['verify', 'run']
  } else if (req.action === 'run-full') {
    args = ['verify', 'run', '--full']
  } else if (req.action === 'run-headed') {
    args = ['verify', 'run', '--full', '--headed']
  } else if (req.action === 'check-status') {
    args = ['verify', 'status']
  }
  if (!args) {
    return { error: `Unknown action: ${ req.action }` }
  }

  const runOpts = Object.assign({}, target.place, {
    command: riffBin,
    args,
    timeoutMs: 110000,
  })

  const res = await kettu.call('process.run', runOpts).catch((err) => ({
    exitCode: null,
    timedOut: false,
    stdout: '',
    stderr: String(err?.message || err),
  }))

  await kettu.call('views.refresh', { view: 'verify' }).catch(() => {})

  if (res.timedOut) {
    return {
      error: t(
        locale,
        '验证运行超过面板 110s 时限；请在会话中使用 /audit-web 或终端运行长耗时全量巡检。',
        'Verification exceeded the 110s panel action limit; run `/audit-web` in the session for longer full-site audits.',
      ),
    }
  }
  if (res.exitCode !== 0) {
    const tail = ((res.stderr || '') + '\n' + (res.stdout || '')).trim().slice(-240)
    return {
      error: tail || t(locale, `riff 退出码 ${ res.exitCode }`, `riff exited with code ${ res.exitCode }`),
    }
  }

  const firstLine = (res.stdout || '').trim().split(/\r?\n/)[0] || 'OK'
  return { notice: firstLine.slice(0, 160) }
})

kettu.on('action.run', (req) => {
  if (req.action === 'open-verify') {
    return { open: { view: 'verify' } }
  }
})
