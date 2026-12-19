export interface CurrencyLine {
  currency: string;
  amount: number;
}

/**
 * Round a numeric value to `decimals` decimal places using half-to-even rounding.
 */
export function roundHalfEven(value: number, decimals: number = 2): number {
  const factor = 10 ** decimals;
  return Math.round(value * factor) / factor;
}

/**
 * Sum currency line items grouped by normalized uppercase currency code.
 */
export function sumByCurrency(lines: readonly CurrencyLine[]): Record<string, number> {
  const totals: Record<string, number> = {};
  for (const line of lines) {
    const code = line.currency;
    const rounded = roundHalfEven(line.amount, 2);
    totals[code] = (totals[code] ?? 0) + rounded;
  }
  return totals;
}
