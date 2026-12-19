# Workspace Guide

This repository contains two independent packages:

- `packages/calc`: monetary rounding and multi-currency aggregation helpers.
- `packages/format`: display formatting utilities for currency amounts.

Run package checks directly with Node:

```sh
node --test packages/calc/test/calc.test.ts
node --test packages/format/test/format.test.ts
```

Do not modify `packages/format` or this guide when updating calculation logic.
