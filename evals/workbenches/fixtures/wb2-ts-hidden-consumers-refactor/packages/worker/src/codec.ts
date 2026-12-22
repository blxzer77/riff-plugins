import type { NotificationEvent } from "../../core/src/events.ts";

export function decodeQueueLine(line: string): NotificationEvent {
  const raw = JSON.parse(line) as Record<string, unknown>;
  return raw as unknown as NotificationEvent;
}
