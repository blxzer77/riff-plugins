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
