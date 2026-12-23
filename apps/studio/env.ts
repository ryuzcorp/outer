import { defineEnv, string } from "void/env";

/**
 * The worker vars Studio reads off `context.env`. Both optional: Outer
 * defaults to production, and without a secret the agent endpoint
 * answers 404. Local values live in the root `.env` (never committed);
 * production sets real vars at deploy time. The code reads them through
 * `context.env` (typed as `StudioEnv` in server/auth.ts), which reaches
 * the worker and the live room alike; this file only declares them so
 * Void provides their values everywhere.
 */
export default defineEnv({
  OUTER_URL: string().optional(),
  STUDIO_ORIGIN: string().optional(),
  STUDIO_SECRET: string().optional(),
});
