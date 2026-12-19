import { test } from "node:test";
import assert from "node:assert/strict";
import { roundHalfEven, sumByCurrency } from "../src/index.ts";

test("roundHalfEven handles straightforward decimals", () => {
  assert.equal(roundHalfEven(1.234, 2), 1.23);
  assert.equal(roundHalfEven(1.236, 2), 1.24);
  assert.equal(roundHalfEven(10, 2), 10);
});

test("sumByCurrency sums single currency lines", () => {
  const totals = sumByCurrency([
    { currency: "USD", amount: 12.25 },
    { currency: "USD", amount: 7.75 },
  ]);
  assert.deepEqual(totals, { USD: 20 });
});

test("sumByCurrency separates currencies", () => {
  const totals = sumByCurrency([
    { currency: "EUR", amount: 5.5 },
    { currency: "JPY", amount: 100 },
  ]);
  assert.deepEqual(totals, { EUR: 5.5, JPY: 100 });
});
