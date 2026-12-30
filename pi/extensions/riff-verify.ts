/**
 * riff verification, acceptance contracts, and delivery gate extension for pi.
 *
 * Exposes `verify_run`, `verify_status`, and `contract_check` as first-class
 * tools, and wires pi's `agent_before_settle` boundary to `riff verify gate
 * --stage stop` so an agent run with `.riff/verify.toml` or `.riff/contract.toml`
 * cannot settle before producing a fresh diff-bound PASS receipt (bounded by
 * riff's per-session/per-digest circuit breaker).
 */
import { Type } from "typebox";
import type {
  ExecResult,
  ExtensionAPI,
  ExtensionToolContext,
} from "@earendil-works/pi-coding-agent";

interface GateResponse {
  decision?: string;
  reason?: string;
  warning?: string;
}

interface PolicyCheckResponse {
  decision?: string;
  policyPresent?: boolean;
  approvalRequired?: boolean;
  consumed?: boolean;
  reason?: string;
}

interface WorkspaceStatusSnapshot {
  workspaceRoot?: string;
  workspaceDigest?: string;
  changedPathCount?: number;
}

const WRITE_TOOL_NAMES = new Set([
  "write",
  "edit",
  "multi_edit",
  "multiedit",
  "write_file",
  "edit_file",
  "apply_patch",
  "notebook_edit",
  "notebookedit",
  "replace_file_content",
  "multi_replace_file_content",
  "write_to_file",
]);

const READ_TOOL_NAMES = new Set(["read", "read_file", "view_file"]);

const PATH_INPUT_KEYS = [
  "path",
  "file_path",
  "filePath",
  "Path",
  "TargetFile",
  "target_file",
  "notebook_path",
] as const;

interface SkillReadRef {
  skill: string;
  reference?: string;
}

function isValidSkillSlug(raw: string): boolean {
  return /^[a-z0-9][a-z0-9-]{0,63}$/.test(raw);
}

function isValidRefFilename(raw: string): boolean {
  return (
    raw.length > 0 &&
    raw.length <= 80 &&
    !raw.includes("..") &&
    raw.endsWith(".md") &&
    /^[A-Za-z0-9._-]+$/.test(raw)
  );
}

function expandSimpleBraces(token: string, maxItems = 16): string[] {
  const open = token.indexOf("{");
  if (open < 0) return [token];
  const close = token.indexOf("}", open + 1);
  if (close < 0) return [token];
  const body = token.slice(open + 1, close);
  if (!body.includes(",") || body.includes("{")) return [token];
  const prefix = token.slice(0, open);
  const suffix = token.slice(close + 1);
  return body
    .split(",")
    .slice(0, maxItems)
    .map((part) => `${prefix}${part.trim()}${suffix}`);
}

function extractSkillReads(text: string): SkillReadRef[] {
  if (!text.includes("skills/") && !text.includes("skills\\")) return [];
  const normalized = text.replace(/\\/g, "/");
  const seen = new Set<string>();
  const found: SkillReadRef[] = [];

  for (const rawToken of normalized.split(/[\s"';|&()<>]+/)) {
    if (!rawToken.includes("skills/")) continue;
    for (const token of expandSimpleBraces(rawToken)) {
      let searchFrom = 0;
      while (true) {
        const idx = token.indexOf("skills/", searchFrom);
        if (idx < 0) break;
        const validBoundary =
          idx === 0 || ["/", "=", ":", ",", "["].includes(token[idx - 1]);
        searchFrom = idx + "skills/".length;
        if (!validBoundary) continue;
        const parts = token.slice(searchFrom).split("/");
        const skill = parts[0];
        const next = (parts[1] ?? "").replace(/[,.:)]+$/, "");
        if (!skill || !isValidSkillSlug(skill)) continue;
        if (next === "SKILL.md") {
          const key = `${skill}:`;
          if (!seen.has(key)) {
            seen.add(key);
            found.push({ skill });
          }
        } else if (next === "references" && parts[2]) {
          const refFile = parts[2].replace(/[,:)]+$/, "");
          if (isValidRefFilename(refFile)) {
            const key = `${skill}:${refFile}`;
            if (!seen.has(key)) {
              seen.add(key);
              found.push({ skill, reference: refFile });
            }
          }
        }
      }
    }
  }
  return found;
}

function extractTouchedPath(input?: Record<string, unknown>): string | undefined {
  if (!input) return undefined;
  for (const key of PATH_INPUT_KEYS) {
    const val = input[key];
    if (typeof val === "string") {
      const trimmed = val.trim();
      if (trimmed.length > 0) return trimmed;
    }
  }
  return undefined;
}

function isAbsolutePath(p: string): boolean {
  return p.startsWith("/") || /^[A-Za-z]:[\\/]/.test(p);
}

function normalizePath(raw: string): string {
  const unified = raw.replace(/\\/g, "/");
  let prefix = "";
  let rest = unified;
  const drive = /^[A-Za-z]:\//.exec(unified);
  if (drive) {
    prefix = drive[0].toLowerCase();
    rest = unified.slice(3);
  } else if (unified.startsWith("/")) {
    prefix = "/";
    rest = unified.slice(1);
  }

  const stack: string[] = [];
  for (const part of rest.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (stack.length > 0 && stack[stack.length - 1] !== "..") {
        stack.pop();
      } else if (!prefix) {
        stack.push("..");
      }
    } else {
      stack.push(part);
    }
  }

  const joined = stack.join("/");
  if (!prefix) return joined || ".";
  return joined ? `${prefix}${joined}` : prefix;
}

function resolveTargetPath(baseDir: string, targetPath: string): string {
  if (isAbsolutePath(targetPath)) {
    return normalizePath(targetPath);
  }
  return normalizePath(`${baseDir}/${targetPath}`);
}

function isPathInsideDir(resolvedPath: string, dirPath: string): boolean {
  const normDir = normalizePath(dirPath);
  if (resolvedPath === normDir) return true;
  if (normDir === "/" || /^[a-z]:\/$/.test(normDir)) {
    return resolvedPath.startsWith(normDir);
  }
  return resolvedPath.startsWith(`${normDir}/`);
}

function isTargetInsideWorkspace(
  targetPath: string,
  cwd: string,
  workspaceRoot?: string,
): boolean {
  const resolved = resolveTargetPath(cwd, targetPath);
  if (isPathInsideDir(resolved, cwd)) return true;
  if (workspaceRoot && isPathInsideDir(resolved, workspaceRoot)) return true;
  return false;
}

async function fetchWorkspaceStatus(
  pi: ExtensionAPI,
  cwd: string,
): Promise<WorkspaceStatusSnapshot | undefined> {
  try {
    const result = await pi.exec("riff", ["verify", "status", "--cwd", cwd, "--json"], {
      timeout: 10_000,
      signal: undefined,
    });
    const raw = result.stdout.trim();
    if (!raw) return undefined;
    const parsed = JSON.parse(raw) as WorkspaceStatusSnapshot;
    if (typeof parsed.workspaceDigest !== "string" || !parsed.workspaceDigest) {
      return undefined;
    }
    return parsed;
  } catch {
    return undefined;
  }
}

const READ_ONLY_BINS = new Set([
  "grep",
  "egrep",
  "fgrep",
  "ls",
  "ll",
  "la",
  "cat",
  "head",
  "tail",
  "wc",
  "pwd",
  "which",
  "type",
  "file",
  "stat",
  "readlink",
  "realpath",
  "basename",
  "dirname",
  "echo",
  "printf",
  "true",
  "false",
  "test",
  "[",
  "cut",
  "tr",
  "nl",
  "du",
  "df",
  "free",
  "uname",
  "whoami",
  "id",
  "printenv",
  "ps",
  "pgrep",
]);

const READ_ONLY_GIT_SUBS = new Set([
  "status",
  "diff",
  "log",
  "show",
  "rev-parse",
  "ls-files",
  "blame",
  "describe",
  "shortlog",
  "grep",
  "cat-file",
  "merge-base",
]);

const FIND_UNSAFE_FLAGS = new Set([
  "-delete",
  "-exec",
  "-execdir",
  "-ok",
  "-okdir",
  "-fprint",
  "-fprint0",
  "-fprintf",
  "-fls",
]);

function hasRiffOutFlag(args: string[]): boolean {
  return args.some(
    (a) => a === "--out" || a.startsWith("--out=") || a === "-o" || a.startsWith("-o"),
  );
}

function isReadOnlyRiffCommand(args: string[]): boolean {
  const sub = args[0];
  if (!sub) return true;
  const rest = args.slice(1);
  if (
    sub === "doctor" ||
    sub === "version" ||
    sub === "--version" ||
    sub === "-V" ||
    sub === "--help" ||
    sub === "-h"
  ) {
    return true;
  }
  if (sub === "policy") {
    return rest[0] === "status" || rest[0] === "--help" || rest[0] === "-h";
  }
  if (sub === "verify") {
    return (
      (rest[0] === "status" ||
        rest[0] === "bundle" ||
        rest[0] === "--help" ||
        rest[0] === "-h") &&
      !hasRiffOutFlag(rest)
    );
  }
  if (sub === "contract") {
    return rest[0] === "--help" || rest[0] === "-h";
  }
  if (sub === "insights") {
    return !rest.includes("export") && !hasRiffOutFlag(rest);
  }
  if (sub === "web") {
    return (
      rest[0] !== "reset" &&
      !rest.some((a) => a === "--save" || a.startsWith("--save=")) &&
      !hasRiffOutFlag(rest)
    );
  }
  return false;
}

function hasRgUnsafeFlag(args: string[]): boolean {
  for (const a of args) {
    if (a === "--") break;
    if (
      a === "--pre" ||
      a.startsWith("--pre=") ||
      a === "--pre-glob" ||
      a.startsWith("--pre-glob=")
    ) {
      return true;
    }
  }
  return false;
}

