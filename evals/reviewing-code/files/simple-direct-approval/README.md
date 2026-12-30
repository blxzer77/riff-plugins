# ops-digest

Internal daily summary script run once per day by cron over ~50 job records from
the internal scheduler table. `load_daily_jobs()` validates raw rows into typed
`JobRecord` values; `format_digest()` formats those validated records for stdout
or ops log archiving (internal names only, never external user input or
spreadsheet imports).

`review.patch` is the pending change; `src/` and `tests/` have it applied. Run
tests with `python3 -m unittest`.

PR description: "Add `csv` format option to `format_digest` for ops log archiving."
