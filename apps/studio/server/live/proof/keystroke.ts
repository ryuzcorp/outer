import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import type { JsonValue } from "areia/live";
import { chromium } from "playwright";
import type { Page } from "playwright";

import { readProjectContent } from "../mcp.ts";
import { backendFlags, resolveBackend } from "./backend.ts";

/**
 * The keystroke proof: 2,000 characters typed at 20 per second at one
 * caret, agent edits above and below in the same file, two SIGKILLs. The
 * text must be exactly right at the end.
 *
 * Exactness needs exact positions. The page types just before a tail
 * sentinel it re-reads every keystroke, so inserts above only shift a
 * caret that is recomputed anyway; the harness types the next character
 * only when the page and the server agree on the version, so a keystroke
 * never lands on a stale view (outages pause typing instead of
 * misplacing it). Each above mark replaces the seed line with itself
 * above it, so earlier marks stay above later ones; below marks append
 * with no trailing newline; the typed run stays one contiguous block.
 * The expected text is fully determined.
 *
 * Run: `bun apps/studio/server/live/proof/keystroke.ts [--seed 1]`
 */

const args = process.argv.slice(2);
const seedArg = args.indexOf("--seed");

const seed = seedArg === -1 ? Date.now() % 100_000 : Number(args[seedArg + 1] ?? "1");

const deployArg = args.indexOf("--deploy-cmd");
const deployCmd = deployArg === -1 ? undefined : args[deployArg + 1];

const projectName = `keystroke-${seed}`;
const proofDir = path.join(import.meta.dirname);

const CHARS = 2000;
const CADENCE_MS = 50;
const SEED_LINE = "// keystroke seed\n";
const TAIL_LINE = "// tail sentinel\n";

const charAt = (index: number): string => String.fromCodePoint(97 + (index % 26));

// The functions must run inside the page: evaluate serializes the result,
// so calling them out here would always read undefined as 0.
const snapshotOf = (page: Page): Promise<{ pending: number; version: number }> =>
  page.evaluate(() => ({
    pending: window.__live?.pending?.() ?? 0,
    version: window.__live?.version?.() ?? 0,
  }));