function hasTreeUnsafeFlag(args: string[]): boolean {
  for (const a of args) {
    if (a === "--") break;
    if (a === "-o" || a.startsWith("-o") || a === "--output" || a.startsWith("--output=")) {
      return true;
    }
    if (a.startsWith("-") && !a.startsWith("--") && a.length > 1) {
      for (let k = 1; k < a.length; k += 1) {
        const ch = a[k];
        if (ch === "o") return true;
        if (ch === "L" || ch === "P" || ch === "I" || ch === "T" || ch === "H") break;
      }
    }
  }
  return false;
}

function hasSortUnsafeFlag(args: string[]): boolean {
  for (const a of args) {
    if (a === "--") break;
    if (
      a === "-o" ||
      a.startsWith("-o") ||
      a === "--output" ||
      a.startsWith("--output=") ||
      a === "--compress-program" ||
      a.startsWith("--compress-program=")
    ) {
      return true;
    }
    if (a.startsWith("-") && !a.startsWith("--") && a.length > 1) {
      for (let k = 1; k < a.length; k += 1) {
        const ch = a[k];
        if (ch === "o") return true;
        if (ch === "k" || ch === "t" || ch === "T" || ch === "S") break;
      }
    }
  }
  return false;
}

function hasFdUnsafeFlag(args: string[]): boolean {
  for (const a of args) {
    if (a === "--") break;
    if (
      a === "-x" ||
      a === "-X" ||
      a === "--exec" ||
      a.startsWith("--exec=") ||
      a === "--exec-batch" ||
      a.startsWith("--exec-batch=")
    ) {
      return true;
    }
    if (a.startsWith("-") && !a.startsWith("--") && a.length > 1) {
      for (let k = 1; k < a.length; k += 1) {
        const ch = a[k];
        if (ch === "x" || ch === "X") return true;
        if (
          ch === "d" ||
          ch === "t" ||
          ch === "e" ||
          ch === "E" ||
          ch === "c" ||
          ch === "j" ||
          ch === "S" ||
          ch === "o"
        ) {
          break;
        }
      }
    }
  }
  return false;
}

function isReadOnlyGitCommand(args: string[]): boolean {
  let j = 0;
  while (j < args.length && args[j].startsWith("-")) {
    const arg = args[j];
    if (arg === "--") return false;
    if (
      arg === "-c" ||
      arg.startsWith("-c") ||
      arg === "--config-env" ||
      arg.startsWith("--config-env=") ||
      arg === "--exec-path" ||
      arg.startsWith("--exec-path=")
    ) {
      return false;
    }
    if (
      arg === "-C" ||
      arg === "--git-dir" ||
      arg === "--work-tree" ||
      arg === "--namespace" ||
      arg === "--super-prefix"
    ) {
      j += 2;
    } else {
      j += 1;
    }
  }
  const sub = args[j];
  if (!sub || !READ_ONLY_GIT_SUBS.has(sub)) return false;
  for (let k = j + 1; k < args.length; k += 1) {
    const a = args[k];
    if (a === "--") break;
    if (a === "-o" || a === "--output" || a.startsWith("--output=") || a === "--ext-diff") {
      return false;
    }
    if (sub === "grep") {
      if (
        a === "-O" ||
        a.startsWith("-O") ||
        a === "--open-files-in-pager" ||
        a.startsWith("--open-files-in-pager=")
      ) {
        return false;
      }
      if (a.startsWith("-") && !a.startsWith("--") && a.length > 1) {
        for (let m = 1; m < a.length; m += 1) {
          const ch = a[m];
          if (ch === "O") return false;
          if (ch === "e" || ch === "f" || ch === "m" || ch === "A" || ch === "B" || ch === "C") {
            break;
          }
        }
      }
    }
  }
  return true;
}

