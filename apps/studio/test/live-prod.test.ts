import { readdir, readFile } from "node:fs/promises";
import path from "node:path";

import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { buildAndServe } from "./serve.ts";
import type { Served } from "./serve.ts";

/**
 * The production gate: without a session the provisioning route refuses
 * and creates nothing. There is no setup path anymore: sign-in owns the
 * only key, so an unsigned build is inert, not open.
 */

const root = path.join(import.meta.dirname, "..");
let app: Served;

beforeAll(async () => {
  app = await buildAndServe(root, 5256, {});
}, 240_000);

afterAll(() => {
  app?.stop();
});

test("an unsigned build never provisions a project", async () => {
  const provision = await fetch(`${app.url}/studio/projects`, {
    body: JSON.stringify({ name: "prodprobe" }),
    headers: { "content-type": "application/json" },
    method: "POST",
  });

  expect(provision.status).toBe(401);

  // A bearer token is for the MCP endpoint, not pages: it provisions
  // nothing here either.
  const bearer = await fetch(`${app.url}/studio/projects`, {
    body: JSON.stringify({ name: "prodprobe" }),
    headers: {
      authorization: "Bearer prodprobe-token",
      "content-type": "application/json",
    },
    method: "POST",
  });

  expect(bearer.status).toBe(401);

  // An unknown project stays a 404, signed out or not.
  const page = await fetch(`${app.url}/p/prodprobe`);

  expect(page.status).toBe(404);

  // The editor bundle learned no secret path: neither the fragment key
  // nor a baked-in token name ships, so an unsigned build is inert.
  const assets = path.join(root, "dist", "client", "assets");
  const entries = await readdir(assets);
  const scripts = entries.filter((name) => name.endsWith(".js"));

  expect(scripts.length).toBeGreaterThan(0);

  for (const script of scripts) {
    // eslint-disable-next-line no-await-in-loop -- one small read per bundle, in order.
    const code = await readFile(path.join(assets, script), "utf-8");

    expect(code).not.toContain("#key=");
    expect(code).not.toContain("VITE_STUDIO_SETUP_TOKEN");
  }
}, 60_000);
