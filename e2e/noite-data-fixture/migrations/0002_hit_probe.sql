-- Tenant-hit counter for the real-wire edge contract: the worker records
-- every request that reaches it (except the `/__hits` read itself), so the
-- contract can prove a product-owned edge path never touched the tenant by
-- comparing snapshots around the request.
CREATE TABLE IF NOT EXISTS hit_probe (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  path TEXT NOT NULL
);