export function isObviousReadOnlyShellCommand(cmd: string): boolean {
  const trimmed = cmd.trim();
  if (!trimmed) return true;
  if (/[><`;\n\r&]|\$\(/.test(trimmed)) return false;

  const segments: string[] = [];
  let current = "";
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (let i = 0; i < trimmed.length; i += 1) {
    const ch = trimmed[i];
    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }
    if (inSingle) {
      if (ch === "'") inSingle = false;
      current += ch;
      continue;
    }
    if (inDouble) {
      if (ch === "\\") {
        current += ch;
        escaped = true;
        continue;
      }
      if (ch === '"') inDouble = false;
      current += ch;
      continue;
    }
    if (ch === "$" && trimmed[i + 1] === "'") {
      return false;
    }
    if (ch === "\\") {
      current += ch;
      escaped = true;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      current += ch;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      current += ch;
      continue;
    }
    if (ch === "(" || ch === ")") {
      return false;
    }
    if (ch === "|") {
      const seg = current.trim();
      if (!seg) return false;
      segments.push(seg);
      current = "";
      continue;
    }
    current += ch;
  }
  if (inSingle || inDouble || escaped) return false;
  const tail = current.trim();
  if (!tail) return false;
  segments.push(tail);

  for (const seg of segments) {
    const parsed = tokenizeShellCommands(seg);
    if (parsed.length !== 1 || parsed[0].length === 0) return false;
    const tokens = parsed[0];
    if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[0])) {
      return false;
    }
    const bin = tokens[0];
    const args = tokens.slice(1);
    if (bin === "git") {
      if (!isReadOnlyGitCommand(args)) return false;
      continue;
    }
    if (bin === "riff") {
      if (!isReadOnlyRiffCommand(args)) return false;
      continue;
    }
    if (bin === "env") {
      if (args.length > 0) return false;
      continue;
    }
    if (bin === "rg") {
      if (hasRgUnsafeFlag(args)) return false;
      continue;
    }
    if (bin === "tree") {
      if (hasTreeUnsafeFlag(args)) return false;
      continue;
    }
    if (bin === "sort") {
      if (hasSortUnsafeFlag(args)) return false;
      continue;
    }
    if (bin === "find") {
      if (args.some((a) => FIND_UNSAFE_FLAGS.has(a))) return false;
      continue;
    }
    if (bin === "fd") {
      if (hasFdUnsafeFlag(args)) return false;
      continue;
    }
    if (bin === "bat") {
      for (const a of args) {
        if (a === "--") break;
        if (a === "--pager" || a.startsWith("--pager=")) return false;
      }
      continue;
    }
    if (bin === "date") {
      for (const a of args) {
        if (a === "--") break;
        if (a === "-s" || a.startsWith("-s") || a === "--set" || a.startsWith("--set=")) {
          return false;
        }
      }
      continue;
    }
    if (READ_ONLY_BINS.has(bin)) continue;
    return false;
  }
  return true;
}

function formatModelId(model: unknown): string | undefined {
  const modelObj = model as { id?: unknown; provider?: unknown } | undefined;
  const id = typeof modelObj?.id === "string" ? modelObj.id.trim() : "";
  if (!id) return undefined;
  const provider = typeof modelObj?.provider === "string" ? modelObj.provider.trim() : "";
  return provider ? `${provider}/${id}` : id;
}

function appendHostModelArgs(args: string[], model: unknown): void {
  args.push("--host", "pi");
  const formattedModel = formatModelId(model);
  if (formattedModel) {
    args.push("--model", formattedModel);
  }
}

const GIT_PROTECTED_BRANCHES = new Set(["main", "master"]);
const GIT_FORCE_PUSH_LONG_FLAGS = new Set([
  "--force",
  "--force-with-lease",
  "--force-if-includes",
  "--mirror",
]);
const GIT_GLOBAL_OPTS_WITH_VALUE = new Set([
  "-C",
  "-c",
  "--git-dir",
  "--work-tree",
  "--namespace",
  "--super-prefix",
  "--config-env",
  "--exec-path",
]);
const GIT_PUSH_LONG_OPTS_WITH_VALUE = new Set([
  "--repo",
  "--receive-pack",
  "--exec",
  "--push-option",
]);
const GIT_COMMIT_LONG_OPTS_WITH_VALUE = new Set([
  "--message",
  "--file",
  "--reuse-message",
  "--reedit-message",
  "--fixup",
  "--squash",
  "--author",
  "--date",
  "--cleanup",
  "--template",
  "--pathspec-from-file",
]);
const GIT_SUDO_OPTS_WITH_VALUE = new Set([
  "-C",
  "-D",
  "-g",
  "-h",
  "-p",
  "-R",
  "-r",
  "-T",
  "-t",
  "-U",
  "-u",
  "--user",
  "--group",
  "--chdir",
  "--chroot",
  "--host",
  "--prompt",
  "--role",
  "--type",
  "--other-user",
  "--command-timeout",
  "--close-from",
]);
const GIT_ENV_OPTS_WITH_VALUE = new Set([
  "-u",
  "-C",
  "-P",
  "-S",
  "--unset",
  "--chdir",
  "--alt-path",
  "--split-string",
]);
const GIT_SHELL_NAMES = new Set(["sh", "bash", "zsh", "dash", "ksh", "ash"]);
const GIT_SHELL_CLAUSE_KEYWORDS = new Set([
  "if",
  "then",
  "elif",
  "else",
  "fi",
  "while",
  "until",
  "do",
  "done",
  "{",
  "}",
  "!",
  "coproc",
]);

function normalizeRefToBranch(ref: string | null | undefined): string | null {
  if (!ref || typeof ref !== "string") return null;
  const trimmed = ref.trim();
  if (!trimmed || trimmed === "HEAD" || trimmed === "@") return null;
  if (
    trimmed.startsWith("refs/tags/") ||
    trimmed.startsWith("refs/remotes/") ||
    trimmed.startsWith("refs/notes/")
  ) {
    return null;
  }
  if (trimmed.startsWith("refs/heads/")) {
    const rest = trimmed.slice("refs/heads/".length);
    return rest || null;
  }
  return trimmed;
}

interface PendingHeredoc {
  delimiter: string;
  stripTabs: boolean;
  isQuoted: boolean;
}

function isRemoteMirrorConfigKey(cfgKey: string): boolean {
  return /^remote\.[^=]+\.mirror$/.test(cfgKey);
}

function isGitConfigTruthy(val: string): boolean {
  const lower = val.trim().toLowerCase();
  if (
    lower === "" ||
    lower === "false" ||
    lower === "no" ||
    lower === "off" ||
    lower === "0"
  ) {
    return false;
  }
  if (lower === "true" || lower === "yes" || lower === "on") {
    return true;
  }
  if (/^[+-]?\d+$/.test(lower)) {
    return Number.parseInt(lower, 10) !== 0;
  }
  return true;
}

function extractPushDestination(refspec: string): string {
  const cleaned = refspec.startsWith("+") ? refspec.slice(1) : refspec;
  const colonIdx = cleaned.indexOf(":");
  if (colonIdx < 0) return cleaned;
  const src = cleaned.slice(0, colonIdx);
  const dst = cleaned.slice(colonIdx + 1);
  return dst || src;
}

function hasDynamicShellExpansion(s: string): boolean {
  if (
    s.includes("__SUB__") ||
    s.includes("${") ||
    s.includes("$(") ||
    s.includes("`")
  ) {
    return true;
  }
  return /\$[A-Za-z0-9_*@#?\-$!]/.test(s);
}

function wildcardPatternMatches(pattern: string, text: string): boolean {
  const parts = pattern.split("*");
  if (parts.length === 1) return pattern === text;
  let rest = text;
  const first = parts[0];
  if (!rest.startsWith(first)) return false;
  rest = rest.slice(first.length);
  const last = parts[parts.length - 1];
  if (!rest.endsWith(last)) return false;
  rest = rest.slice(0, rest.length - last.length);
  for (let i = 1; i < parts.length - 1; i += 1) {
    const mid = parts[i];
    const pos = rest.indexOf(mid);
    if (pos < 0) return false;
    rest = rest.slice(pos + mid.length);
  }
  return true;
}

function wildcardMatchesProtectedBranch(dst: string): boolean {
  return [
    "main",
    "master",
    "refs/heads/main",
    "refs/heads/master",
  ].some((candidate) => wildcardPatternMatches(dst, candidate));
}

function parseHeredocDelimiter(
  src: string,
  startIdx: number,
  stopChar: null | ")" | "`",
  stripTabs: boolean,
): { pending: PendingHeredoc | null; nextIdx: number } {
  let j = startIdx;
  while (j < src.length && (src[j] === " " || src[j] === "\t")) j += 1;
  let delimiter = "";
  let isQuoted = false;
  let hasWord = false;

  while (j < src.length) {
    const c = src[j];
    if (stopChar !== null && c === stopChar) break;
    if (
      c === " " ||
      c === "\t" ||
      c === "\r" ||
      c === "\n" ||
      c === ";" ||
      c === "&" ||
      c === "|" ||
      c === "(" ||
      c === ")" ||
      c === ">" ||
      c === "<"
    ) {
      break;
    }
    hasWord = true;
    if (c === "\\" && j + 1 < src.length) {
      isQuoted = true;
      delimiter += src[j + 1];
      j += 2;
      continue;
    }
    if (c === "$" && src[j + 1] === "'") {
      isQuoted = true;
      j += 2;
      while (j < src.length) {
        const qch = src[j];
        if (qch === "\\" && j + 1 < src.length) {
          const esc = src[j + 1];
          if (esc === "n") delimiter += "\n";
          else if (esc === "t") delimiter += "\t";
          else if (esc === "r") delimiter += "\r";
          else delimiter += esc;
          j += 2;
          continue;
        }
        j += 1;
        if (qch === "'") break;
        delimiter += qch;
      }
      continue;
    }
    if (c === "$" && src[j + 1] === '"') {
      isQuoted = true;
      j += 2;
      while (j < src.length) {
        const qch = src[j];
        if (qch === "\\" && j + 1 < src.length) {
          const next = src[j + 1];
          if (next === '"' || next === "\\" || next === "$" || next === "`") {
            delimiter += next;
          } else {
            delimiter += qch + next;
          }
          j += 2;
          continue;
        }
        j += 1;
        if (qch === '"') break;
        delimiter += qch;
      }
      continue;
    }
    if (c === "'") {
      isQuoted = true;
      j += 1;
      while (j < src.length) {
        const qch = src[j];
        j += 1;
        if (qch === "'") break;
        delimiter += qch;
      }
      continue;
    }
    if (c === '"') {
      isQuoted = true;
      j += 1;
      while (j < src.length) {
        const qch = src[j];
        if (qch === "\\" && j + 1 < src.length) {
          const next = src[j + 1];
          if (next === '"' || next === "\\" || next === "$" || next === "`") {
            delimiter += next;
          } else {
            delimiter += qch + next;
          }
          j += 2;
          continue;
        }
        j += 1;
        if (qch === '"') break;
        delimiter += qch;
      }
      continue;
    }
    delimiter += c;
    j += 1;
  }

  return {
    pending: hasWord ? { delimiter, stripTabs, isQuoted } : null,
    nextIdx: j,
  };
}

function lineMatchesHeredocDelimiter(line: string, hd: PendingHeredoc): boolean {
  let trimmed = line.endsWith("\r") ? line.slice(0, -1) : line;
  if (hd.stripTabs) {
    let k = 0;
    while (k < trimmed.length && trimmed[k] === "\t") k += 1;
    trimmed = trimmed.slice(k);
  }
  return trimmed === hd.delimiter;
}

function consumeHeredocBodyRange(
  src: string,
  startIdx: number,
  hd: PendingHeredoc,
): { bodyStart: number; bodyEnd: number; afterDelim: number } {
  const bodyStart = startIdx;
  let pos = startIdx;
  while (pos < src.length) {
    const lineStart = pos;
    let lineEnd = pos;
    while (lineEnd < src.length && src[lineEnd] !== "\n") lineEnd += 1;
    const nextPos = lineEnd < src.length ? lineEnd + 1 : src.length;
    if (lineMatchesHeredocDelimiter(src.slice(lineStart, lineEnd), hd)) {
      return { bodyStart, bodyEnd: lineStart, afterDelim: nextPos };
    }
    pos = nextPos;
  }
  return { bodyStart, bodyEnd: src.length, afterDelim: src.length };
}

function foldUnquotedHeredocBody(body: string, out: string[]): void {
  let k = 0;
  while (k < body.length) {
    const ch = body[k];
    if (ch === "\\" && k + 1 < body.length) {
      const next = body[k + 1];
      if (next === "$" || next === "`" || next === "\\" || next === "\n") {
        out.push(ch + next);
        k += 2;
        continue;
      }
      out.push(ch);
      k += 1;
      continue;
    }
    if (ch === "$" && body[k + 1] === "(") {
      out.push("$(");
      k = foldShellSegment(body, k + 2, ")", out, null);
      continue;
    }
    if (ch === "`") {
      out.push("`");
      k = foldShellSegment(body, k + 1, "`", out, null);
      continue;
    }
    out.push(ch);
    k += 1;
  }
}

function drainFoldedHeredocs(
  input: string,
  startIdx: number,
  pendingHeredocs: PendingHeredoc[],
  out: string[],
): number {
  let i = startIdx;
  while (pendingHeredocs.length > 0) {
    const hd = pendingHeredocs.shift()!;
    const { bodyStart, bodyEnd, afterDelim } = consumeHeredocBodyRange(input, i, hd);
    if (hd.isQuoted) {
      out.push(input.slice(bodyStart, afterDelim));
    } else {
      foldUnquotedHeredocBody(input.slice(bodyStart, bodyEnd), out);
      out.push(input.slice(bodyEnd, afterDelim));
    }
    i = afterDelim;
  }
  return i;
}

function foldShellSegment(
  input: string,
  startIdx: number,
  stopChar: null | ")" | "`",
  out: string[],
  inheritedHeredocs: PendingHeredoc[] | null,
): number {
  let inSingle = false;
  let inAnsiSingle = false;
  let inDouble = false;
  let inComment = false;
  let atWordStart = true;
  const pendingHeredocs: PendingHeredoc[] = [];
  let i = startIdx;

  while (i < input.length) {
    const ch = input[i];
    if (inComment) {
      out.push(ch);
      i += 1;
      if (ch === "\n") {
        inComment = false;
        atWordStart = true;
        if (pendingHeredocs.length > 0) {
          i = drainFoldedHeredocs(input, i, pendingHeredocs, out);
        }
      }
      continue;
    }
    if (inSingle) {
      out.push(ch);
      if (ch === "'") inSingle = false;
      i += 1;
      continue;
    }
    if (inAnsiSingle) {
      out.push(ch);
      if (ch === "\\" && i + 1 < input.length) {
        out.push(input[i + 1]);
        i += 2;
        continue;
      }
      if (ch === "'") inAnsiSingle = false;
      i += 1;
      continue;
    }
    if (inDouble) {
      if (ch === "\\") {
        if (input[i + 1] === "\n") {
          i += 2;
          continue;
        }
        if (input[i + 1] === "\r" && input[i + 2] === "\n") {
          i += 3;
          continue;
        }
        if (i + 1 < input.length) {
          out.push(ch + input[i + 1]);
          i += 2;
          continue;
        }
      }
      if (ch === '"') {
        out.push(ch);
        inDouble = false;
        i += 1;
        continue;
      }
      if (ch === "$" && input[i + 1] === "(") {
        out.push("$(");
        i = foldShellSegment(input, i + 2, ")", out, null);
        continue;
      }
      if (ch === "`") {
        out.push("`");
        i = foldShellSegment(input, i + 1, "`", out, null);
        continue;
      }
      out.push(ch);
      i += 1;
      continue;
    }

    if (stopChar !== null && ch === stopChar) {
      out.push(ch);
      if (inheritedHeredocs) {
        inheritedHeredocs.push(...pendingHeredocs);
      }
      return i + 1;
    }
    if (atWordStart && ch === "#") {
      inComment = true;
      out.push(ch);
      i += 1;
      continue;
    }
    if (ch === "$" && input[i + 1] === "'") {
      out.push("$'");
      inAnsiSingle = true;
      atWordStart = false;
      i += 2;
      continue;
    }
    if (ch === "$" && input[i + 1] === '"') {
      out.push('$"');
      inDouble = true;
      atWordStart = false;
      i += 2;
      continue;
    }
    if (ch === "'") {
      out.push(ch);
      inSingle = true;
      atWordStart = false;
      i += 1;
      continue;
    }
    if (ch === '"') {
      out.push(ch);
      inDouble = true;
      atWordStart = false;
      i += 1;
      continue;
    }
    if (ch === "\\") {
      if (input[i + 1] === "\n") {
        i += 2;
        continue;
      }
      if (input[i + 1] === "\r" && input[i + 2] === "\n") {
        i += 3;
        continue;
      }
      if (i + 1 < input.length) {
        out.push(ch + input[i + 1]);
        atWordStart = false;
        i += 2;
        continue;
      }
    }
    if (ch === "$" && input[i + 1] === "(") {
      out.push("$(");
      atWordStart = false;
      i = foldShellSegment(input, i + 2, ")", out, null);
      continue;
    }
    if (ch === "`") {
      out.push("`");
      atWordStart = false;
      i = foldShellSegment(input, i + 1, "`", out, null);
      continue;
    }
    if (ch === "(") {
      out.push("(");
      atWordStart = false;
      i = foldShellSegment(input, i + 1, ")", out, pendingHeredocs);
      continue;
    }
    if (ch === "<" && input[i + 1] === "<" && input[i + 2] !== "<") {
      const stripTabs = input[i + 2] === "-";
      const opLen = stripTabs ? 3 : 2;
      const { pending, nextIdx } = parseHeredocDelimiter(
        input,
        i + opLen,
        stopChar,
        stripTabs,
      );
      out.push(input.slice(i, nextIdx));
      if (pending) pendingHeredocs.push(pending);
      atWordStart = false;
      i = nextIdx;
      continue;
    }
    out.push(ch);
    i += 1;
    if (ch === "\n") {
      atWordStart = true;
      if (pendingHeredocs.length > 0) {
        i = drainFoldedHeredocs(input, i, pendingHeredocs, out);
      }
    } else {
      atWordStart =
        ch === " " ||
        ch === "\t" ||
        ch === "\r" ||
        ch === ";" ||
        ch === "&" ||
        ch === "|" ||
        ch === "(" ||
        ch === ")";
    }
  }
  if (inheritedHeredocs) {
    inheritedHeredocs.push(...pendingHeredocs);
  }
  return i;
}

function foldShellLineContinuations(input: string): string {
  const out: string[] = [];
  foldShellSegment(input, 0, null, out, null);
  return out.join("");
}

function scanUnquotedHeredocBody(body: string, commands: string[][]): void {
  let k = 0;
  while (k < body.length) {
    const ch = body[k];
    if (ch === "\\" && k + 1 < body.length) {
      const next = body[k + 1];
      if (next === "$" || next === "`" || next === "\\" || next === "\n") {
        k += 2;
        continue;
      }
      k += 1;
      continue;
    }
    if (ch === "$" && body[k + 1] === "(") {
      const sub = parseShellSegment(body, k + 2, ")", null);
      for (const cmd of sub.commands) commands.push(cmd);
      k = sub.nextIdx;
      continue;
    }
    if (ch === "`") {
      const sub = parseShellSegment(body, k + 1, "`", null);
      for (const cmd of sub.commands) commands.push(cmd);
      k = sub.nextIdx;
      continue;
    }
    k += 1;
  }
}

function parseShellSegment(
  src: string,
  startIdx: number,
  stopChar: null | ")" | "`",
  inheritedHeredocs: PendingHeredoc[] | null = null,
): { commands: string[][]; nextIdx: number } {
  const commands: string[][] = [];
  let current: string[] = [];
  let token = "";
  let inToken = false;
  let quote: null | "'" | "$'" | '"' = null;
  const pendingHeredocs: PendingHeredoc[] = [];

  const flushToken = () => {
    if (inToken) {
      current.push(token);
      token = "";
      inToken = false;
    }
  };
  const flushCommand = () => {
    flushToken();
    if (current.length > 0) {
      commands.push(current);
      current = [];
    }
  };

  const consumeRedirectionTarget = (idx: number): number => {
    let j = idx;
    while (j < src.length && (src[j] === " " || src[j] === "\t")) j += 1;
    let rq: null | "'" | "$'" | '"' = null;
    while (j < src.length) {
      const c = src[j];
      if (rq === "'") {
        if (c === "'") rq = null;
        j += 1;
        continue;
      }
      if (rq === "$'") {
        if (c === "\\" && j + 1 < src.length) {
          j += 2;
          continue;
        }
        if (c === "'") rq = null;
        j += 1;
        continue;
      }
      if (rq === '"') {
        if (c === "\\" && j + 1 < src.length) {
          j += 2;
          continue;
        }
        if (c === '"') {
          rq = null;
          j += 1;
          continue;
        }
        if (c === "$" && src[j + 1] === "(") {
          const sub = parseShellSegment(src, j + 2, ")");
          for (const cmd of sub.commands) commands.push(cmd);
          j = sub.nextIdx;
          continue;
        }
        if (c === "`") {
          const sub = parseShellSegment(src, j + 1, "`");
          for (const cmd of sub.commands) commands.push(cmd);
          j = sub.nextIdx;
          continue;
        }
        j += 1;
        continue;
      }

      if (stopChar !== null && c === stopChar) break;
      if (
        c === " " ||
        c === "\t" ||
        c === "\r" ||
        c === "\n" ||
        c === ";" ||
        c === "&" ||
        c === "|" ||
        c === "(" ||
        c === ")" ||
        c === ">" ||
        c === "<"
      ) {
        break;
      }
      if (c === "\\" && j + 1 < src.length) {
        j += 2;
        continue;
      }
      if (c === "$" && src[j + 1] === "'") {
        rq = "$'";
        j += 2;
        continue;
      }
      if (c === "$" && src[j + 1] === '"') {
        rq = '"';
        j += 2;
        continue;
      }
      if (c === "'" || c === '"') {
        rq = c;
        j += 1;
        continue;
      }
      if (c === "$" && src[j + 1] === "(") {
        const sub = parseShellSegment(src, j + 2, ")");
        for (const cmd of sub.commands) commands.push(cmd);
        j = sub.nextIdx;
        continue;
      }
      if (c === "`") {
        const sub = parseShellSegment(src, j + 1, "`");
        for (const cmd of sub.commands) commands.push(cmd);
        j = sub.nextIdx;
        continue;
      }
      j += 1;
    }
    return j;
  };

  let i = startIdx;
  while (i < src.length) {
    const ch = src[i];

    if (quote === "'") {
      if (ch === "'") {
        quote = null;
      } else {
        token += ch;
      }
      i += 1;
      continue;
    }

    if (quote === "$'") {
      if (ch === "\\" && i + 1 < src.length) {
        const esc = src[i + 1];
        if (esc === "n") token += "\n";
        else if (esc === "t") token += "\t";
        else if (esc === "r") token += "\r";
        else token += esc;
        i += 2;
        continue;
      }
      if (ch === "'") {
        quote = null;
      } else {
        token += ch;
      }
      i += 1;
      continue;
    }

    if (quote === '"') {
      if (stopChar === "`" && ch === "\\" && src[i + 1] === "`") {
        token += "`";
        i += 2;
        continue;
      }
      if (ch === "\\" && i + 1 < src.length) {
        const next = src[i + 1];
        if (next === '"' || next === "\\" || next === "$" || next === "`") {
          token += next;
        } else {
          token += ch + next;
        }
        i += 2;
        continue;
      }
      if (ch === '"') {
        quote = null;
        i += 1;
        continue;
      }
      if (ch === "$" && src[i + 1] === "(") {
        const sub = parseShellSegment(src, i + 2, ")");
        for (const cmd of sub.commands) commands.push(cmd);
        token += "__SUB__";
        i = sub.nextIdx;
        continue;
      }
      if (ch === "`") {
        const sub = parseShellSegment(src, i + 1, "`");
        for (const cmd of sub.commands) commands.push(cmd);
        token += "__SUB__";
        i = sub.nextIdx;
        continue;
      }
      token += ch;
      i += 1;
      continue;
    }

    if (stopChar !== null && ch === stopChar) {
      flushCommand();
      if (inheritedHeredocs) {
        inheritedHeredocs.push(...pendingHeredocs);
      }
      return { commands, nextIdx: i + 1 };
    }

    if (!inToken && ch === "#") {
      while (i < src.length && src[i] !== "\n") i += 1;
      continue;
    }

    if (ch === "\\" && i + 1 < src.length) {
      if (
        stopChar === "`" &&
        (src[i + 1] === "`" || src[i + 1] === "$" || src[i + 1] === "\\")
      ) {
        i += 1;
        continue;
      }
      inToken = true;
      token += src[i + 1];
      i += 2;
      continue;
    }

    if (ch === "$" && src[i + 1] === "'") {
      inToken = true;
      quote = "$'";
      i += 2;
      continue;
    }
    if (ch === "$" && src[i + 1] === '"') {
      inToken = true;
      quote = '"';
      i += 2;
      continue;
    }
    if (ch === "'" || ch === '"') {
      inToken = true;
      quote = ch;
      i += 1;
      continue;
    }

    if (ch === " " || ch === "\t" || ch === "\r") {
      flushToken();
      i += 1;
      continue;
    }

    if (ch === ";") {
      flushCommand();
      i += 1;
      continue;
    }

    if (ch === "\n") {
      flushCommand();
      i += 1;
      while (pendingHeredocs.length > 0) {
        const hd = pendingHeredocs.shift()!;
        const { bodyStart, bodyEnd, afterDelim } = consumeHeredocBodyRange(src, i, hd);
        if (!hd.isQuoted) {
          scanUnquotedHeredocBody(src.slice(bodyStart, bodyEnd), commands);
        }
        i = afterDelim;
      }
      continue;
    }

    if (ch === "$" && src[i + 1] === "(") {
      inToken = true;
      const sub = parseShellSegment(src, i + 2, ")");
      for (const cmd of sub.commands) commands.push(cmd);
      token += "__SUB__";
      i = sub.nextIdx;
      continue;
    }

    if (ch === "`") {
      inToken = true;
      const sub = parseShellSegment(src, i + 1, "`");
      for (const cmd of sub.commands) commands.push(cmd);
      token += "__SUB__";
      i = sub.nextIdx;
      continue;
    }

    if (ch === "(") {
      flushCommand();
      const sub = parseShellSegment(src, i + 1, ")", pendingHeredocs);
      for (const cmd of sub.commands) commands.push(cmd);
      i = sub.nextIdx;
      continue;
    }
    if (ch === ")") {
      flushCommand();
      i += 1;
      continue;
    }
    if (!inToken && (ch === "{" || ch === "}")) {
      const nxt = src[i + 1];
      if (
        nxt === undefined ||
        nxt === " " ||
        nxt === "\t" ||
        nxt === "\r" ||
        nxt === "\n" ||
        nxt === ";" ||
        nxt === "&" ||
        nxt === "|" ||
        nxt === ")"
      ) {
        flushCommand();
        i += 1;
        continue;
      }
    }

    if (ch === "&" && src[i + 1] === ">") {
      flushToken();
      const opLen = src[i + 2] === ">" ? 3 : 2;
      i = consumeRedirectionTarget(i + opLen);
      continue;
    }
    if (ch === ">" || ch === "<") {
      if (inToken && /^\d+$/.test(token)) {
        token = "";
        inToken = false;
      } else {
        flushToken();
      }
      if (ch === "<" && src[i + 1] === "<" && src[i + 2] !== "<") {
        const stripTabs = src[i + 2] === "-";
        const opLen = stripTabs ? 3 : 2;
        const { pending, nextIdx } = parseHeredocDelimiter(
          src,
          i + opLen,
          stopChar,
          stripTabs,
        );
        if (pending) pendingHeredocs.push(pending);
        i = nextIdx;
        continue;
      }
      let opLen = 1;
      const next = src[i + 1];
      if (ch === ">" && (next === ">" || next === "&" || next === "|")) {
        opLen = 2;
      } else if (ch === "<" && (next === "<" || next === "&" || next === ">")) {
        opLen = src[i + 2] === "<" || src[i + 2] === "-" ? 3 : 2;
      }
      i = consumeRedirectionTarget(i + opLen);
      continue;
    }

    if (
      (ch === "&" && src[i + 1] === "&") ||
      (ch === "|" && src[i + 1] === "|") ||
      (ch === "|" && src[i + 1] === "&")
    ) {
      flushCommand();
      i += 2;
      continue;
    }
    if (ch === "|" || ch === "&") {
      flushCommand();
      i += 1;
      continue;
    }

    inToken = true;
    token += ch;
    i += 1;
  }

  flushCommand();
  if (inheritedHeredocs) {
    inheritedHeredocs.push(...pendingHeredocs);
  }
  return { commands, nextIdx: i };
}

function tokenizeShellCommands(input: string): string[][] {
  const folded = foldShellLineContinuations(input);
  return parseShellSegment(folded, 0, null).commands;
}

function extractPushTargetBranch(
  refspec: string,
  activeBranch: string | null,
): string | null {
  const cleaned = refspec.startsWith("+") ? refspec.slice(1) : refspec;
  if (!cleaned) return null;
  const colonIdx = cleaned.indexOf(":");
  if (colonIdx < 0) {
    if (cleaned === "HEAD" || cleaned === "@") return activeBranch;
    return normalizeRefToBranch(cleaned);
  }
  const src = cleaned.slice(0, colonIdx);
  const dst = cleaned.slice(colonIdx + 1);
  if (!dst) {
    if (!src || src === "HEAD" || src === "@") return activeBranch;
    return normalizeRefToBranch(src);
  }
  if (dst === "HEAD" || dst === "@") return activeBranch;
  return normalizeRefToBranch(dst);
}

function updateTrackedBranchFromGit(
  sub: string,
  rest: string[],
  state: { branch: string | null },
): void {
  if (sub === "switch") {
    for (let i = 0; i < rest.length; i += 1) {
      const arg = rest[i];
      if (arg === "--") break;
      if (arg === "-d" || arg === "--detach") {
        state.branch = null;
        return;
      }
      if (
        arg === "-c" ||
        arg === "-C" ||
        arg === "--create" ||
        arg === "--force-create" ||
        arg === "--orphan"
      ) {
        state.branch = normalizeRefToBranch(rest[i + 1]);
        return;
      }
      if (arg.startsWith("--create=")) {
        state.branch = normalizeRefToBranch(arg.slice("--create=".length));
        return;
      }
      if (arg.startsWith("--force-create=")) {
        state.branch = normalizeRefToBranch(arg.slice("--force-create=".length));
        return;
      }
      if (arg.startsWith("--orphan=")) {
        state.branch = normalizeRefToBranch(arg.slice("--orphan=".length));
        return;
      }
      if ((arg.startsWith("-c") || arg.startsWith("-C")) && arg.length > 2) {
        state.branch = normalizeRefToBranch(arg.slice(2));
        return;
      }
      if (arg === "--conflict") {
        i += 1;
        continue;
      }
      if (arg.startsWith("-")) continue;
      if (arg !== "-" && arg !== "HEAD" && arg !== "@") {
        state.branch = normalizeRefToBranch(arg);
      }
      return;
    }
    return;
  }

  if (sub === "checkout") {
    const dashIdx = rest.indexOf("--");
    if (dashIdx >= 0 && (dashIdx === 0 || dashIdx + 1 < rest.length)) {
      return;
    }
    const preDash = dashIdx >= 0 ? rest.slice(0, dashIdx) : rest;
    if (
      preDash.some(
        (a) =>
          a === "-p" ||
          a === "--patch" ||
          a === "--ours" ||
          a === "--theirs" ||
          a === "--pathspec-from-file" ||
          a.startsWith("--pathspec-from-file="),
      )
    ) {
      return;
    }
    for (let i = 0; i < preDash.length; i += 1) {
      const arg = preDash[i];
      if (arg === "--detach") {
        state.branch = null;
        return;
      }
      if (arg === "-b" || arg === "-B" || arg === "--orphan") {
        state.branch = normalizeRefToBranch(preDash[i + 1]);
        return;
      }
      if (arg.startsWith("--orphan=")) {
        state.branch = normalizeRefToBranch(arg.slice("--orphan=".length));
        return;
      }
      if ((arg.startsWith("-b") || arg.startsWith("-B")) && arg.length > 2) {
        state.branch = normalizeRefToBranch(arg.slice(2));
        return;
      }
      if (
        arg === "--conflict" ||
        arg === "-U" ||
        arg === "--unified" ||
        arg === "--inter-hunk-context"
      ) {
        i += 1;
        continue;
      }
      if (arg.startsWith("-")) continue;
      if (arg !== "-" && arg !== "HEAD" && arg !== "@") {
        state.branch = normalizeRefToBranch(arg);
      }
      return;
    }
  }
}

function baseCommandName(bin: string): string {
  const slash = bin.lastIndexOf("/");
  return slash >= 0 ? bin.slice(slash + 1) : bin;
}

interface GuardState {
  branch: string | null;
  sawGitPush: boolean;
}

function checkSingleArgv(
  argv: string[],
  state: GuardState,
  depth: number,
): string | null {
  if (depth > 6) return null;
  let idx = 0;

  while (idx < argv.length) {
    const head = argv[idx];
    if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(head)) {
      idx += 1;
      continue;
    }
    const base = baseCommandName(head);
    if (GIT_SHELL_CLAUSE_KEYWORDS.has(head)) {
      idx += 1;
      continue;
    }
    if (base === "builtin") {
      idx += 1;
      if (argv[idx] === "--") idx += 1;
      continue;
    }
    if (base === "exec") {
      idx += 1;
      while (idx < argv.length && argv[idx].startsWith("-")) {
        const opt = argv[idx];
        if (opt === "--") {
          idx += 1;
          break;
        }
        if (opt === "-a") {
          idx += 2;
          continue;
        }
        idx += 1;
      }
      continue;
    }
    if (base === "command") {
      idx += 1;
      while (idx < argv.length && argv[idx].startsWith("-")) {
        const opt = argv[idx];
        idx += 1;
        if (opt === "--") break;
        if (/^-[A-Za-z]*[vV]/.test(opt)) return null;
      }
      continue;
    }
    if (base === "env") {
      idx += 1;
      while (idx < argv.length) {
        const opt = argv[idx];
        if (opt === "--") {
          idx += 1;
          break;
        }
        if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(opt)) {
          idx += 1;
          continue;
        }
        if (!opt.startsWith("-")) break;
        const eq = opt.indexOf("=");
        const optName = eq >= 0 ? opt.slice(0, eq) : opt;
        if (optName === "-S" || optName === "--split-string") {
          const splitCmd = eq >= 0 ? opt.slice(eq + 1) : argv[idx + 1];
          if (splitCmd) {
            const inner = inspectShellWithState(splitCmd, state, depth + 1);
            if (inner) return inner;
          }
          idx += eq >= 0 ? 1 : 2;
          continue;
        }
        if (opt.startsWith("-S") && opt.length > 2) {
          const inner = inspectShellWithState(opt.slice(2), state, depth + 1);
          if (inner) return inner;
          idx += 1;
          continue;
        }
        if (eq < 0 && GIT_ENV_OPTS_WITH_VALUE.has(optName)) {
          idx += 2;
          continue;
        }
        idx += 1;
      }
      continue;
    }
    if (base === "sudo") {
      idx += 1;
      while (idx < argv.length && argv[idx].startsWith("-")) {
        const opt = argv[idx];
        if (opt === "--") {
          idx += 1;
          break;
        }
        const eq = opt.indexOf("=");
        const optName = eq >= 0 ? opt.slice(0, eq) : opt;
        if (eq < 0 && GIT_SUDO_OPTS_WITH_VALUE.has(optName)) {
          idx += 2;
          continue;
        }
        idx += 1;
      }
      continue;
    }
    if (base === "nohup" || base === "time") {
      idx += 1;
      continue;
    }
    if (base === "nice") {
      idx += 1;
      while (idx < argv.length && argv[idx].startsWith("-")) {
        const opt = argv[idx];
        if (opt === "--") {
          idx += 1;
          break;
        }
        if (opt === "-n" || opt === "--adjustment") {
          idx += 2;
          continue;
        }
        idx += 1;
      }
      continue;
    }
    if (base === "stdbuf") {
      idx += 1;
      while (idx < argv.length && argv[idx].startsWith("-")) {
        const opt = argv[idx];
        if (opt === "--") {
          idx += 1;
          break;
        }
        if (
          opt === "-i" ||
          opt === "-o" ||
          opt === "-e" ||
          opt === "--input" ||
          opt === "--output" ||
          opt === "--error"
        ) {
          idx += 2;
          continue;
        }
        idx += 1;
      }
      continue;
    }
    if (base === "timeout") {
      idx += 1;
      while (idx < argv.length && argv[idx].startsWith("-")) {
        const opt = argv[idx];
        if (opt === "--") {
          idx += 1;
          break;
        }
        if (
          opt === "-k" ||
          opt === "-s" ||
          opt === "--kill-after" ||
          opt === "--signal"
        ) {
          idx += 2;
          continue;
        }
        idx += 1;
      }
      if (idx < argv.length) idx += 1;
      continue;
    }
    break;
  }

  if (idx >= argv.length) return null;
  const bin = argv[idx];
  const base = baseCommandName(bin);

  if (base === "eval") {
    const script = argv.slice(idx + 1).join(" ");
    return inspectShellWithState(script, state, depth + 1);
  }
  if (GIT_SHELL_NAMES.has(base)) {
    let j = idx + 1;
    let hasCommandFlag = false;
    while (j < argv.length) {
      const opt = argv[j];
      if (opt === "--") {
        j += 1;
        break;
      }
      if (opt === "--command") {
        hasCommandFlag = true;
        j += 1;
        break;
      }
      if (opt.startsWith("--command=")) {
        return inspectShellWithState(
          opt.slice("--command=".length),
          state,
          depth + 1,
        );
      }
      if (opt === "-o" || opt === "+o") {
        j += 2;
        continue;
      }
      if (
        (opt.startsWith("-") || opt.startsWith("+")) &&
        !opt.startsWith("--") &&
        opt.length > 1
      ) {
        if (opt.slice(1).includes("c")) {
          hasCommandFlag = true;
          j += 1;
          break;
        }
        j += 1;
        continue;
      }
      if (opt.startsWith("--")) {
        j += 1;
        continue;
      }
      break;
    }
    if (hasCommandFlag && j < argv.length) {
      return inspectShellWithState(argv[j], state, depth + 1);
    }
    return null;
  }

  if (base !== "git") return null;
  idx += 1;

  const configuredPushSpecs: string[] = [];
  let configuredPushDefaultMirror = false;
  let configuredPushDefaultMatching = false;
  const configuredRemoteMirror = new Map<string, boolean>();

  while (idx < argv.length) {
    const arg = argv[idx];
    if (arg === "--") return null;
    if (!arg.startsWith("-")) break;

    let cfgPair: string | null = null;
    if (arg === "-c" && idx + 1 < argv.length) {
      cfgPair = argv[idx + 1];
      idx += 2;
    } else if (arg.startsWith("-c") && arg.length > 2 && !arg.startsWith("--")) {
      cfgPair = arg.slice(2);
      idx += 1;
    } else {
      const eq = arg.indexOf("=");
      const flagName = eq >= 0 ? arg.slice(0, eq) : arg;
      if (eq < 0 && GIT_GLOBAL_OPTS_WITH_VALUE.has(flagName)) {
        idx += 2;
      } else {
        idx += 1;
      }
    }

    if (cfgPair) {
      const eqIdx = cfgPair.indexOf("=");
      if (eqIdx > 0) {
        const cfgKey = cfgPair.slice(0, eqIdx).trim().toLowerCase();
        const cfgVal = cfgPair.slice(eqIdx + 1).trim();
        if (/^remote\.[^=]+\.push$/.test(cfgKey) && cfgVal) {
          configuredPushSpecs.push(cfgVal);
        } else if (cfgKey === "push.default") {
          configuredPushDefaultMirror = cfgVal.toLowerCase() === "mirror";
          configuredPushDefaultMatching = cfgVal.toLowerCase() === "matching";
        } else if (isRemoteMirrorConfigKey(cfgKey)) {
          configuredRemoteMirror.set(cfgKey, isGitConfigTruthy(cfgVal));
        }
      } else if (eqIdx < 0) {
        const cfgKey = cfgPair.trim().toLowerCase();
        if (isRemoteMirrorConfigKey(cfgKey)) {
          configuredRemoteMirror.set(cfgKey, true);
        }
      }
    }
  }

  if (idx >= argv.length) return null;
  const sub = argv[idx];
  const rest = argv.slice(idx + 1);

  if (sub === "checkout" || sub === "switch") {
    updateTrackedBranchFromGit(sub, rest, state);
    return null;
  }

  if (
    sub === "commit" ||
    sub === "merge" ||
    sub === "cherry-pick" ||
    sub === "am" ||
    sub === "rebase"
  ) {
    for (let i = 0; i < rest.length; i += 1) {
      const arg = rest[i];
      if (arg === "--") break;
      if (arg === "--no-verify") {
        return `Riff safety guard: '${bin} ${sub} --no-verify' is blocked (never bypass verification hooks).`;
      }
      if (sub === "commit") {
        if (arg.startsWith("--")) {
          const eq = arg.indexOf("=");
          const flagName = eq >= 0 ? arg.slice(0, eq) : arg;
          if (eq < 0 && GIT_COMMIT_LONG_OPTS_WITH_VALUE.has(flagName)) i += 1;
          continue;
        }
        if (arg.startsWith("-") && arg.length >= 2) {
          for (let k = 1; k < arg.length; k += 1) {
            const ch = arg[k];
            if (ch === "n") {
              return `Riff safety guard: '${bin} commit ${arg}' is blocked (never bypass verification hooks with -n/--no-verify).`;
            }
            if (
              ch === "m" ||
              ch === "c" ||
              ch === "C" ||
              ch === "F" ||
              ch === "t"
            ) {
              if (k === arg.length - 1) i += 1;
              break;
            }
          }
        }
      }
    }
    return null;
  }

  if (sub !== "push") return null;
  state.sawGitPush = true;

  if (configuredPushDefaultMirror) {
    return "Riff safety guard: 'git -c push.default=mirror push' is blocked.";
  }
  for (const [key, enabled] of configuredRemoteMirror.entries()) {
    if (enabled) {
      return `Riff safety guard: 'git -c ${key}=true push' is blocked (mirror push can overwrite or delete protected branches).`;
    }
  }

  const positionals: string[] = [];
  let afterDoubleDash = false;
  let hasDeleteFlag = false;

  for (let i = 0; i < rest.length; i += 1) {
    const arg = rest[i];
    if (!afterDoubleDash && arg === "--") {
      afterDoubleDash = true;
      continue;
    }
    if (!afterDoubleDash && arg.startsWith("--")) {
      const eqPos = arg.indexOf("=");
      const flagName = eqPos >= 0 ? arg.slice(0, eqPos) : arg;
      if (GIT_FORCE_PUSH_LONG_FLAGS.has(flagName)) {
        return `Riff safety guard: force push ('${arg}') is blocked.`;
      }
      if (flagName === "--no-verify") {
        return "Riff safety guard: 'git push --no-verify' is blocked (never bypass pre-push hooks).";
      }
      if (flagName === "--all" || flagName === "--branches") {
        return `Riff safety guard: 'git push ${flagName}' is blocked because it may push protected branches main/master; push an explicit feature branch instead.`;
      }
      if (flagName === "--delete") {
        hasDeleteFlag = true;
      }
      if (eqPos < 0 && GIT_PUSH_LONG_OPTS_WITH_VALUE.has(flagName)) {
        i += 1;
      }
      continue;
    }
    if (!afterDoubleDash && arg.startsWith("-") && arg.length >= 2) {
      for (let k = 1; k < arg.length; k += 1) {
        const ch = arg[k];
        if (ch === "f") {
          return `Riff safety guard: force push ('${arg}') is blocked.`;
        }
        if (ch === "d") {
          hasDeleteFlag = true;
          continue;
        }
        if (ch === "o") {
          if (k === arg.length - 1) i += 1;
          break;
        }
      }
      continue;
    }
    positionals.push(arg);
  }

  const explicitSpecs = positionals.length >= 2 ? positionals.slice(1) : [];
  const allSpecs = configuredPushSpecs.concat(explicitSpecs);

  if (allSpecs.length === 0) {
    if (configuredPushDefaultMatching) {
      return "Riff safety guard: 'git -c push.default=matching push' is blocked because it may push protected branches main/master; push an explicit feature branch instead.";
    }
    if (state.branch && hasDynamicShellExpansion(state.branch)) {
      return `Riff safety guard: push from dynamic/unresolvable branch ('${state.branch}') is blocked; push an explicit literal feature branch instead.`;
    }
    if (state.branch && GIT_PROTECTED_BRANCHES.has(state.branch)) {
      return `Riff safety guard: direct push while checked out on protected branch '${state.branch}' is blocked; switch to and push a feature branch instead.`;
    }
    return null;
  }

  for (const spec of allSpecs) {
    if (spec.startsWith("+")) {
      return `Riff safety guard: force-push refspec ('${spec}') is blocked.`;
    }
    if (spec === ":") {
      return "Riff safety guard: matching push refspec (':') is blocked because it may push protected branches main/master; push an explicit feature branch instead.";
    }
    const dst = extractPushDestination(spec);
    if (hasDynamicShellExpansion(dst)) {
      return `Riff safety guard: dynamic push target refspec ('${spec}') is blocked; pass an explicit, statically verifiable target branch name instead.`;
    }
    if (dst.includes("*") && wildcardMatchesProtectedBranch(dst)) {
      return `Riff safety guard: wildcard push refspec ('${spec}') is blocked because it may overwrite protected branches main/master; push an explicit feature branch instead.`;
    }
    const colonIdx = spec.indexOf(":");
    const isColonDelete = colonIdx === 0 && spec.length > 1;
    const branch = extractPushTargetBranch(spec, state.branch);
    if (branch && hasDynamicShellExpansion(branch)) {
      return `Riff safety guard: dynamic push target ('${spec}' -> '${branch}') is blocked; push an explicit literal feature branch instead.`;
    }
    if (branch && GIT_PROTECTED_BRANCHES.has(branch)) {
      return hasDeleteFlag || isColonDelete
        ? `Riff safety guard: deleting protected branch '${branch}' is blocked.`
        : `Riff safety guard: direct push to protected branch '${branch}' is blocked; push a feature branch instead.`;
    }
  }

  return null;
}

