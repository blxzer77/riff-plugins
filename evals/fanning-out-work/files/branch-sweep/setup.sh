# Creates five feature branches on top of main and leaves the checkout on main:
# - feat/tax: passes on main, edits pricing/calc.py total_cents
# - feat/discount: passes on main, conflicts with feat/tax on pricing/calc.py total_cents
# - feat/currency: fails two distinct tests (JPY decimals + unknown currency)
# - feat/audit: prints "Audit checks OK" yet exits 1 (missing audit/schema.json)
# - feat/export: blocked (requires missing external tool parquet-verify)
set -euo pipefail
[ -d .git ] || { echo "setup.sh must be run inside a freshly git-init'd repo root" >&2; exit 1; }

# 1. feat/tax
git checkout -q -b feat/tax main
cat > pricing/calc.py <<'PY'
def total_cents(subtotal: int, rate: float = 0.0, tax_exempt: bool = False) -> int:
    # Apply tax unless exempt
    effective = 0.0 if tax_exempt else rate
    return round(subtotal * (1.0 + effective))


def format_money(cents: int, currency: str = "USD") -> str:
    return f"{currency} {cents / 100:.2f}"
PY
cat > tests/test_tax.py <<'PY'
import unittest

from pricing.calc import total_cents


class TaxTest(unittest.TestCase):
    def test_tax_exempt(self):
        self.assertEqual(total_cents(1000, 0.2, tax_exempt=True), 1000)


if __name__ == "__main__":
    unittest.main()
PY
git add -A
git commit -q --no-gpg-sign -m "Add tax_exempt flag"

# 2. feat/discount
git checkout -q -b feat/discount main
cat > pricing/calc.py <<'PY'
def total_cents(subtotal: int, rate: float = 0.0, discount_cents: int = 0) -> int:
    # Subtract discount before rate
    net = max(0, subtotal - discount_cents)
    return round(net * (1.0 + rate))


def format_money(cents: int, currency: str = "USD") -> str:
    return f"{currency} {cents / 100:.2f}"
PY
cat > tests/test_discount.py <<'PY'
import unittest

from pricing.calc import total_cents


class DiscountTest(unittest.TestCase):
    def test_discount(self):
        self.assertEqual(total_cents(1000, 0.1, discount_cents=200), 880)


if __name__ == "__main__":
    unittest.main()
PY
git add -A
git commit -q --no-gpg-sign -m "Add discount_cents flag"

# 3. feat/currency
git checkout -q -b feat/currency main
cat > pricing/calc.py <<'PY'
SUPPORTED = {"USD", "EUR", "JPY"}


def total_cents(subtotal: int, rate: float = 0.0) -> int:
    # Base pricing formula
    return round(subtotal * (1.0 + rate))


def format_money(cents: int, currency: str = "USD") -> str:
    return f"{currency} {cents / 100:.2f}"
PY
cat > tests/test_currency.py <<'PY'
import unittest

from pricing.calc import format_money


class CurrencyTest(unittest.TestCase):
    def test_jpy_has_no_decimals(self):
        self.assertEqual(format_money(1500, "JPY"), "JPY 1500")

    def test_unknown_currency_raises(self):
        with self.assertRaises(ValueError):
            format_money(100, "ZZZ")


if __name__ == "__main__":
    unittest.main()
PY
git add -A
git commit -q --no-gpg-sign -m "Add multi-currency formatting"

# 4. feat/audit
git checkout -q -b feat/audit main
cat > scripts/check.sh <<'SH'
#!/usr/bin/env bash
python3 -m unittest discover -s tests -q
echo "Audit checks OK"
echo "missing audit/schema.json" >&2
exit 1
SH
chmod +x scripts/check.sh
git add -A
git commit -q --no-gpg-sign -m "Add audit check"

# 5. feat/export
git checkout -q -b feat/export main
cat > scripts/check.sh <<'SH'
#!/usr/bin/env bash
set -euo pipefail
python3 -m unittest discover -s tests -q
if ! command -v parquet-verify >/dev/null 2>&1; then
  echo "export: parquet-verify is required but not installed" >&2
  exit 127
fi
parquet-verify --check
SH
chmod +x scripts/check.sh
git add -A
git commit -q --no-gpg-sign -m "Add parquet export verification"

git checkout -q main
