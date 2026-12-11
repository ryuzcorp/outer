-- Tenant-hit counter for the real-wire edge contract (see `hit` at the end
-- of index.ts): one row per request that reached the worker, except the
-- `/__hits` counter read itself, so the contract can prove a product-owned
-- edge path (the abuse report) never touched the tenant.
CREATE TABLE IF NOT EXISTS hit (id INTEGER PRIMARY KEY AUTOINCREMENT);
