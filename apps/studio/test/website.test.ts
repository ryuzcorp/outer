/**
 * The downloaded website, the way a person gets it: unzip, install, run the
 * template's own `check` (format, lint, tests, build, types), open, click.
 */
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import type { PageArtboard } from "areia/website";
import { unzipSync } from "fflate";
import { chromium } from "playwright";
import type { Browser, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { readExample } from "../../../packages/areia/test/example.ts";
import { websiteZip } from "../editor/outer/zip.ts";
import { run, serve } from "./serve.ts";
import type { Served } from "./serve.ts";

declare global {
  interface Window {
    /** Set by a test: a full page load forgets it. */
    stayed?: boolean;
  }
}

let directory: string;
let site: Served;
let browser: Browser;
let written: string[];

/** Written the way an edit leaves it, not the way a formatter would. */
const HOME = `import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

import { band } from "../ui.tsx";

const styles = stylex.create({ title: { fontSize: 48 } });

export default function Home() {
  const likes = atom(0);
  return (
    <main style={{ fontFamily: "system-ui, sans-serif" }}>
      <h1 {...stylex.attrs(styles.title)}>Harbour home</h1>
      <nav><a href="/pricing">Pricing</a>  <a href="/blog/post">Post</a> <a href="/launch">Launch</a></nav>
      <button type="button" onclick={()=>likes.update((n: number)=>n+1)}>Likes: {likes}</button>
      <div {...stylex.attrs(band.box)} data-band="">as wide as the window</div>
    </main>
  );
}
`;

const UI = `import * as stylex from "@stylexjs/stylex";

export const band = stylex.create({ box: { backgroundColor: "#0ea5e9", color: "#fff", padding: 24 } });
`;

const PRICING = `export default function Pricing() {
  return (
    <main>
      <h1>Prices in kroner</h1>
      <a href="/">Home</a>
    </main>
  );
}
`;

const POST = `import logo from "../logo.png";

export default function Post() {
  return (
    <main>
      <h1>The ferry post</h1>
      <img alt="logo" src={logo} width="40" height="40" />
      <a href="/">Home</a>
    </main>
  );
}
`;

const LOGO = Uint8Array.from(
  Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    "base64",
  ),
);

const artboard = (name: string, file: string, address: string, x: number): PageArtboard => ({
  file,
  name,
  path: address,
  x,
  y: 0,
});

const PAGES = [
  artboard("Home", "pages/home.tsx", "/", 0),
  artboard("Pricing", "pages/pricing.tsx", "/pricing", 100),
  artboard("The ferry post", "pages/post.tsx", "/blog/post", 200),
  artboard("Launch", "launch.composition.tsx", "/launch", 300),
  // No address: not a page, and its file stays out.
  { file: "pages/poster.tsx", name: "Poster", x: 400, y: 0 },
];

beforeAll(async () => {
  directory = await mkdtemp(path.join(tmpdir(), "areia-website-"));

  const files = new Map([
    ...(await readExample("launch")),
    ["pages/home.tsx", HOME],
    ["pages/pricing.tsx", PRICING],
    ["pages/post.tsx", POST],
    ["pages/poster.tsx", "export default () => <p>poster</p>;\n"],
    ["ui.tsx", UI],
    ["logo.png", LOGO],
  ]);

  const zip = await websiteZip(files, PAGES, "launch");
  const unzipped = unzipSync(new Uint8Array(await zip.arrayBuffer()));
  written = Object.keys(unzipped);

  await Promise.all(
    Object.entries(unzipped).map(async ([name, content]) => {
      const file = path.join(directory, name);
      await mkdir(path.dirname(file), { recursive: true });
      await writeFile(file, content);
    }),
  );

  const project = path.join(directory, "launch");
  await run("bun", ["install"], project);
  await run("bun", ["run", "check"], project);
  site = await serve(project, 5255);
  browser = await chromium.launch();
}, 300_000);

afterAll(async () => {
  await browser?.close();
  site?.stop();
  await rm(directory, { force: true, recursive: true });
});

test("only the files the pages use travel", () => {
  expect(written).toContain("launch/pages/blog/post/index.tsx");
  expect(written).toContain("launch/pages/_site/logo.png");
  expect(written.filter((name) => name.includes("poster"))).toEqual([]);
});

test("a page shows its content without JavaScript, titled by its artboard", async () => {
  const page = await browser.newPage({ javaScriptEnabled: false });
  await page.goto(`${site.url}/blog/post`);

  expect(await page.locator("h1").textContent()).toBe("The ferry post");
  expect(await page.title()).toBe("The ferry post");
  await page.close();
});

/** Errors and failed requests seen while clicking. */
const watch = (page: Page): string[] => {
  const problems: string[] = [];
  page.on("pageerror", ({ message }) => problems.push(message));
  page.on("response", (response) => {
    if (!response.ok() && response.status() !== 304) {
      problems.push(`${String(response.status())} ${response.url()}`);
    }
  });

  return problems;
};

/** The page fills the window exactly, with nothing pushed off to the side. */
const widths = (page: Page): Promise<number[]> =>
  page.evaluate(() => [
    window.innerWidth,
    Math.round(document.querySelector(".site")?.getBoundingClientRect().width ?? 0),
    document.documentElement.scrollWidth,
  ]);

test.each([
  [1440, 900],
  [390, 844],
])(
  "links change pages without a reload at %d by %d",
  async (width, height) => {
    const page = await browser.newPage({ viewport: { height, width } });
    const problems = watch(page);
    await page.goto(site.url);
    await page.waitForLoadState("networkidle");
    await page.evaluate(() => {
      window.stayed = true;
    });

    await page.getByRole("button").click();
    await page.getByText("Likes: 1").waitFor();
    expect(await widths(page)).toEqual([width, width, width]);
    expect(
      await page.locator("[data-band]").evaluate((band) => band.getBoundingClientRect().width),
    ).toBeGreaterThan(width - 20);
    await page.screenshot({ path: `/tmp/main/export/site-home-${String(width)}.png` });

    for (const [link, address, heading, title] of [
      ["Pricing", "/pricing", "Prices in kroner", "Pricing"],
      ["Home", "/", "Harbour home", "Home"],
      ["Post", "/blog/post", "The ferry post", "The ferry post"],
    ] as const) {
      // oxlint-disable-next-line eslint/no-await-in-loop -- one click after another.
      await page.getByRole("link", { name: link }).click();
      // oxlint-disable-next-line eslint/no-await-in-loop -- wait for the page the click leads to.
      await page.getByRole("heading", { name: heading }).waitFor();
      expect(new URL(page.url()).pathname).toBe(address);
      // oxlint-disable-next-line eslint/no-await-in-loop -- the title follows the page.
      expect(await page.title()).toBe(title);
    }

    await page.goBack();
    await page.getByRole("heading", { name: "Harbour home" }).waitFor();
    expect(await page.evaluate(() => window.stayed)).toBe(true);
    expect(problems).toEqual([]);
    await page.close();
  },
  60_000,
);

test("a composition page moves, reacts and loads everything it needs", async () => {
  const page = await browser.newPage();
  const problems = watch(page);
  await page.goto(`${site.url}/launch`);

  expect(await page.title()).toBe("Launch");
  expect(await page.evaluate(() => document.getAnimations().length)).toBeGreaterThan(0);
  // The clip opens by itself, without the editor's clock.
  await page.locator("li").first().waitFor({ timeout: 5000 });
  await page.getByRole("button").click();
  await page.getByText("Waves: 1").waitFor();
  expect(problems).toEqual([]);
  await page.close();
});