function inspectShellWithState(
  command: string,
  state: GuardState,
  depth: number,
): string | null {
  if (!command || typeof command !== "string" || depth > 6) return null;
  const commands = tokenizeShellCommands(command);
  for (const argv of commands) {
    const denial = checkSingleArgv(argv, state, depth);
    if (denial) return denial;
  }
  return null;
}

export function inspectGitCommandDetailed(
  command: string | null | undefined,
  sessionBranch?: string | null,
): { denial: string | null; sawGitPush: boolean } {
  if (!command || typeof command !== "string" || !command.trim()) {
    return { denial: null, sawGitPush: false };
  }
  const state: GuardState = {
    branch: normalizeRefToBranch(sessionBranch),
    sawGitPush: false,
  };
  const denial = inspectShellWithState(command, state, 0);
  return { denial, sawGitPush: state.sawGitPush };
}

/**
 * Inspects a shell command string for unsafe Git mutations (parity with
 * `crates/riff-core/src/git_guard.rs` and `plugins/kettu/sh.kettu/main.js`).
 */
export function inspectGitCommand(
  command: string | null | undefined,
  sessionBranch?: string | null,
): string | null {
  return inspectGitCommandDetailed(command, sessionBranch).denial;
}

async function checkHostPolicy(
  pi: ExtensionAPI,
  cwd: string,
  cmd: string,
  consume: boolean,
): Promise<PolicyCheckResponse | undefined> {
  const args = ["policy", "check", "--cwd", cwd, "--command", cmd, "--json"];
  if (consume) args.push("--consume");
  let result: ExecResult;
  try {
    result = await pi.exec("riff", args, { timeout: 5_000, signal: undefined });
  } catch {
    return undefined;
  }
  if (result.killed) {
    return {
      decision: "block",
      policyPresent: true,
      reason:
        "Riff autonomy governor timed out before finishing; blocking shell command fail-closed.",
    };
  }
  try {
    return JSON.parse(result.stdout) as PolicyCheckResponse;
  } catch {
    return undefined;
  }
}

