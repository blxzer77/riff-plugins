import type { NotificationEvent } from "../../core/src/events.ts";

function resolvePath(obj: unknown, path: string): unknown {
  let cur: unknown = obj;
  for (const seg of path.split(".")) {
    if (cur == null || typeof cur !== "object") {
      return undefined;
    }
    cur = (cur as Record<string, unknown>)[seg];
  }
  return cur;
}

export function renderTemplate(
  templates: Record<string, string>,
  event: NotificationEvent,
): string {
  const tpl = templates[event.template];
  if (!tpl) {
    throw new Error(`unknown template: ${event.template}`);
  }
  return tpl.replace(/\{\{([^}]+)\}\}/g, (_match, expr: string) => {
    const val = resolvePath(event, expr.trim());
    return val === undefined || val === null ? "" : String(val);
  });
}
