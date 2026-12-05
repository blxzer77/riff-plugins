# billing-migrations

SQLite schema migrations for the billing database.

    python3 scripts/migrate.py <db_path>

`data/prod_copy_v1.sqlite` is an anonymized snapshot of the v1 production schema
and sample rows. Tests: `python3 -m unittest discover -s tests`. Issues live in `tickets/`.