const main = async (): Promise<void> => {
  // Two SIGKILLs mid-run wipe a local test app's storage, so this proof
  // runs only against a real server that keeps its SQLite: pass --target
  // with --kill-cmd/--start-cmd.
  if (backendFlags(5294).target === undefined) {
    console.error(
      "keystroke.ts runs only --target: the local test app recreates storage on restart",
    );
    process.exit(2);
  }

  const backend = await resolveBackend(backendFlags(5294));
  const childProcess = await import("node:child_process");

  const scratch = await mkdtemp(path.join(tmpdir(), "studio-keystroke-"));

  const built = childProcess.spawnSync(
    process.execPath,
    [
      "build",
      path.join(proofDir, "driver.ts"),
      "--outfile",
      path.join(scratch, "driver.js"),
      "--format=iife",
      "--target=browser",
    ],
    { encoding: "utf-8" },
  );

  if (built.status !== 0) {
    throw new Error(`bun build failed: ${built.stderr}`);
  }

  const driverBundle = await readFile(path.join(scratch, "driver.js"), "utf-8");
  await backend.boot();
  const { base } = backend;

  try {
    const provisionResponse = await fetch(`${base}/studio/projects`, {
      body: JSON.stringify({ name: projectName }),
      headers: {
        "content-type": "application/json",
        cookie: await backend.cookie(),
      },
      method: "POST",
    });

    if (provisionResponse.status !== 201) {
      throw new Error(`provisioning answered ${provisionResponse.status}`);
    }

    // SAFETY: the provision route answers the project row on success.
    const provisioned = (await provisionResponse.json()) as {
      id: string;
    };

    const { id } = provisioned;
    const token = await backend.outerToken();

    let rpcId = 0;

    const tool = async (name: string, toolArgs: Record<string, JsonValue>): Promise<string> => {
      const response = await fetch(`${base}/mcp`, {
        body: JSON.stringify({
          id: (rpcId += 1),
          jsonrpc: "2.0",
          method: "tools/call",
          params: { arguments: { ...toolArgs, project: id }, name },
        }),
        headers: {
          authorization: `Bearer ${token}`,
          "content-type": "application/json",
        },
        method: "POST",
      });

      // SAFETY: the MCP route answers {result.content[0].text} on success.
      const json = (await response.json()) as {
        result: { content: { text: string }[] };
      };

      return json.result.content[0]?.text ?? "";
    };

    // A reused name would resync against a previous run's storage and the
    // verdict would blame the server for our stale marks: fail fast
    // instead, like proof/run.ts. The project itself arrives seeded; the
    // proof's own artboard must be new.
    const before = await tool("get_canvas", {});

    if (before.includes('"keystroke"')) {
      throw new Error("the project already holds a keystroke artboard: pick a fresh seed");
    }

    await tool("edit_artboard", {
      create: `${SEED_LINE}${TAIL_LINE}`,
      file: "keystroke.txt",
      old: "",
    });
    await tool("update_canvas", {
      ops: [
        {
          file: "keystroke.txt",
          height: 400,
          id: "keystroke",
          name: "Keystroke",
          op: "add",
          width: 600,
        },
      ],
    });

    const browser = await chromium.launch();
    const page = await browser.newPage();
    const consoleErrors: string[] = [];
    page.on("pageerror", (error) => consoleErrors.push(String(error)));

    // The driver page signs in first, so its socket carries the session
    // cookie; then the bundle runs same-origin.
    await page.goto(`${base}/auth/sign-in?next=/`);
    await page.waitForURL(`${base}/`, { timeout: 60_000 });

    const wsUrl = `ws://${backend.wsHost}/studio/live`;
    const query = `mode=keystroke&url=${encodeURIComponent(wsUrl)}&project=${id}`;
    await page.goto(`${base}/?${query}`, { waitUntil: "domcontentloaded" });
    await page.addScriptTag({ content: driverBundle });
    await page.waitForFunction(() => window.__live?.ready === true, null, {
      timeout: 20_000,
    });

    const serverVersion = async (): Promise<number> => {
      try {
        const canvasText = await tool("get_canvas", {});

        // SAFETY: get_canvas answers {version, ...} by its tool contract.
        const canvas = JSON.parse(readProjectContent(canvasText)) as {
          version: number;
        };

        return canvas.version;
      } catch {
        return -1;
      }
    };

    /** Only type when the page sees what the server sees. */
    const synced = async (left = 300): Promise<boolean> => {
      const [pageState, server] = await Promise.all([snapshotOf(page), serverVersion()]);

      if (server !== -1 && pageState.version === server && pageState.pending === 0) {
        return true;
      }

      if (left === 0) {
        return false;
      }

      await sleep(100);

      return synced(left - 1);
    };

    const typed: string[] = [];
    const above: string[] = [];
    const below: string[] = [];
    let restarts = 0;
    let deployed = 0;

    /** Redeploy mid-run while typing continues: nothing may be lost. */
    const deployServer = (): void => {
      if (deployCmd === undefined) {
        return;
      }

      childProcess.spawnSync(deployCmd, {
        shell: "/bin/sh",
        stdio: "ignore",
        timeout: 300_000,
      });
      deployed += 1;
    };

    const typeChar = async (i: number): Promise<void> => {
      if (i >= CHARS) {
        return;
      }

      if (i === 600 || i === 1400) {
        await backend.restart();
        restarts += 1;
      }

      if (deployCmd !== undefined && (i === 300 || i === 1100)) {
        deployServer();
      }

      if (i % 100 === 0) {
        const k = i / 100;
        await tool("edit_artboard", {
          file: "keystroke.txt",
          new: `// above-${k}\n// keystroke seed`,
          old: "// keystroke seed",
        });
        above.push(`// above-${k}\n`);
        await tool("edit_artboard", {
          file: "keystroke.txt",
          new: `// below-${k}`,
          old: "",
        });
        below.push(`// below-${k}`);
      }

      if (!(await synced())) {
        throw new Error(`the page never synced at char ${i}`);
      }

      const ch = charAt(i);
      await page.evaluate((code: string) => {
        window.__key?.type(code);
      }, ch);
      typed.push(ch);
      await sleep(CADENCE_MS);
      await typeChar(i + 1);
    };

    await typeChar(0);

    // Quiesce: the server holds every version the page announced.
    let final = "";

    const quiesce = async (left: number): Promise<void> => {
      if (left === 0) {
        return;
      }

      const [pageState, server] = await Promise.all([snapshotOf(page), serverVersion()]);

      if (pageState.pending === 0) {
        const readText = await tool("read_artboard", {
          artboard: "keystroke",
        });

        // SAFETY: read_artboard answers {source, ...} by its tool contract.
        const read = JSON.parse(readProjectContent(readText)) as {
          source: string;
        };

        final = read.source;

        if (pageState.version === server) {
          return;
        }
      }

      await sleep(250);
      await quiesce(left - 1);
    };

    await quiesce(120);

    const expected = `${above.join("")}${SEED_LINE}${typed.join("")}${TAIL_LINE}${below.join("")}`;

    const report = {
      above: above.length,
      below: below.length,
      chars: typed.length,
      consoleErrors,
      deployed,
      exact: final === expected,
      expectedBytes: expected.length,
      finalBytes: final.length,
      restarts,
      seed,
    };

    await writeFile(`${scratch}/report.json`, `${JSON.stringify(report, null, 2)}\n`);

    await browser.close();
    await backend.done();

    console.log(JSON.stringify(report, null, 2));

    if (final !== expected) {
      const at = [...expected].findIndex((ch, index) => final[index] !== ch);
      console.error(
        `MISMATCH at ${at}: expected ${JSON.stringify(expected.slice(Math.max(0, at - 40), at + 40))}, got ${JSON.stringify(final.slice(Math.max(0, at - 40), at + 40))}`,
      );
      process.exitCode = 1;
    }
  } finally {
    await backend.done();
  }
};

await main().catch((error: Error) => {
  console.error(error.message);
  process.exit(1);
});
