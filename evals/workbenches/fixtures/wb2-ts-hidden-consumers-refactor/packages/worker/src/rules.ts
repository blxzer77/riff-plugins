import type { NotificationEvent } from "../../core/src/events.ts";

export interface RoutingRule {
  id: string;
  match_field: string;
  equals: string;
  set_priority?: "normal" | "high";
  add_tag?: string;
}

function resolveField(obj: unknown, dotPath: string): unknown {
  let cur: unknown = obj;
  for (const part of dotPath.split(".")) {
    if (cur == null || typeof cur !== "object") {
      return undefined;
    }
    cur = (cur as Record<string, unknown>)[part];
  }
  return cur;
}

export function applyRoutingRules(
  event: NotificationEvent,
  rules: RoutingRule[],
): NotificationEvent {
  let priority = event.priority ?? "normal";
  const tags = [...(event.tags ?? [])];
  for (const rule of rules) {
    if (resolveField(event, rule.match_field) === rule.equals) {
      if (rule.set_priority) {
        priority = rule.set_priority;
      }
      if (rule.add_tag && !tags.includes(rule.add_tag)) {
        tags.push(rule.add_tag);
      }
    }
  }
  return { ...event, priority, tags };
}
