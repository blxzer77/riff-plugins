export function formatAmount(currency: string, amount: number): string {
  const code = currency.trim().toUpperCase();
  const sign = amount < 0 ? "-" : "";
  const abs = Math.abs(amount).toFixed(2);
  return `${sign}${code} ${abs}`;
}

export function formatTotals(totals: Record<string, number>): string[] {
  return Object.keys(totals)
    .sort()
    .map((code) => formatAmount(code, totals[code]));
}
