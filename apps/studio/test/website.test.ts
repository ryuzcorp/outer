import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { unzipSync } from "fflate";
import { chromium } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { readExample } from "../../../packages/areia/test/example.ts";
import { websiteZip } from "../editor/outer/zip.ts";
import { buildAndServe, run } from "./serve.ts";
import type { Served } from "./serve.ts";

let directory: string;
let site: Served;

/** Do what a user does with the download: unzip, install, build, open. */
beforeAll(async () => {
  directory = await mkdtemp(path.join(tmpdir(), "areia-website-"));
  const zip = await websiteZip(await readExample("launch"), "launch");
  const files = unzipSync(new Uint8Array(await zip.arrayBuffer()));

  await Promise.all(
    Object.entries(files).map(async ([name, content]) => {
      const file = path.join(directory, name);
      await mkdir(path.dirname(file), { recursive: true });
      await writeFile(file, content);
    }),
  );

  const project = path.join(directory, "launch");
  await run("bun", ["install"], project);
  site = await buildAndServe(project, 5255);
  await run("bunx", ["tsc", "--noEmit"], project);
}, 300_000);

afterAll(async () => {
  site?.stop();
  await rm(directory, { force: true, recursive: true });
});

test("the website shows its content without JavaScript", async () => {
  const browser = await chromium.launch();
  const page = await browser.newPage({ javaScriptEnabled: false });
  await page.goto(site.url);

  expect(await page.locator("h1").textContent()).toBe("One island, three shores");
  expect(await page.title()).toContain("Launch");
  await browser.close();
});

test("the website moves, reacts and loads everything it needs", async () => {
  const browser = await chromium.launch();
  const page = await browser.newPage();
  const problems: string[] = [];
  page.on("pageerror", ({ message }) => problems.push(message));
  page.on("response", (response) => {
    if (!response.ok()) {
      problems.push(`${response.status()} ${response.url()}`);
    }
  });
  await page.goto(site.url);

  expect(await page.evaluate(() => document.getAnimations().length)).toBeGreaterThan(0);
  // The clip opens by itself, without the editor's clock.
  await page.locator("li").first().waitFor({ timeout: 5000 });
  await page.getByRole("button").click();
  await page.getByText("Waves: 1").waitFor();
  expect(problems).toEqual([]);
  await browser.close();
});
