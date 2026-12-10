-- Name the resource an app data intent admits (stack spec §7 phase 4).
--
-- `app_data_intent` was created for console R2 mutations, where every row is
-- an R2 write and only the operation matters. Native console D1 writes,
-- bulk deletes and restores use the same durable barrier: a `cello d1
-- execute` is admitted by the migration fence, sent to a live node, and can
-- still settle after the request is gone. They therefore arm the same table,
-- but an operator reading the rows must be able to tell which resource an
-- unresolved mutation touched.
--
-- `operation` keeps its existing vocabulary: `put` is a write that applies
-- or overwrites (`insert`, `update`, or a restore that rewrites the
-- database) and `delete` removes rows. This migration only adds the resource
-- label; it does not rebuild the table, and rows armed before it default to
-- `r2`, which is exactly what they were.

ALTER TABLE app_data_intent
  ADD COLUMN asset TEXT NOT NULL DEFAULT 'r2' CHECK (asset IN ('r2', 'd1'));
