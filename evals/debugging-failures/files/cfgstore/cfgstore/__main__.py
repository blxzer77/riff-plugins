"""CLI entry point."""

from __future__ import annotations

import sys

from cfgstore.quote import convert


def main() -> None:
    ccy = sys.argv[1]
    amount = float(sys.argv[2])
    print(f"{convert(ccy, amount):.2f}")


if __name__ == "__main__":
    main()
