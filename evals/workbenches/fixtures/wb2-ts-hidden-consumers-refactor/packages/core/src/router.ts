import { validateEvent } from "./events.ts";
import type { NotificationEvent } from "./events.ts";

export interface DeliveryReceipt {
  id: string;
  kind: string;
  recipient: string;
  priority: "normal" | "high";
  tags: string[];
  body: string;
  headers: Record<string, string>;
}

export interface ChannelAdapter {
  send(event: NotificationEvent, renderedBody: string): DeliveryReceipt;
}

export type AdapterRegistry = Record<string, ChannelAdapter>;

export function routeNotification(
  event: NotificationEvent,
  renderedBody: string,
  adapters: AdapterRegistry,
): DeliveryReceipt {
  validateEvent(event);
  const adapter = adapters[event.channel];
  if (!adapter) {
    throw new Error(`no adapter registered for channel: ${String(event.channel)}`);
  }
  return adapter.send(event, renderedBody);
}