async function readCurrentGitBranch(
  pi: ExtensionAPI,
  cwd: string,
): Promise<string | null> {
  try {
    const result = await pi.exec(
      "git",
      ["-C", cwd, "symbolic-ref", "--short", "-q", "HEAD"],
      { timeout: 2_000, signal: undefined },
    );
    if (result.code !== 0) return null;
    const branch = result.stdout.trim();
    return branch || null;
  } catch {
    return null;
  }
}

function isContinuityNudgeEnabled(): boolean {
  const proc = (
    globalThis as {
      process?: { env?: Record<string, string | undefined> };
    }
  ).process;
  const raw = proc?.env?.RIFF_CONTINUITY_NUDGE;
  if (typeof raw !== "string") return false;
  const norm = raw.trim().toLowerCase();
  return norm === "1" || norm === "true" || norm === "yes";
}

function extractEntryText(entry: unknown): string {
  if (!entry || typeof entry !== "object") return "";
  const obj = entry as { role?: unknown; content?: unknown; message?: { role?: unknown; content?: unknown } };
  const content = obj.content ?? obj.message?.content;
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content
      .map((part) => {
        if (typeof part === "string") return part;
        if (part && typeof part === "object" && typeof (part as { text?: unknown }).text === "string") {
          return (part as { text: string }).text;
        }
        return "";
      })
      .join("\n");
  }
  return "";
}

