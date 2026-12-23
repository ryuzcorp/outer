import { setTimeout as sleep } from "node:timers/promises";

import type { JsonValue } from "areia/live";
import { Schema } from "effect";

import { StudioClient } from "../client.ts";
import { readProjectContent } from "../mcp.ts";
import { backendFlags, resolveBackend } from "./backend.ts";

/**
 * The scripted agent job: how an LLM that has never seen this project would
 * do a realistic job through the 5 MCP tools. It lists the tools, reads the
 * canvas, reads one artboard, changes a headline with an exact replacement,
 * recovers from one mismatch, moves the artboard, and takes a screenshot.
 * Budget: 8 calls. Run against a proof build:
 * `VITE_STUDIO_SETUP_TOKEN=... bun apps/studio/server/live/proof/agent-job.ts`
 */

const McpText = Schema.Struct({
  result: Schema.Struct({
    // Screenshot answers carry a second item with image data and no text.
    content: Schema.Array(
      Schema.Struct({
        text: Schema.optional(Schema.String),
        type: Schema.String,
      }),
    ),
  }),
});

const McpTools = Schema.Struct({
  result: Schema.Struct({
    tools: Schema.Array(
      Schema.Struct({
        description: Schema.String,
        inputSchema: Schema.Unknown,
        name: Schema.String,
      }),
    ),
  }),
});

const decodeText = Schema.decodeUnknownSync(McpText);
const decodeTools = Schema.decodeUnknownSync(McpTools);

const decodeToken = Schema.decodeUnknownSync(Schema.Struct({ token: Schema.String }));

const decodeRead = Schema.decodeUnknownSync(
  Schema.Struct({ source: Schema.String, version: Schema.Number }),
);

const main = async (): Promise<void> => {
  const live = resolveBackend(backendFlags(5295), "");

  if (!live.remote && live.setupToken === "") {
    throw new Error("set VITE_STUDIO_SETUP_TOKEN to the token the proof build baked in");
  }

  const { setupToken } = live;
  const project = `agent-${Date.now() % 100_000}`;
  await live.boot();
  const { base } = live;
  const calls: { args: JsonValue; name: string; text: string }[] = [];

  try {
    const provisionResponse = await fetch(`${base}/studio/projects`, {
      body: JSON.stringify({ name: project }),
      headers: {
        "content-type": "application/json",
        "x-setup-token": setupToken,
      },
      method: "POST",
    });

    const provisioned: unknown = await provisionResponse.json();

    const { token } = decodeToken(provisioned);

    let rpcId = 0;

    const rpc = async (
      method: string,
      params: JsonValue,
    ): Promise<{ json: unknown; status: number }> => {
      const response = await fetch(`${base}/studio/mcp/${project}`, {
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

      const json: unknown = await response.json();

      return { json, status: response.status };
    };

    const tool = async (name: string, toolArgs: JsonValue): Promise<string> => {
      const answer = await rpc("tools/call", { arguments: toolArgs, name });
      const [first] = decodeText(answer.json).result.content;

      if (first?.text === undefined) {
        throw new Error(`tool ${name} answered without text`);
      }

      calls.push({ args: toolArgs, name, text: first.text });

      return first.text;
    };

    const named = async (name: string, toolArgs: JsonValue): Promise<string> => {
      const text = await tool(name, toolArgs);
      console.log(`--- ${name} ${JSON.stringify(toolArgs).slice(0, 80)}`);
      console.log(text.slice(0, 300));

      return text;
    };

    // Seed the canvas the way a previous session would have left it.
    await tool("edit_artboard", {
      create: [
        "export default function Pricing() {",
        "  return <main><h1>Our prices</h1><p>Three plans.</p></main>;",
        "};",
      ].join("\n"),
      file: "pricing.tsx",
      old: "",
    });
    await tool("update_canvas", {
      ops: [
        {
          file: "pricing.tsx",
          height: 400,
          id: "pricing",
          name: "Pricing",
          op: "add",
          width: 600,
          x: 0,
          y: 0,
        },
      ],
    });
    calls.length = 0;

    // An editor tab that answers screenshots with a blank PNG.
    const tab = new StudioClient(`ws://${live.wsHost}/studio/live`, project, token, "person", {});

    tab.provideShots(() =>
      Promise.resolve(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      ),
    );
    tab.connect();

    const awaitSynced = async (): Promise<void> => {
      if (tab.currentVersion > 0) {
        return;
      }

      await sleep(100);
      await awaitSynced();
    };

    await awaitSynced();

    // 1. What can I do here?
    const listedRpc = await rpc("tools/list", {});
    const listed = decodeTools(listedRpc.json).result.tools;
    const names = listed.map((entry) => entry.name);
    console.log(`--- tools/list: ${names.join(", ")}`);

    const expected = [
      "get_canvas",
      "read_artboard",
      "edit_artboard",
      "update_canvas",
      "screenshot",
    ];

    if (names.length !== expected.length || !expected.every((name) => names.includes(name))) {
      throw new Error(`expected the 5 live tools, saw ${names.join(", ")}`);
    }

    // 2-3. Read the canvas, then the pricing artboard.
    const canvas = await named("get_canvas", {});

    if (!canvas.includes("pricing")) {
      throw new Error("the canvas does not list the pricing artboard");
    }

    const read = decodeRead(
      JSON.parse(readProjectContent(await named("read_artboard", { artboard: "pricing" }))),
    );

    // 4-5. Change the headline; first with text that is not there, then fixed.
    // The miss must really miss: a substring of the headline would apply.
    const attempt = `agent-${Date.now() % 100_000}`;
    await named("edit_artboard", {
      artboard: "pricing",
      attempt,
      new: "Our prices, short",
      old: "cheapest prices",
    });

    const fixed = await named("edit_artboard", {
      artboard: "pricing",
      attempt: `${attempt}-fix`,
      new: "Our prices, short",
      old: "Our prices",
    });

    if (!fixed.includes("applied as update")) {
      throw new Error(`the headline replacement did not apply: ${fixed}`);
    }

    // The job is only done when a fresh read shows the new headline.
    const reread = decodeRead(
      JSON.parse(readProjectContent(await named("read_artboard", { artboard: "pricing" }))),
    );

    if (!reread.source.includes("Our prices, short")) {
      throw new Error("the headline replacement did not stick");
    }

    if (reread.version <= read.version) {
      throw new Error("the version did not advance");
    }

    // 6-7. Move the artboard, then look at the result.
    const moved = await named("update_canvas", {
      ops: [{ id: "pricing", op: "move", x: 100, y: 50 }],
    });

    if (!moved.includes("at update")) {
      throw new Error(`the move did not apply: ${moved}`);
    }

    const shot = await named("screenshot", {});

    const applied = calls.filter((call) => call.text.includes("update"));
    console.log(`\n${calls.length} agent calls, ${applied.length} applied`);

    if (calls.length > 8) {
      throw new Error(`over budget: ${calls.length} calls`);
    }

    if (!shot.includes("canvas")) {
      throw new Error("screenshot did not come back");
    }

    // The mismatch call must have refused with the closest current text.
    const mismatch = calls.find((call) => call.text.includes("closest"));

    if (mismatch === undefined) {
      throw new Error("no mismatch recovery happened");
    }

    tab.close();
    console.log("AGENT JOB OK");
  } finally {
    live.done();
  }
};

await main().catch((error: Error) => {
  console.error(`AGENT JOB FAILED: ${error.message}`);
  process.exit(1);
});
