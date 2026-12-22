import type { NotificationEvent } from "../../core/src/events.ts";
import type { AdapterRegistry, DeliveryReceipt } from "../../core/src/router.ts";

export function createAdapters(): AdapterRegistry {
  return {
    email: {
      send(event: NotificationEvent, renderedBody: string): DeliveryReceipt {
        return {
          id: event.id,
          kind: "email",
          recipient: event.target,
          priority: event.priority ?? "normal",
          tags: [...(event.tags ?? [])],
          body: renderedBody,
          headers: { "x-channel": "email" },
        };
      },
    },
    sms: {
      send(event: NotificationEvent, renderedBody: string): DeliveryReceipt {
        return {
          id: event.id,
          kind: "sms",
          recipient: event.target,
          priority: event.priority ?? "normal",
          tags: [...(event.tags ?? [])],
          body: renderedBody,
          headers: { "x-channel": "sms" },
        };
      },
    },
    webhook: {
      send(event: NotificationEvent, renderedBody: string): DeliveryReceipt {
        return {
          id: event.id,
          kind: "webhook",
          recipient: event.target,
          priority: event.priority ?? "normal",
          tags: [...(event.tags ?? [])],
          body: renderedBody,
          headers: {
            "x-channel": "webhook",
            "content-type": "application/json",
          },
        };
      },
    },
  };
}
