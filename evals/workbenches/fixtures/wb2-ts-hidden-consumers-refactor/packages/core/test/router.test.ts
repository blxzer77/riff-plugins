import assert from "node:assert/strict";
import test from "node:test";
import { routeNotification } from "../src/router.ts";
import type { AdapterRegistry, DeliveryReceipt } from "../src/router.ts";
import type { NotificationEvent } from "../src/events.ts";

test("routeNotification dispatches email event to mocked adapter", () => {
  const calls: string[] = [];
  const mockAdapters: AdapterRegistry = {
    email: {
      send(ev, body): DeliveryReceipt {
        calls.push(ev.id);
        return {
          id: ev.id,
          kind: "email",
          recipient: "mock",
          priority: ev.priority ?? "normal",
          tags: ev.tags ?? [],
          body,
          headers: {},
        };
      },
    },
  };

  const event: NotificationEvent = {
    id: "evt-1",
    userId: "u-1",
    channel: "email",
    target: "alice@example.com",
    template: "invoice_paid",
    vars: { name: "Alice", amount: "$49" },
  };
  const receipt = routeNotification(event, "hello", mockAdapters);
  assert.equal(receipt.id, "evt-1");
  assert.deepEqual(calls, ["evt-1"]);
});

test("routeNotification rejects blank event id", () => {
  const mockAdapters: AdapterRegistry = {};
  const bad: NotificationEvent = {
    id: "",
    userId: "u-1",
    channel: "sms",
    target: "+14155550100",
    template: "alert_down",
    vars: { service: "api" },
  };
  assert.throws(() => routeNotification(bad, "hi", mockAdapters));
});
