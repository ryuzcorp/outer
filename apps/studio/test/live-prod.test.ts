import { readdir, readFile } from "node:fs/promises";
import path from "node:path";

import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { buildAndServe } from "./serve.ts";
import type { Served } from "./serve.ts";

/**
 * The production gate: without a baked-in setup token the provisioning
 * route must 404 and hand out no token. Real sign-in plugs in here, so a
 * tokenless build must be inert, not open.
 */

const root = path.join(import.meta.dirname, "..");
let app: Served;

beforeAll(async () => {
  // Delete the token even when the ambient shell carries one for the
  // proofs: this build must behave like production, with no setup path.
  app = await buildAndServe(root, 5256, {
    VITE_STUDIO_SETUP_TOKEN: undefined,
  });
}, 240_000);

afterAll(() => {
  app?.stop();
});

test("a build without a setup token never provisions a project", async () => {
  const provision = await fetch(`${app.url}/studio/projects`, {
    body: JSON.stringify({ name: "prodprobe" }),
    headers: { "content-type": "application/json" },
    method: "POST",
  });

  expect(provision.status).toBe(404);
  expect(await provision.json()).toEqual({ error: "not found" });

  // A forged setup header changes nothing: the gate is compiled out, not
  // compared against.
  const forged = await fetch(`${app.url}/studio/projects`, {
    body: JSON.stringify({ name: "prodprobe" }),
    headers: {
      "content-type": "application/json",
      "x-setup-token": "prodprobe-token",
    },
    method: "POST",
  });

  expect(forged.status).toBe(404);
  expect(await forged.json()).toEqual({ error: "not found" });

  // Rotation needs a live project token, and none can be minted here.
  const rotated = await fetch(`${app.url}/studio/projects`, {
    body: JSON.stringify({ name: "prodprobe", rotate: true }),
    headers: {
      authorization: "Bearer prodprobe-token",
      "content-type": "application/json",
    },
    method: "POST",
  });

  expect(rotated.status).toBe(404);
  expect(await rotated.json()).toEqual({ error: "not found" });

  // The live page answers 404 too: no project opens without the setup path.
  const page = await fetch(`${app.url}/p/prodprobe`);

  expect(page.status).toBe(404);

  // The editor bundle never learned the fragment key: no shipped code
  // reads it, so a tokenless build cannot be aimed at a live project.
  const assets = path.join(root, "dist", "client", "assets");
  const entries = await readdir(assets);
  const scripts = entries.filter((name) => name.endsWith(".js"));

  expect(scripts.length).toBeGreaterThan(0);

  for (const script of scripts) {
    // eslint-disable-next-line no-await-in-loop -- one small read per bundle, in order.
    const code = await readFile(path.join(assets, script), "utf-8");

    expect(code).not.toContain("#key=");
  }
}, 60_000);
