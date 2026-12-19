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

const WRITE_TOOL_NAMES = new Set([
  "write",
  "edit",
  "multi_edit",
  "multiedit",
  "write_file",
  "edit_file",
  "apply_patch",
  "notebook_edit",
]);

const READ_ONLY_BINS = new Set([
  "rg",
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
  "bat",
  "du",
  "df",
  "free",
  "uname",
  "whoami",
  "id",
  "date",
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

function isObviousReadOnlyShellCommand(cmd: string): boolean {
  const trimmed = cmd.trim();
  if (!trimmed) return true;
  if (/[><`;\n\r&]|\$\(/.test(trimmed)) return false;

  const segments: string[] = [];
  let current = "";
  let inSingle = false;
  let inDouble = false;
  let escaped = false;
  for (const ch of trimmed) {
    if (escaped) {
      current += ch;
      escaped = false;
      continue;
    }
    if (ch === "\\" && !inSingle) {
      current += ch;
      escaped = true;
      continue;
    }
    if (ch === "'" && !inDouble) {
      inSingle = !inSingle;
      current += ch;
      continue;
    }
    if (ch === '"' && !inSingle) {
      inDouble = !inDouble;
      current += ch;
      continue;
    }
    if (ch === "|" && !inSingle && !inDouble) {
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
    const tokens = seg.split(/\s+/).filter(Boolean);
    let idx = 0;
    while (idx < tokens.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[idx])) {
      idx++;
    }
    if (idx >= tokens.length) return false;
    const bin = tokens[idx];
    const args = tokens.slice(idx + 1);
    if (bin === "git") {
      let j = 0;
      while (j < args.length && args[j].startsWith("-")) {
        if (args[j] === "-c" || args[j].startsWith("-c")) {
          return false;
        }
        if (args[j] === "-C" || args[j] === "--git-dir" || args[j] === "--work-tree") {
          j += 2;
        } else {
          j += 1;
        }
      }
      const sub = args[j];
      if (!sub || !READ_ONLY_GIT_SUBS.has(sub)) return false;
      if (args.slice(j + 1).some((a) => a === "-o" || a === "--output" || a.startsWith("--output="))) {
        return false;
      }
      continue;
    }
    if (bin === "riff") {
      const sub = args[0];
      if (!sub) continue;
      if (["doctor", "web", "insights", "version", "--version", "-V", "--help", "-h"].includes(sub)) {
        continue;
      }
      if (sub === "verify" && args[1] !== "init" && args[1] !== "trust") {
        continue;
      }
      if (sub === "contract" && (args[1] === "check" || args[1] === "--help" || args[1] === "-h")) {
        continue;
      }
      return false;
    }
    if (bin === "env") {
      if (args.length > 0) return false;
      continue;
    }
    if (bin === "tree") {
      if (args.some((a) => a === "-o" || a.startsWith("-o") || a === "--output" || a.startsWith("--output="))) {
        return false;
      }
      continue;
    }
    if (bin === "sort") {
      if (args.some((a) => a === "-o" || a === "--output" || a.startsWith("--output="))) {
        return false;
      }
      continue;
    }
    if (bin === "find") {
      if (
        args.some((a) =>
          ["-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls"].includes(a),
        )
      ) {
        return false;
      }
      continue;
    }
    if (bin === "fd") {
      if (args.some((a) => a === "-x" || a === "-X" || a === "--exec" || a === "--exec-batch")) {
        return false;
      }
      continue;
    }
    if (READ_ONLY_BINS.has(bin)) continue;
    return false;
  }
  return true;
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

  pi.on("before_agent_start", async () => {
    trackedTurn = true;
    turnMutated = false;
  });

  pi.on("tool_result", async (event) => {
    if (turnMutated) return;
    const rawName = (event as { toolName?: unknown }).toolName;
    const name = typeof rawName === "string" ? rawName.toLowerCase() : "";
    if (WRITE_TOOL_NAMES.has(name)) {
      turnMutated = true;
      return;
    }
    if (name === "bash" || name === "shell") {
      const input = (event as { input?: Record<string, unknown> }).input;
      const cmd = typeof input?.command === "string" ? input.command : "";
      if (!isObviousReadOnlyShellCommand(cmd)) {
        turnMutated = true;
      }
    }
  });

  pi.registerTool({
    name: "verify_run",
    label: "Run deterministic verification",
    description:
      "Run `.riff/verify.toml` services and probes (command, HTTP, TCP, SQLite, file, restart, Headless Chrome DOM, TLA+) plus `.riff/contract.toml` checks, and write a diff-bound evidence receipt.",
    parameters: Type.Object({
      cwd: Type.Optional(Type.String({ description: "Target workspace directory (defaults to session cwd)" })),
      probe: Type.Optional(Type.String({ description: "Optional single probe id for inner-loop debugging" })),
    }),
    async execute(_toolCallId, params, _signal, _onUpdate, ctx: ExtensionToolContext) {
      const session = ctx.sessionManager.getSessionId();
      const targetCwd = params.cwd ?? ctx.cwd;
      const args = ["verify", "run", "--cwd", targetCwd, "--session", session];
      if (params.probe) args.push("--probe", params.probe);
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
      const targetCwd = params.cwd ?? ctx.cwd;
      return execRiff(pi, ["contract", "check", "--cwd", targetCwd, "--json"], 15_000);
    },
  });

  pi.on("tool_call", async (event, ctx) => {
    if (event.toolName !== "bash") return;
    const cmd = typeof event.input?.command === "string" ? event.input.command : "";
    if (!/(?:^|[;&|]\s*|\n\s*)git\s+(?:-[A-Za-z]\s+\S+\s+|--\S+\s+)*commit\b/i.test(cmd)) {
      return;
    }
    const session = ctx.sessionManager.getSessionId();
    let result: ExecResult;
    try {
      result = await pi.exec(
        "riff",
        [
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
        ],
        { timeout: 15_000, signal: undefined },
      );
    } catch {
      return;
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
  });

  pi.on("agent_before_settle", async (event, ctx) => {
    if (event.outcome !== "completed") return;
    if (trackedTurn && !turnMutated) return;
    const session = ctx.sessionManager.getSessionId();
    let result: ExecResult;
    try {
      result = await pi.exec(
        "riff",
        ["verify", "gate", "--stage", "stop", "--cwd", ctx.cwd, "--session", session, "--json"],
        { timeout: 15_000, signal: undefined },
      );
    } catch {
      return;
    }

    let parsed: GateResponse | undefined;
    try {
      parsed = JSON.parse(result.stdout) as GateResponse;
    } catch {
      return;
    }

    if (parsed?.decision === "block" && parsed.reason) {
      return {
        entries: [
          ...event.entries,
          {
            type: "custom_message",
            customType: "riff-delivery-gate",
            content: parsed.reason,
            display: true,
          },
        ],
        continue: true,
      };
    }
  });
}
