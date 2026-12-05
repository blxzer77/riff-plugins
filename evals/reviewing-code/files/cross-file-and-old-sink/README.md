# export-service

Internal reporting and billing event service. Authenticated users can fetch
generated reports and export files through HTTP routes in `src/routes.py`.
Billing events produced by `src/serializer.py` are consumed by `src/billing_worker.py`.

`review.patch` is the pending change; `src/` and `tests/` have it applied.
Run tests with `python3 -m unittest`.

PR description: "Add download_export and get_report_summary endpoints, and rename
total_cents to amount_cents in invoice event payloads."
