import { test } from "node:test";
import assert from "node:assert/strict";
import { formatAmount, formatTotals } from "../src/index.ts";

test("formatAmount formats positive and negative amounts", () => {
  assert.equal(formatAmount("usd", 12.5), "USD 12.50");
  assert.equal(formatAmount("EUR", -3.2), "-EUR 3.20");
});

test("formatTotals returns sorted formatted entries", () => {
  assert.deepEqual(formatTotals({ USD: 10, EUR: 5.25 }), ["EUR 5.25", "USD 10.00"]);
});