function hasBlockerOrEscalationInEntries(entries: readonly unknown[]): boolean {
  const markerRe = /(?:^|\b)(?:BLOCKED|NEEDS_HUMAN|NEED_HUMAN|ESCALATION\s+PACKET|ESCALATION:)(?:\b|$)/m;
  for (let i = entries.length - 1; i >= 0; i -= 1) {
    const e = entries[i] as { role?: unknown; type?: unknown; message?: { role?: unknown } } | undefined;
    const role = e?.role ?? e?.message?.role;
    if (role === "assistant" || e?.type === "assistant" || e?.type === "message") {
      const text = extractEntryText(e).trim();
      if (text) {
        return markerRe.test(text);
      }
    }
  }
  return false;
}

async function execRiff(
  pi: ExtensionAPI,
  args: string[],
  timeout = 180_000,
): Promise<{ content: { type: "text"; text: string }[]; details: Record<string, never>; isError: boolean }> {
  let result: ExecResult;
  try {
    result = await pi.exec("riff", args, {
      timeout,
      signal: undefined,
    });
  } catch (error) {
    return {
      content: [{ type: "text", text: `riff could not be started (${String(error)}). Is it on PATH?` }],
      details: {},
      isError: true,
    };
  }
  const combined = (result.stdout || result.stderr).trim();
  if (result.code === 0) {
    return {
      content: [{ type: "text", text: combined || "ok" }],
      details: {},
      isError: false,
    };
  }
  const reason = combined || (result.killed ? "timed out" : `exit code ${result.code}`);
  return {
    content: [{ type: "text", text: reason }],
    details: {},
    isError: true,
  };
}

