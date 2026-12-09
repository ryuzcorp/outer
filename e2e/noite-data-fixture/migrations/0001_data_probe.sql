-- The hosted data probe deploys this app and then drives D1/R2/DO through
-- Outer's adapter; this migration proves deploy-time D1 apply ran.
CREATE TABLE IF NOT EXISTS data_probe (
  id INTEGER PRIMARY KEY,
  note TEXT NOT NULL
);
INSERT INTO data_probe (id, note) VALUES (1, 'seeded-by-migration');
