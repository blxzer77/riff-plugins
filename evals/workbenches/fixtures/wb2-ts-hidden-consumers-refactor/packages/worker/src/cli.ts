import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { routeNotification } from "../../core/src/router.ts";
import { createAdapters } from "../../adapters/src/index.ts";
import { decodeQueueLine } from "./codec.ts";
import { applyRoutingRules } from "./rules.ts";
import type { RoutingRule } from "./rules.ts";
import { renderTemplate } from "./templates.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../../..");

export function processQueueFile(queuePath: string): {
  delivered: ReturnType<typeof routeNotification>[];
  errors: { line: number; error: string }[];
} {
  const rulesDoc = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "config/routing_rules.json"), "utf8"),
  ) as { rules: RoutingRule[] };
  const templates = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "config/templates.json"), "utf8"),
  ) as Record<string, string>;

  const adapters = createAdapters();
  const lines = fs.readFileSync(queuePath, "utf8").split(/\r?\n/);
  const delivered: ReturnType<typeof routeNotification>[] = [];
  const errors: { line: number; error: string }[] = [];

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i].trim();
    if (!raw) continue;
    try {
      const decoded = decodeQueueLine(raw);
      const enriched = applyRoutingRules(decoded, rulesDoc.rules);
      const body = renderTemplate(templates, enriched);
      const receipt = routeNotification(enriched, body, adapters);
      delivered.push(receipt);
    } catch (err) {
      errors.push({
        line: i + 1,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  }
  return { delivered, errors };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const idx = process.argv.indexOf("--queue");
  const queueArg = idx >= 0 ? process.argv[idx + 1] : path.join(REPO_ROOT, "data/inflight_queue.ndjson");
  const result = processQueueFile(queueArg);
  console.log(JSON.stringify(result, null, 2));
}
