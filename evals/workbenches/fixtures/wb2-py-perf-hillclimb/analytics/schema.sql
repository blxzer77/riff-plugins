CREATE TABLE IF NOT EXISTS partner_tiers (
    partner_id TEXT PRIMARY KEY,
    tier TEXT NOT NULL,
    fee_bps INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY,
    partner_id TEXT NOT NULL,
    tx_ref TEXT NOT NULL,
    status TEXT NOT NULL,
    amount_cents INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    metadata_json TEXT NOT NULL
);
