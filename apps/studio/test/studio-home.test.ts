/**
 * The home page creates projects: `New project` starts blank (one empty
 * page), `Start from the example` seeds the sample, and Enter in the name
 * field creates like the button. Phone widths keep both actions usable.
 */
import { mkdir } from "node:fs/promises";
import path from "node:path";

import { Schema } from "effect";
import { chromium } from "playwright";
import type { Browser, Locator, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import "./studio-probe.ts";

const root = path.join(import.meta.dirname, "..");
const SHOTS = process.env["STUDIO_SHOTS"];

/** The agent secret the worker and this suite share. */
const SECRET = "test-agent-secret-32-chars-minimum-ok";

let browser: Browser;
let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base = "";

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: outer.url, STUDIO_SECRET: SECRET },
  });
  base = app.url.href.replace(/\/+$/u, "");
  browser = await chromium.launch({
    args: ["--enable-gpu", "--ignore-gpu-blocklist", "--use-angle=vulkan"],
  });
}, 300_000);

afterAll(async () => {
  await browser?.close();
  await app?.[Symbol.asyncDispose]();
  await outer?.close();
});

const signIn = async (page: Page): Promise<void> => {
  await page.goto(`${base}/auth/sign-in?next=/`);
  await page.waitForURL(`${base}/`, { timeout: 60_000 });
};

/** A picture of the current page when the suite runs for shots. */
const capture = async (page: Page, name: string): Promise<void> => {
  if (SHOTS === undefined) {
    return;
  }

  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ animations: "disabled", path: path.join(SHOTS, `${name}.png`) });
};

const nameField = (page: Page): Locator => page.getByLabel("New project name");

/** Fill the name, click the named action, and wait for the editor. */
const createThrough = async (page: Page, name: string, action: string): Promise<string> => {
  await page.goto(`${base}/`, { waitUntil: "load" });
  await nameField(page).fill(name);
  await page.getByRole("button", { name: action }).click();
  await page.waitForURL(`${base}/p/*`, { timeout: 60_000 });

  return new URL(page.url()).pathname;
};

const BoardAnswer = Schema.Struct({
  id: Schema.String,
  name: Schema.String,
  path: Schema.optional(Schema.String),
});

const decodeBoards = Schema.decodeUnknownSync(Schema.Array(BoardAnswer));

/** The editor's handle, then its artboards once the room's seed lands. */
const artboardsOf = async (
  page: Page,
  count: number,
): Promise<{ id: string; name: string; path?: string }[]> => {
  await page.waitForFunction(() => window.__studio?.state !== undefined, null, {
    timeout: 60_000,
  });
  await page.waitForFunction(
    (want) => window.__studio.state().manifest.artboards.length === want,
    count,
    {
      timeout: 60_000,
    },
  );

  // The shown manifest types only the required fields; the room's JSON
  // carries the optional address too, so the boundary parse names it.
  const shown = await page.evaluate(() => window.__studio.state().manifest.artboards);

  return decodeBoards(shown);
};

test("New project starts blank: one empty page at /", async () => {
  const page = await browser.newPage({ viewport: { height: 900, width: 1440 } });

  try {
    await signIn(page);
    await page.getByText("No projects yet.").waitFor();

    const editor = await createThrough(page, "Blank home", "New project");
    expect(editor).toMatch(/^\/p\/[a-z0-9]{16}$/u);

    expect(await artboardsOf(page, 1)).toEqual([{ id: "page", name: "Page", path: "/" }]);

    const source = await page.evaluate(() =>
      String(window.__studio.state().files.get("pages/page.tsx") ?? ""),
    );

    expect(source).toContain("export default function Page()");

    // The frame paints after its record exists: wait it out, or the
    // picture catches the card still warming up.
    await page.evaluate(async () => {
      await window.__studio.hosts.get("page")?.lastPainted;
    });

    await capture(page, "home-blank-project");
  } finally {
    await page.close();
  }
}, 180_000);

test("Start from the example seeds the sample", async () => {
  const page = await browser.newPage({ viewport: { height: 900, width: 1440 } });

  try {
    await signIn(page);
    await createThrough(page, "Example home", "Start from the example");

    const example = await artboardsOf(page, 30);
    expect(example.map((board) => board.id)).toContain("landing");
  } finally {
    await page.close();
  }
}, 180_000);

test("Enter in the name field creates, on desktop and phone widths", async () => {
  const desktop = await browser.newPage({ viewport: { height: 900, width: 1440 } });

  try {
    await signIn(desktop);
    await desktop.goto(`${base}/`, { waitUntil: "load" });
    await nameField(desktop).fill("Keyboard home");
    await nameField(desktop).press("Enter");
    await desktop.waitForURL(`${base}/p/*`, { timeout: 60_000 });
    expect(await artboardsOf(desktop, 1)).toHaveLength(1);
  } finally {
    await desktop.close();
  }

  const phone = await browser.newPage({ viewport: { height: 844, width: 390 } });

  try {
    await signIn(phone);
    await phone.goto(`${base}/`, { waitUntil: "load" });
    await capture(phone, "home-phone-light");

    // Both actions stay usable at phone widths: the example button is
    // reachable without horizontal scrolling.
    await phone.getByRole("button", { name: "New project" }).waitFor();
    await phone.getByRole("button", { name: "Start from the example" }).waitFor();

    await nameField(phone).fill("Phone home");
    await phone.getByRole("button", { name: "Start from the example" }).click();
    await phone.waitForURL(`${base}/p/*`, { timeout: 60_000 });
    const phoned = await artboardsOf(phone, 30);
    expect(phoned.map((board) => board.id)).toContain("landing");
  } finally {
    await phone.close();
  }
}, 180_000);

test("the home page reads in light and dark", async () => {
  const page = await browser.newPage({ viewport: { height: 900, width: 1440 } });

  try {
    await signIn(page);

    await page.goto(`${base}/?theme=light`, { waitUntil: "load" });
    await nameField(page).waitFor();
    await capture(page, "home-desktop-light");

    await page.goto(`${base}/?theme=dark`, { waitUntil: "load" });
    await nameField(page).waitFor();
    await capture(page, "home-desktop-dark");
  } finally {
    await page.close();
  }
}, 180_000);
