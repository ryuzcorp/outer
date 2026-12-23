import { spawnSync } from "node:child_process";
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import { StudioClient } from "areia/live";
import type { JsonValue } from "areia/live";
import { Schema } from "effect";
import { chromium } from "playwright";
import type { Page } from "playwright";

import { readProjectContent } from "../mcp.ts";
import { authedSocket, backendFlags, resolveBackend } from "./backend.ts";
import type { Backend } from "./backend.ts";
import type { ProofWindowLive } from "./live-window.ts";

/**
 * The proof run, against the real worker (`vp build` + `vp preview`):
 * one headless Chromium page appends a marker every 50 ms while a real MCP
 * client edits another artboard and the same file elsewhere. In the middle
 * the server process is killed with SIGKILL and the page reloads once.
 * Afterwards every copy must hold the same document, every person marker
 * must be present once in order, and every agent chain tip must be there.
 * Acknowledged updates persist in the room's Durable Object (DO SQLite);
 * killing the process must not lose them.
 *
 * Against `--target` (workerd, Cello) the same run drives the deployed
 * worker; `--kill-cmd/--start-cmd` restart it, and `--deploy-cmd` (when
 * given) redeploys a fresh build mid-run while typing continues.
 *
 * Run: `bun apps/studio/server/live/proof/run.ts [--seconds 60] [--seed 1]`
 */

const PRICING = `export default function Pricing() {
  return <main><h1>Our prices</h1><p>Three plans.</p></main>;
};
`;

const POSTER = `export default function Poster() {
  return <main><h1>Big poster</h1></main>;
};
`;

const args = process.argv.slice(2);
const seconds = Number(args[args.indexOf("--seconds") + 1] ?? "60") || 60;

const seedArg = args.indexOf("--seed");

const seed = seedArg === -1 ? Date.now() % 100_000 : Number(args[seedArg + 1] ?? "1");

const deployArg = args.indexOf("--deploy-cmd");
const deployCmd = deployArg === -1 ? undefined : args[deployArg + 1];
// A fresh project per run: the worker's SQLite outlives the preview
// process, so reusing a name would resync against a previous run's text.

const projectName = `proof-${seed}`;
const proofDir = path.join(import.meta.dirname);

const round1 = (value: number): number => Math.round(value * 10) / 10;

const quantile = (sorted: number[], q: number): number =>
  sorted.length === 0 ? 0 : sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))];

const canonical = (files: Record<string, string>): string =>
  JSON.stringify(Object.entries(files).toSorted(([a], [b]) => (a < b ? -1 : 1)));

const McpText = Schema.Struct({
  result: Schema.Struct({
    content: Schema.Array(Schema.Struct({ text: Schema.String, type: Schema.String })),
  }),
});

const McpId = Schema.Struct({ id: Schema.String });

const McpSource = Schema.Struct({
  source: Schema.String,
  version: Schema.Number,
});

const McpShot = Schema.Struct({
  result: Schema.Struct({
    content: Schema.Tuple([
      Schema.Struct({ text: Schema.String, type: Schema.String }),
      Schema.Struct({
        data: Schema.String,
        mimeType: Schema.String,
        type: Schema.Literal("image"),
      }),
    ]),
  }),
});

const decodeText = Schema.decodeUnknownSync(McpText);
const decodeId = Schema.decodeUnknownSync(McpId);
const decodeSource = Schema.decodeUnknownSync(McpSource);
const decodeShot = Schema.decodeUnknownSync(McpShot);

const resultText = (answer: { status: number; json: unknown }): string => {
  try {
    const [first] = decodeText(answer.json).result.content;

    if (first === undefined) {
      throw new Error("empty content");
    }

    return first.text;
  } catch {
    throw new Error(`the MCP answer has no text: HTTP ${answer.status}`);
  }
};

/** Project JSON inside a tool answer: the block, not the guidance. */
// SAFETY: Schema decoders below validate the shape; the cast only names the
// JSON value the parser guarantees.
const projectJson = (answer: string): JsonValue =>
  JSON.parse(readProjectContent(answer)) as JsonValue;

const versionOf = (text: string): number => {
  const match = /update (?<version>\d+)/u.exec(text);

  return match?.groups?.version === undefined ? -1 : Number(match.groups.version);
};

