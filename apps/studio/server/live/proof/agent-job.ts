import { setTimeout as sleep } from "node:timers/promises";

import type { JsonValue } from "areia/live";
import { Schema } from "effect";

import { StudioClient } from "areia/live";
import { readProjectContent } from "../mcp.ts";
import { authedSocket, backendFlags, resolveBackend } from "./backend.ts";

/**
 * The agent job against the session world: sign in through the fake
 * Outer, seed a canvas, list the seven tools, read, edit, move and look.
 * Every canvas call names its project; the tab's screenshot answers.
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

const decodeProvisioned = Schema.decodeUnknownSync(Schema.Struct({ id: Schema.String }));

const decodeRead = Schema.decodeUnknownSync(
  Schema.Struct({ source: Schema.String, version: Schema.Number }),
);

const main = async (): Promise<void> => {
  const live = await resolveBackend(backendFlags(5295));

  const project = `agent-${Date.now() % 100_000}`;
  await live.boot();
  const { base } = live;
  const calls: { args: JsonValue; name: string; text: string }[] = [];

  try {
    const provisionResponse = await fetch(`${base}/studio/projects`, {
      body: JSON.stringify({ name: project }),
      headers: {
        "content-type": "application/json",
        cookie: await live.cookie(),
      },
      method: "POST",
    });

    if (provisionResponse.status !== 201) {
      throw new Error(`provisioning answered ${provisionResponse.status}`);
    }

    const { id } = decodeProvisioned(await provisionResponse.json());
    const token = await live.outerToken();

    let rpcId = 0;

    const rpc = async (
      method: string,
      params: JsonValue,
    ): Promise<{ json: unknown; status: number }> => {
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

      const json: unknown = await response.json();

      return { json, status: response.status };
    };

    const tool = async (name: string, toolArgs: Record<string, JsonValue>): Promise<string> => {
      const answer = await rpc("tools/call", {
        arguments: { ...toolArgs, project: id },
        name,
      });

      const [first] = decodeText(answer.json).result.content;

      if (first?.text === undefined) {
        throw new Error(`tool ${name} answered without text`);
      }

      calls.push({ args: toolArgs, name, text: first.text });

      return first.text;
    };

    const named = async (name: string, toolArgs: Record<string, JsonValue>): Promise<string> => {
      const text = await tool(name, toolArgs);
      console.log(`--- ${name} ${JSON.stringify(toolArgs).slice(0, 80)}`);
      console.log(text.slice(0, 300));

      return text;
    };

    // The project arrives seeded, like a previous session left it: the
    // pricing artboard is already on the canvas.
    const seeded = await tool("get_canvas", {});

    if (!seeded.includes("pricing")) {
      throw new Error("the seed did not land a pricing artboard");
    }

    calls.length = 0;

    // An editor tab that answers screenshots with a blank PNG.
    const tab = new StudioClient(
      `ws://${live.wsHost}/studio/live`,
      id,
      {},
      { createWebSocket: authedSocket(await live.cookie(), base) },
    );

    tab.provideShots(() =>
      Promise.resolve({
        missing: [],
        png: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      }),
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
      "list_projects",
      "create_project",
      "get_canvas",
      "read_artboard",
      "edit_artboard",
      "update_canvas",
      "screenshot",
    ];

    if (names.length !== expected.length || !expected.every((name) => names.includes(name))) {
      throw new Error(`expected the 7 studio tools, saw ${names.join(", ")}`);
    }

    // The caller's own project answers, and nothing else is listed.
    const projects = await rpc("tools/call", {
      arguments: {},
      name: "list_projects",
    });

    const [projectsFirst] = decodeText(projects.json).result.content;

    if (!(projectsFirst?.text ?? "").includes(id)) {
      throw new Error("the project list does not name the fresh project");
    }

    // 2-3. Read the canvas, then the pricing artboard.
    const canvas = await named("get_canvas", {});

    if (!canvas.includes("pricing")) {
      throw new Error("the canvas does not list the pricing artboard");
    }

    const read = decodeRead(
      JSON.parse(readProjectContent(await named("read_artboard", { artboard: "pricing" }))),
    );

    // 4-5. Change the price; first with text that is not there, then fixed.
    // The miss must really miss: a substring of the price would apply.
    const attempt = `agent-${Date.now() % 100_000}`;
    await named("edit_artboard", {
      artboard: "pricing",
      attempt,
      new: "901 kr",
      old: "cheapest prices",
    });

    const fixed = await named("edit_artboard", {
      artboard: "pricing",
      attempt: `${attempt}-fix`,
      new: "901 kr",
      old: "900 kr",
    });

    if (!fixed.includes("applied as update")) {
      throw new Error(`the price replacement did not apply: ${fixed}`);
    }

    // The job is only done when a fresh read shows the new price.
    const reread = decodeRead(
      JSON.parse(readProjectContent(await named("read_artboard", { artboard: "pricing" }))),
    );

    if (!reread.source.includes("901 kr")) {
      throw new Error("the price replacement did not stick");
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

    if (calls.length > 9) {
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

    // Another account's project answers exactly like an unknown one.
    const foreign = await rpc("tools/call", {
      arguments: { artboard: "pricing", project: "no-such-project" },
      name: "read_artboard",
    });

    const [foreignFirst] = decodeText(foreign.json).result.content;

    if (!(foreignFirst?.text ?? "").includes("unknown project")) {
      throw new Error("a foreign project did not answer unknown");
    }

    tab.close();
    console.log("AGENT JOB OK");
  } finally {
    await live.done();
  }
};

await main().catch((error: Error) => {
  console.error(`AGENT JOB FAILED: ${error.message}`);
  process.exit(1);
});