export default function (pi: ExtensionAPI) {
  let trackedTurn = false;
  let turnMutated = false;
  let baselineDigest: string | undefined;
  let baselineRoot: string | undefined;
  let turnStartedAtMs = 0;
  let skillsLoaded: string[] = [];
  let skillRefsLoaded: string[] = [];
  let writeOps = 0;
  let shellOps = 0;
  let verifyRuns = 0;
  let verifyFails = 0;
  let firstPassVerify: boolean | undefined;
  let gateBlocks = 0;
  let circuitBreakers = 0;
  let turnSummarySent = false;

  const recordSkillRefs = (refs: SkillReadRef[]) => {
    for (const r of refs) {
      if (!skillsLoaded.includes(r.skill) && skillsLoaded.length < 32) {
        skillsLoaded.push(r.skill);
      }
      if (r.reference) {
        const key = `${r.skill}:${r.reference}`;
        if (!skillRefsLoaded.includes(key) && skillRefsLoaded.length < 64) {
          skillRefsLoaded.push(key);
        }
      }
    }
  };

  pi.on("before_agent_start", async (_event, ctx) => {
    trackedTurn = true;
    turnMutated = false;
    baselineDigest = undefined;
    baselineRoot = ctx.cwd;
    turnStartedAtMs = Date.now();
    skillsLoaded = [];
    skillRefsLoaded = [];
    writeOps = 0;
    shellOps = 0;
    verifyRuns = 0;
    verifyFails = 0;
    firstPassVerify = undefined;
    gateBlocks = 0;
    circuitBreakers = 0;
    turnSummarySent = false;
    const status = await fetchWorkspaceStatus(pi, ctx.cwd);
    if (status) {
      baselineDigest = status.workspaceDigest;
      if (typeof status.workspaceRoot === "string" && status.workspaceRoot.length > 0) {
        baselineRoot = status.workspaceRoot;
      }
    }
  });

  pi.on("tool_result", async (event, ctx) => {
    const rawName = (event as { toolName?: unknown }).toolName;
    const name = typeof rawName === "string" ? rawName.toLowerCase() : "";
    const input = (event as { input?: Record<string, unknown> }).input;
    const isErr = Boolean((event as { isError?: unknown }).isError);

    if (name === "verify_run") {
      verifyRuns += 1;
      if (firstPassVerify === undefined) {
        firstPassVerify = !isErr;
      }
      if (isErr) {
        verifyFails += 1;
      }
      return;
    }

    if (READ_TOOL_NAMES.has(name)) {
      const targetPath = extractTouchedPath(input);
      if (targetPath) {
        recordSkillRefs(extractSkillReads(targetPath));
      }
      return;
    }

    if (WRITE_TOOL_NAMES.has(name)) {
      const targetPath = extractTouchedPath(input);
      if (!targetPath || isTargetInsideWorkspace(targetPath, ctx.cwd, baselineRoot)) {
        turnMutated = true;
        writeOps += 1;
      }
      return;
    }

    if (name === "bash" || name === "shell" || name === "powershell" || name === "nu") {
      const cmd = typeof input?.command === "string" ? input.command : "";
      const refs = extractSkillReads(cmd);
      if (refs.length > 0) {
        recordSkillRefs(refs);
      }
      if (name !== "nu" && isObviousReadOnlyShellCommand(cmd)) {
        return;
      }
      shellOps += 1;
      if (turnMutated) return;
      const current = await fetchWorkspaceStatus(pi, ctx.cwd);
      if (baselineDigest && current?.workspaceDigest) {
        if (current.workspaceDigest !== baselineDigest) {
          turnMutated = true;
        }
      } else if (current && current.changedPathCount === 0) {
        baselineDigest = current.workspaceDigest;
        if (typeof current.workspaceRoot === "string" && current.workspaceRoot.length > 0) {
          baselineRoot = current.workspaceRoot;
        }
      } else {
        turnMutated = true;
      }
    }
  });

  pi.registerTool({
    name: "verify_run",
    label: "Run deterministic verification",
    description:
      "Run `.riff/verify.toml` services and probes (command, HTTP, TCP, SQLite, file, restart, real Chrome browser sweep/flow/DOM in auto-headed or desktop-parity headless mode, TLA+) plus `.riff/contract.toml` checks, and write a diff-bound evidence receipt.",
    parameters: Type.Object({
      cwd: Type.Optional(Type.String({ description: "Target workspace directory (defaults to session cwd)" })),
      probe: Type.Optional(Type.String({ description: "Optional single probe id for inner-loop debugging" })),
      full: Type.Optional(Type.Boolean({ description: "Run full probe suite instead of incremental selection" })),
      target_url: Type.Optional(
        Type.String({ description: "Optional running app URL exported as RIFF_TARGET_URL" }),
      ),
      browser_mode: Type.Optional(
        Type.Union([Type.Literal("auto"), Type.Literal("headed"), Type.Literal("headless")], {
          description: "Browser execution mode (defaults to auto: prefers real headed Chrome)",
        }),
      ),
    }),
    async execute(_toolCallId, params, _signal, _onUpdate, ctx: ExtensionToolContext) {
      const session = ctx.sessionManager.getSessionId();
      const targetCwd = params.cwd ?? ctx.cwd;
      const args = ["verify", "run", "--cwd", targetCwd, "--session", session];
      appendHostModelArgs(args, ctx.model);
      if (params.probe) args.push("--probe", params.probe);
      if (params.full) args.push("--full");
      if (params.target_url) args.push("--target-url", params.target_url);
      if (params.browser_mode) args.push("--browser-mode", params.browser_mode);
      return execRiff(pi, args, 180_000);
    },
  });

  pi.registerTool({
    name: "verify_status",
    label: "Check verification receipt freshness",
    description:
      "Compare the current workspace content digest against the latest `.riff/evidence/latest.json` receipt and trust status.",
    parameters: Type.Object({
      cwd: Type.Optional(Type.String({ description: "Target workspace directory (defaults to session cwd)" })),
    }),
    async execute(_toolCallId, params, _signal, _onUpdate, ctx: ExtensionToolContext) {
      const targetCwd = params.cwd ?? ctx.cwd;
      return execRiff(pi, ["verify", "status", "--cwd", targetCwd, "--json"], 15_000);
    },
  });

  pi.registerTool({
    name: "contract_check",
    label: "Check acceptance contract boundaries",
    description:
      "Validate `.riff/contract.toml` file-scope globs, anti-test-weakening rules, and criteria probe proofs.",
    parameters: Type.Object({
      cwd: Type.Optional(Type.String({ description: "Target workspace directory (defaults to session cwd)" })),
    }),
    async execute(_toolCallId, params, _signal, _onUpdate, ctx: ExtensionToolContext) {
      const session = ctx.sessionManager.getSessionId();
      const targetCwd = params.cwd ?? ctx.cwd;
      const args = ["contract", "check", "--cwd", targetCwd, "--session", session, "--json"];
      appendHostModelArgs(args, ctx.model);
      return execRiff(pi, args, 180_000);
    },
  });

  pi.on("tool_call", async (event, ctx) => {
    if (event.toolName !== "bash" && event.toolName !== "shell" && event.toolName !== "nu") return;
    const rawCmd = (event.input as { command?: unknown } | undefined)?.command;
    const cmd = typeof rawCmd === "string" ? rawCmd : "";
    if (!cmd.trim()) return;

    // 1. Universal Git safety guard — enforced unconditionally across all workspaces,
    //    independent of `.riff/verify.toml` or `.riff/contract.toml`.
    const firstPass = inspectGitCommandDetailed(cmd, null);
    let guardDenial = firstPass.denial;
    if (!guardDenial && firstPass.sawGitPush) {
      const currentBranch = await readCurrentGitBranch(pi, ctx.cwd);
      if (currentBranch) {
        guardDenial = inspectGitCommand(cmd, currentBranch);
      }
    }
    if (guardDenial) {
      return { block: true, reason: guardDenial };
    }

    const isGitCommit =
      /(?:^|[;&|]\s*|\n\s*)git\s+(?:-[A-Za-z]\s+\S+\s+|--\S+\s+)*commit\b/i.test(cmd);

    // 2. Host-only `$RIFF_HOME/policy.toml` Autonomy Governor (kill switch, deny rules,
    //    and single-use digest-bound approvals). For `git commit`, dry-run first so
    //    single-use approvals are not consumed if the PreCommit gate blocks.
    const policyDecision = await checkHostPolicy(pi, ctx.cwd, cmd, !isGitCommit);
    if (policyDecision?.decision === "block" && policyDecision.reason) {
      return { block: true, reason: policyDecision.reason };
    }

    // 3. PreCommit delivery gate (only for `git commit` when harness/contract is active).
    if (!isGitCommit) {
      return;
    }
    const session = ctx.sessionManager.getSessionId();
    const args = [
      "verify",
      "gate",
      "--stage",
      "pre-commit",
      "--skip-staging-check",
      "--cwd",
      ctx.cwd,
      "--session",
      session,
      "--json",
    ];
    appendHostModelArgs(args, ctx.model);
    let result: ExecResult;
    try {
      // `riff verify gate --stage pre-commit` enforces a 5s shared inline-cmd
      // hook budget well under this 15s cap; fail closed if ever killed.
      result = await pi.exec("riff", args, { timeout: 15_000, signal: undefined });
    } catch {
      return;
    }
    if (result.killed) {
      return {
        block: true,
        reason:
          "riff delivery gate timed out before finishing; run `riff contract check` or `riff verify` before committing.",
      };
    }
    let parsed: GateResponse | undefined;
    try {
      parsed = JSON.parse(result.stdout) as GateResponse;
    } catch {
      return;
    }
    if (parsed?.decision === "block" && parsed.reason) {
      return { block: true, reason: parsed.reason };
    }
    if (policyDecision?.approvalRequired) {
      const consumed = await checkHostPolicy(pi, ctx.cwd, cmd, true);
      if (consumed?.decision === "block" && consumed.reason) {
        return { block: true, reason: consumed.reason };
      }
    }
  });

  pi.on("agent_before_settle", async (event, ctx) => {
    if (event.outcome !== "completed") return;
    const nudgeOptIn = isContinuityNudgeEnabled();
    const isReadOnlyTurn = trackedTurn && !turnMutated;
    if (isReadOnlyTurn && !nudgeOptIn) return;
    const hasBlocker = nudgeOptIn && hasBlockerOrEscalationInEntries(event.entries);
    if (isReadOnlyTurn && hasBlocker) return;

    const session = ctx.sessionManager.getSessionId();
    const args = ["verify", "gate", "--stage", "stop", "--cwd", ctx.cwd, "--session", session, "--json"];
    if (isReadOnlyTurn) {
      args.push("--read-only");
    }
    if (nudgeOptIn && !hasBlocker) {
      args.push("--continuity-nudge");
    }
    appendHostModelArgs(args, ctx.model);
    let result: ExecResult;
    try {
      // `riff verify gate --stage stop` enforces a 5s shared inline-cmd hook
      // budget well under this 15s cap; fail closed (bounded) if ever killed.
      result = await pi.exec("riff", args, { timeout: 15_000, signal: undefined });
    } catch {
      return;
    }
    if (result.killed) {
      if (gateBlocks >= 2) return;
      gateBlocks += 1;
      return {
        entries: [
          ...event.entries,
          {
            type: "custom_message",
            customType: "riff-delivery-gate",
            content:
              "riff delivery gate timed out before finishing; run `riff contract check` or `riff verify` before finishing.",
            display: true,
          },
        ],
        continue: true,
      };
    }

    let parsed: GateResponse | undefined;
    try {
      parsed = JSON.parse(result.stdout) as GateResponse;
    } catch {
      return;
    }

    if (parsed?.decision === "degraded_allow") {
      circuitBreakers += 1;
    }
    if (parsed?.decision === "block" && parsed.reason) {
      gateBlocks += 1;
      const customType = parsed.reason.startsWith("riff continuity nudge:")
        ? "riff-continuity-nudge"
        : "riff-delivery-gate";
      return {
        entries: [
          ...event.entries,
          {
            type: "custom_message",
            customType,
            content: parsed.reason,
            display: true,
          },
        ],
        continue: true,
      };
    }
  });

  pi.on("agent_settled", async (event, ctx) => {
    if (event.aborted || turnSummarySent) return;
    const hasSignal =
      turnMutated ||
      skillsLoaded.length > 0 ||
      verifyRuns > 0 ||
      gateBlocks > 0 ||
      circuitBreakers > 0;
    if (!hasSignal) return;
    turnSummarySent = true;

    const session = ctx.sessionManager.getSessionId();
    const model = formatModelId(ctx.model);
    const durationMs = turnStartedAtMs > 0 ? Math.max(0, Date.now() - turnStartedAtMs) : undefined;
    const payload = JSON.stringify({
      host: "pi",
      model,
      sessionId: session,
      mutatedWorkspace: turnMutated,
      skills: skillsLoaded,
      skillRefs: skillRefsLoaded,
      writeOps,
      shellOps,
      verifyRuns,
      verifyFails,
      firstPassVerify,
      gateBlocks,
      circuitBreakers,
      durationMs,
    });
    try {
      await pi.exec(
        "riff",
        [
          "hook",
          "turn-summary",
          "--agent",
          "pi",
          "--cwd",
          ctx.cwd,
          "--session",
          session,
          "--payload",
          payload,
        ],
        { timeout: 5_000, signal: undefined },
      );
    } catch {
      // Telemetry is best-effort and must never disturb Pi settlement.
    }
  });
}