interface ProofBuild {
  readonly driverBundle: string;
  readonly scratch: string;
}

/**
 * Bundle the browser driver once per run. The worker build belongs to the
 * backend: the local test app builds it plain, --target is already
 * deployed.
 */
const buildProof = async (): Promise<ProofBuild> => {
  const scratch = await mkdtemp(path.join(tmpdir(), "studio-proof-"));

  // Bundle the page driver for the browser.
  const built = spawnSync(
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

  return { driverBundle, scratch };
};

interface RpcTools {
  readonly rpc: (method: string, params: JsonValue) => Promise<{ status: number; json: unknown }>;
  readonly tool: (name: string, toolArgs: Record<string, JsonValue>) => Promise<string>;
}

/** The MCP client the proof drives: JSON-RPC over HTTP, like an agent. */
const makeRpc = (base: string, token: string, project: string): RpcTools => {
  let rpcId = 0;

  const rpc = async (
    method: string,
    params: JsonValue,
  ): Promise<{ status: number; json: unknown }> => {
    const response = await fetch(`${base}/mcp`, {
      body: JSON.stringify({
        id: (rpcId += 1),
        jsonrpc: "2.0",
        method,
        params,
      }),
      headers: {
        authorization: `Bearer ${token}`,
        "content-type": "application/json",
      },
      method: "POST",
    });

    if (response.status === 202) {
      return { json: null, status: 202 };
    }

    const json: unknown = await response.json();

    return { json, status: response.status };
  };

  const tool = async (name: string, toolArgs: Record<string, JsonValue>): Promise<string> =>
    resultText(await rpc("tools/call", { arguments: { ...toolArgs, project }, name }));

  return { rpc, tool };
};

/** Seed the proof's own files through the MCP, like an agent would start it. */
const seedProject = async (tool: RpcTools["tool"], watcher: StudioClient): Promise<void> => {
  // A reused name would resync against a previous run's storage and the
  // verdict would blame the server for our stale marks: fail fast
  // instead. The project itself arrives seeded; the proof's files must be
  // new.
  if (watcher.view.has("proof-pricing.tsx")) {
    throw new Error("the project already holds proof artboards: pick a fresh --seed");
  }

  await tool("edit_artboard", {
    create: PRICING,
    file: "proof-pricing.tsx",
    old: "",
  });
  await tool("edit_artboard", {
    create: POSTER,
    file: "proof-poster.tsx",
    old: "",
  });
  await tool("update_canvas", {
    ops: [
      {
        file: "proof-pricing.tsx",
        height: 400,
        id: "proof-pricing",
        name: "Pricing",
        op: "add",
        path: "/pricing",
        width: 600,
        x: 0,
        y: 0,
      },
      {
        duration: 4000,
        file: "proof-poster.tsx",
        height: 300,
        id: "proof-poster",
        name: "Poster",
        op: "add",
        width: 400,
        x: 640,
        y: 0,
      },
    ],
  });
};

interface PageSnapshot {
  readonly arrivals: { at: number; version: number }[];
  readonly acked: string[];
  readonly received: number;
  readonly recvBytes: number;
  readonly sent: number;
  readonly sentBytes: number;
  readonly version: number;
  readonly pending: number;
  readonly view: [string, string][];
}

interface SnapshotReading {
  readonly arrivals: { at: number; version: number }[];
  readonly acked: string[];
  readonly received: number;
  readonly recvBytes: number;
  readonly sent: number;
  readonly sentBytes: number;
  readonly version: number;
  readonly pending: number;
  readonly view: [string, string][];
}

const snapshot = async (page: Page): Promise<PageSnapshot> => {
  const reading: SnapshotReading = await page.evaluate((): SnapshotReading => {
    const live: ProofWindowLive | undefined = window.__live;

    if (live === undefined) {
      return {
        acked: [],
        arrivals: [],
        pending: 0,
        received: 0,
        recvBytes: 0,
        sent: 0,
        sentBytes: 0,
        version: 0,
        view: [],
      };
    }

    return {
      acked: [...(live.acked ?? [])],
      arrivals: (live.arrivals ?? []).map((arrival) => ({
        at: arrival.at,
        version: arrival.version,
      })),
      pending: live.pending?.() ?? 0,
      received: live.received?.() ?? 0,
      recvBytes: live.recvBytes?.() ?? 0,
      sent: live.sent?.() ?? 0,
      sentBytes: live.sentBytes?.() ?? 0,
      version: live.version?.() ?? 0,
      view: [...(live.view?.() ?? [])],
    };
  });

  return reading;
};

interface SentEdit {
  readonly chain: string;
  readonly file: string;
  readonly insert: string;
  readonly version: number;
  readonly sentAt: number;
}

interface LoadOutcome {
  readonly deployed: boolean;
  readonly killed: boolean;
  readonly mcpCalls: number;
  readonly mcpDropped: number;
  readonly mcpRefused: number;
  readonly mcpSent: SentEdit[];
  readonly reasons: [string, number][];
  readonly reloaded: boolean;
  readonly restartMs: number;
  readonly restarted: boolean;
  readonly shotBytes: number;
}

interface LoadContext {
  deployed: boolean;
  mcpCalls: number;
  mcpDropped: number;
  mcpRefused: number;
  readonly mcpSent: SentEdit[];
  readonly reasonCounts: Map<string, number>;
  reloaded: boolean;
  restarted: boolean;
  restartMs: number;
  killed: boolean;
  shotBytes: number;
  mcpStopped: boolean;
  posterOld: string;
  plansOld: string;
  posterVersion: number;
  plansMark: number;
  tick: number;
  readonly backend: Backend;
}

/**
 * One MCP tick: the agent edits the poster's headline and the pricing
 * subhead in turn, tracking what the file holds so old stays exact. The
 * person appends at the end of pricing at the same time; the two never
 * touch the same line, and a mismatch rereads instead of forcing through.
 */
const mcpTick = async (tool: RpcTools["tool"], state: LoadContext): Promise<void> => {
  if (state.mcpStopped) {
    return;
  }

  state.tick += 1;
  const poster = state.tick % 2 === 1;

  const insert = poster
    ? `Big poster v${(state.posterVersion += 1)}`
    : `Three plans, mark ${(state.plansMark += 1)}.`;

  const file = poster ? "proof-poster.tsx" : "proof-pricing.tsx";
  const old = poster ? state.posterOld : state.plansOld;
  const sentAt = Date.now();

  try {
    state.mcpCalls += 1;
    const text = await tool("edit_artboard", { file, new: insert, old });

    if (text.includes("applied as update")) {
      if (poster) {
        state.posterOld = insert;
      } else {
        state.plansOld = insert;
      }

      state.mcpSent.push({
        chain: poster ? "poster" : "plans",
        file,
        insert,
        sentAt,
        version: versionOf(text),
      });
    } else {
      state.mcpRefused += 1;
      const reason = `${file} old=${JSON.stringify(old).slice(0, 40)}: ${text.slice(0, 80)}`;
      state.reasonCounts.set(reason, (state.reasonCounts.get(reason) ?? 0) + 1);

      // The file moved under the tracked text (a restart replayed, or the
      // person touched the headline): reread and continue from truth.
      try {
        const read = decodeSource(
          projectJson(
            await tool(
              "read_artboard",
              poster ? { artboard: "proof-poster" } : { artboard: "proof-pricing" },
            ),
          ),
        );

        const headline = /<h1>(?<headline>.*?)<\/h1>/u.exec(read.source)?.groups?.headline;

        if (headline !== undefined) {
          if (poster) {
            state.posterOld = headline;
          } else {
            state.plansOld = headline;
          }
        }
      } catch {
        // The reread is best effort; the next tick retries anyway.
      }
    }
  } catch {
    state.mcpDropped += 1;
  }
};

/**
 * SIGKILL the server mid-run: acknowledged updates must survive in SQLite.
 * Locally that is a process kill; on --target it runs --kill-cmd/--start-cmd.
 */
const restartServer = async (state: LoadContext): Promise<void> => {
  state.restarted = true;
  state.restartMs = await state.backend.restart();
  state.killed = true;
};

/** Redeploy mid-run while typing continues: nothing may be lost. */
const deployServer = async (state: LoadContext, command: string): Promise<void> => {
  const { spawnSync: sh } = await import("node:child_process");
  state.deployed = true;
  sh(command, { shell: "/bin/sh", stdio: "ignore", timeout: 300_000 });
};

interface ReloadOutcome {
  readonly shotBytes: number;
}

const reloadPage = async (
  page: Page,
  base: string,
  driverBundle: string,
  query: string,
  rpc: RpcTools["rpc"],
): Promise<ReloadOutcome> => {
  await page
    .evaluate(() => {
      window.__stop?.();
    })
    .catch(() => {
      // No driver yet on the very first load.
    });

  try {
    await page.goto(`${base}/?${query}`, { waitUntil: "domcontentloaded" });
  } catch {
    // A browser tab can die under load right here; one retry beats a lost
    // run, and the verdict still checks every edit afterwards.
    await sleep(2000);
    await page.goto(`${base}/?${query}`, { waitUntil: "domcontentloaded" });
  }

  await page.addScriptTag({ content: driverBundle });
  await page.waitForFunction(() => window.__live?.ready === true, null, {
    timeout: 20_000,
  });

  try {
    const answer = await rpc("tools/call", {
      arguments: {},
      name: "screenshot",
    });

    const [, image] = decodeShot(answer.json).result.content;

    return { shotBytes: image.data.length };
  } catch {
    return { shotBytes: -1 };
  }
};

/** One 500 ms slice of the load run: restart, reload, deploy, or neither. */
const pollOnce = async (
  page: Page,
  base: string,
  driverBundle: string,
  query: string,
  rpc: RpcTools["rpc"],
  state: LoadContext,
  deadline: number,
  restartAt: number,
  reloadAt: number,
  deployAt: number,
): Promise<void> => {
  const now = Date.now();

  if (!state.restarted && now >= restartAt) {
    await restartServer(state);
  }

  if (deployCmd !== undefined && !state.deployed && now >= deployAt) {
    await deployServer(state, deployCmd);
  }

  if (!state.reloaded && now >= reloadAt) {
    state.reloaded = true;
    const reloaded = await reloadPage(page, base, driverBundle, query, rpc);
    state.shotBytes = reloaded.shotBytes;
  }

  if (Date.now() >= deadline) {
    return;
  }

  await sleep(500);
  await pollOnce(
    page,
    base,
    driverBundle,
    query,
    rpc,
    state,
    deadline,
    restartAt,
    reloadAt,
    deployAt,
  );
};

/** Drive the load: person ticks in the page, MCP ticks here, chaos between. */
const runLoad = async (
  page: Page,
  base: string,
  driverBundle: string,
  query: string,
  rpc: RpcTools["rpc"],
  tool: RpcTools["tool"],
  backend: Backend,
  timeMs: number,
): Promise<LoadOutcome> => {
  const state: LoadContext = {
    backend,
    deployed: false,
    killed: false,
    mcpCalls: 0,
    mcpDropped: 0,
    mcpRefused: 0,
    mcpSent: [],
    mcpStopped: false,
    plansMark: 0,
    plansOld: "Three plans.",
    posterOld: "Big poster",
    posterVersion: 0,
    reasonCounts: new Map<string, number>(),
    reloaded: false,
    restartMs: 0,
    restarted: false,
    shotBytes: 0,
    tick: 0,
  };

  const mcpTimer = setInterval(() => {
    void mcpTick(tool, state).catch(() => {
      state.mcpDropped += 1;
    });
  }, 200);

  const deadline = Date.now() + timeMs;

  await pollOnce(
    page,
    base,
    driverBundle,
    query,
    rpc,
    state,
    deadline,
    Date.now() + timeMs * 0.35,
    Date.now() + timeMs * 0.7,
    Date.now() + timeMs * 0.55,
  );

  state.mcpStopped = true;
  clearInterval(mcpTimer);
  await page.evaluate(() => {
    window.__stop?.();
  });

  return {
    deployed: state.deployed,
    killed: state.killed,
    mcpCalls: state.mcpCalls,
    mcpDropped: state.mcpDropped,
    mcpRefused: state.mcpRefused,
    mcpSent: state.mcpSent,
    reasons: [...state.reasonCounts.entries()].toSorted((a, b) => b[1] - a[1]).slice(0, 5),
    reloaded: state.reloaded,
    restartMs: state.restartMs,
    restarted: state.restarted,
    shotBytes: state.shotBytes,
  };
};

/**
 * Quiesce: the page and the watcher agree on the version, nothing
 * pending. The watcher is a second tab in this process: every read of
 * the server's state goes through its socket, never through /mcp.
 */
const quiesce = async (page: Page, watcher: StudioClient, left: number): Promise<PageSnapshot> => {
  const state = await snapshot(page);

  if (left === 0) {
    return state;
  }

  const next = await snapshot(page);

  if (next.version === watcher.currentVersion && next.pending === 0) {
    return next;
  }

  await sleep(500);

  return quiesce(page, watcher, left - 1);
};

const main = async (): Promise<void> => {
  // The kill mid-run wipes a local test app's storage, so this proof runs
  // only against a real server that keeps its SQLite: pass --target with
  // --kill-cmd/--start-cmd, or run the browser suites instead.
  if (backendFlags(5291).target === undefined) {
    console.error("run.ts runs only --target: the local test app recreates storage on restart");
    process.exit(2);
  }

  const backend = await resolveBackend(backendFlags(5291));
  const { driverBundle, scratch } = await buildProof();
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

    const { id } = decodeId(await provisionResponse.json());
    const token = await backend.outerToken();

    const { rpc, tool } = makeRpc(base, token, id);

    // A second tab in this process watches the room: every state read
    // below comes through its socket, never through /mcp. Only the
    // agent's own edits go through the MCP endpoint.
    const watcher = new StudioClient(
      `ws://${backend.wsHost}/studio/live`,
      id,
      {},
      {
        createWebSocket: authedSocket(await backend.cookie(), base),
      },
    );

    watcher.connect();

    const syncedWatcher = async (left = 150): Promise<void> => {
      if (watcher.currentVersion > 0) {
        return;
      }

      if (left === 0) {
        throw new Error("the watcher never joined");
      }

      await sleep(200);
      await syncedWatcher(left - 1);
    };

    await syncedWatcher();

    await rpc("initialize", {});
    await seedProject(tool, watcher);

    const browser = await chromium.launch();
    const page = await browser.newPage();
    const consoleErrors: string[] = [];
    page.on("console", (message) => {
      if (message.type() === "error") {
        consoleErrors.push(message.text());
      }
    });
    page.on("pageerror", (error) => consoleErrors.push(String(error)));

    // The driver page signs in first, so its socket carries the session
    // cookie; then the bundle runs same-origin, exactly like the real
    // editor tab the room's Origin check expects.
    await page.goto(`${base}/auth/sign-in?next=/`);
    await page.waitForURL(`${base}/`, { timeout: 60_000 });

    const wsUrl = `ws://${backend.wsHost}/studio/live`;
    const query = `mode=load&url=${encodeURIComponent(wsUrl)}&project=${id}`;

    await reloadPage(page, base, driverBundle, query, rpc);

    const runStarted = Date.now();

    const outcome = await runLoad(
      page,
      base,
      driverBundle,
      query,
      rpc,
      tool,
      backend,
      seconds * 1000,
    );

    const runSeconds = Math.max(1, (Date.now() - runStarted) / 1000);

    const pageState = await quiesce(page, watcher, 16);

    const serverVersion = watcher.currentVersion;

    const serverFiles = {
      "proof-poster.tsx": watcher.view.get("proof-poster.tsx") ?? "",
      "proof-pricing.tsx": watcher.view.get("proof-pricing.tsx") ?? "",
    };

    const pageView = Object.fromEntries(pageState.view);

    const pageProof = Object.fromEntries(
      Object.entries(pageView).filter(([file]) => file in serverFiles),
    );

    const identical = canonical(serverFiles) === canonical(pageProof);

    const missingPerson = pageState.acked.filter((entry) => {
      const insert = entry.slice(entry.indexOf(":") + 1);

      return !(serverFiles["proof-pricing.tsx"] ?? "").includes(insert.trim());
    });

    // Every person marker lands exactly once, in order: each marker's number
    // grows along the file, so no edit was lost, duplicated or misplaced.
    const markerOrder = [
      ...serverFiles["proof-pricing.tsx"].matchAll(/\/\/ person (?<n>\d+)/gu),
    ].map((match) => Number(match.groups?.n ?? -1));

    const orderedMarkers =
      markerOrder.length > 0 &&
      markerOrder.every((value, index) => index === 0 || value > (markerOrder[index - 1] ?? -1));

    const duplicateMarkers = new Set(markerOrder).size !== markerOrder.length;

    const projectBytes =
      serverFiles["proof-pricing.tsx"].length + serverFiles["proof-poster.tsx"].length;

    // Chained replacements overwrite each other: only each chain's tip counts.
    const tips = new Map<string, { file: string; insert: string }>();

    for (const entry of outcome.mcpSent) {
      tips.set(entry.chain, entry);
    }

    const missingMcp = [...tips.values()].filter((entry) => {
      const current =
        entry.file === "proof-poster.tsx"
          ? serverFiles["proof-poster.tsx"]
          : serverFiles["proof-pricing.tsx"];

      return !current.includes(entry.insert);
    });

    const arrivalByVersion = new Map<number, number>();

    for (const arrival of pageState.arrivals) {
      if (!arrivalByVersion.has(arrival.version)) {
        arrivalByVersion.set(arrival.version, arrival.at);
      }
    }

    // Agent-to-person latency: MCP call start to browser arrival of the
    // version it produced.
    const agentLatencies: number[] = [];

    for (const entry of outcome.mcpSent) {
      const at = arrivalByVersion.get(entry.version);

      if (at !== undefined) {
        agentLatencies.push(at - entry.sentAt);
      }
    }

    const sortedLatencies = agentLatencies.toSorted((a, b) => a - b);

    const report = {
      agentLatencyMs: {
        count: sortedLatencies.length,
        p50: round1(quantile(sortedLatencies, 0.5)),
        p95: round1(quantile(sortedLatencies, 0.95)),
      },
      deployed: outcome.deployed,
      duplicateMarkers,
      identical,
      markers: markerOrder.length,
      mcp: {
        calls: outcome.mcpCalls,
        dropped: outcome.mcpDropped,
        refused: outcome.mcpRefused,
        reasons: outcome.reasons,
        sent: outcome.mcpSent.length,
      },
      missingMcp: missingMcp.length,
      missingPerson: missingPerson.length,
      network: {
        // While the person types at 20 Hz plus heartbeats every 15 s, the
        // browser sends small diffs and the server answers diffs and
        // vectors: single-digit KB/s each way on this run.
        recvBytesPerSecond: Math.round(pageState.recvBytes / runSeconds),
        recvMsgsPerSecond: round1(pageState.received / runSeconds),
        sentBytesPerSecond: Math.round(pageState.sentBytes / runSeconds),
        sentMsgsPerSecond: round1(pageState.sent / runSeconds),
      },
      orderedMarkers,
      page: {
        arrivals: pageState.arrivals.length,
        consoleErrors,
        pending: pageState.pending,
        sent: pageState.sent,
        version: pageState.version,
      },
      projectBytes,
      reloaded: outcome.reloaded,
      restartMs: outcome.restartMs,
      restarted: outcome.restarted,
      rssKb: backend.rssKb(),
      seed,
      serverVersion,
      shotBytes: outcome.shotBytes,
    };

    await writeFile(`${scratch}/report.json`, `${JSON.stringify(report, null, 2)}\n`);

    watcher.close();
    await browser.close();
    await backend.done();

    console.log(JSON.stringify(report, null, 2));

    if (
      !identical ||
      missingPerson.length > 0 ||
      missingMcp.length > 0 ||
      !orderedMarkers ||
      duplicateMarkers
    ) {
      console.error("DIVERGED");
      process.exitCode = 1;
    }
  } finally {
    await backend.done();
  }
};

await main().catch((error: Error) => {
  console.error(error.message);
  // Playwright's open pipes keep the loop alive after a fatal error: exit
  // instead of lingering as a zombie run that holds its project name.
  process.exit(1);
});
