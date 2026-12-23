import { setTimeout as sleep } from "node:timers/promises";

import type { JsonValue } from "areia/live";
import { Schema } from "effect";

import { StudioClient } from "areia/live";
import type { AgentAnswer } from "./backend.ts";
import { authedSocket, backendFlags, makeAgentCall, resolveBackend } from "./backend.ts";

/**
 * The agent job against the session world: sign in through the fake
 * Outer, seed a canvas, and run all nine agent calls. Every canvas call
 * names its project; the tab's screenshot answers.
 */

const AgentValue = Schema.Struct({ value: Schema.Unknown });
const AgentError = Schema.Struct({ error: Schema.String });

const decodeValue = Schema.decodeUnknownSync(AgentValue);
const decodeError = Schema.decodeUnknownSync(AgentError);

const CanvasValue = Schema.Struct({
  artboards: Schema.Array(Schema.Struct({ file: Schema.String, id: Schema.String })),
});

const ProjectList = Schema.Array(
  Schema.Struct({ id: Schema.String, name: Schema.String, updatedAt: Schema.Number }),
);

const decodeCanvas = Schema.decodeUnknownSync(CanvasValue);
const decodeProjects = Schema.decodeUnknownSync(ProjectList);
const decodeFiles = Schema.decodeUnknownSync(Schema.Array(Schema.String));
const decodeSource = Schema.decodeUnknownSync(Schema.String);
const decodeFileRef = Schema.decodeUnknownSync(Schema.Struct({ file: Schema.String }));
const decodeMove = Schema.decodeUnknownSync(Schema.Struct({ artboards: Schema.Number }));

const decodeShot = Schema.decodeUnknownSync(
  Schema.Struct({ missing: Schema.Array(Schema.String), png: Schema.String }),
);

const decodeCreated = Schema.decodeUnknownSync(
  Schema.Struct({ id: Schema.String, name: Schema.String }),
);

const decodeProvisioned = Schema.decodeUnknownSync(Schema.Struct({ id: Schema.String }));

interface JobCalls {
  readonly error: (name: string, args: JsonValue, key?: string) => Promise<string>;
  readonly value: (name: string, args: JsonValue, key?: string) => Promise<JsonValue>;
}

interface JobLog {
  readonly args: JsonValue;
  readonly error?: string;
  readonly name: string;
  readonly value?: JsonValue;
}

/** The catalog reads: projects, files, canvas, one read and one miss. */
const checkCatalog = async (calls: JobCalls, id: string): Promise<string> => {
  const listed = decodeProjects(await calls.value("projects", []));

  if (!listed.some((entry) => entry.id === id)) {
    throw new Error("the project list does not name the fresh project");
  }

  const names = decodeFiles(await calls.value("files", [id]));

  if (!names.includes("pages/pricing.tsx")) {
    throw new Error("the file list does not name the pricing file");
  }

  const seeded = decodeCanvas(await calls.value("canvas", [id]));

  if (!seeded.artboards.some((artboard) => artboard.id === "pricing")) {
    throw new Error("the seed did not land a pricing artboard");
  }

  const pricingFile = seeded.artboards.find((artboard) => artboard.id === "pricing")?.file;

  if (pricingFile === undefined) {
    throw new Error("the canvas does not list the pricing artboard");
  }

  const read = decodeSource(await calls.value("read", [id, pricingFile]));

  if (!read.includes("900 kr")) {
    throw new Error("the pricing file does not hold the price");
  }

  const attempt = `agent-${Date.now() % 100_000}`;
  const miss = await calls.error("edit", [id, pricingFile, "cheapest prices", "901 kr"], attempt);

  if (!miss.includes("closest")) {
    throw new Error(`the mismatch did not refuse with context: ${miss}`);
  }

  return pricingFile;
};

/** The writes: fix, reread, move and screenshot. */
const checkWrites = async (
  calls: JobCalls,
  id: string,
  pricingFile: string,
  tab: StudioClient,
): Promise<void> => {
  const before = tab.currentVersion;

  const fixed = decodeFileRef(
    await calls.value("edit", [id, pricingFile, "900 kr", "901 kr"], "agent-fix"),
  );

  if (fixed.file !== pricingFile) {
    throw new Error("the price replacement answered the wrong file");
  }

  // The job is only done when a fresh read shows the new price.
  const reread = decodeSource(await calls.value("read", [id, pricingFile]));

  if (!reread.includes("901 kr")) {
    throw new Error("the price replacement did not stick");
  }

  if (tab.currentVersion <= before) {
    throw new Error("the version did not advance");
  }

  const moved = decodeMove(
    await calls.value("update", [id, [{ id: "pricing", op: "move", x: 100, y: 50 }]]),
  );

  if (moved.artboards === 0) {
    throw new Error("the move emptied the canvas");
  }

  const shot = decodeShot(await calls.value("screenshot", [id]));

  if (shot.png.length === 0) {
    throw new Error("screenshot did not come back");
  }
};

const main = async (): Promise<void> => {
  const live = await resolveBackend(backendFlags(5295));

  const project = `agent-${Date.now() % 100_000}`;
  await live.boot();
  const { base } = live;
  const calls: JobLog[] = [];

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
    const call = makeAgentCall(base, await live.agentSecret(), live.accountId);

    const named = async (
      name: string,
      args: JsonValue,
      key?: string,
    ): Promise<{ status: number; answer: AgentAnswer }> => {
      const { answer, status } = await call(name, args, key);

      calls.push({
        args,
        error: "error" in answer ? answer.error : undefined,
        name,
        value: "value" in answer ? answer.value : undefined,
      });

      return { answer, status };
    };

    const value = async (name: string, args: JsonValue, key?: string): Promise<JsonValue> => {
      const { answer, status } = await named(name, args, key);

      if (status !== 200) {
        throw new Error(`agent ${name} answered ${status}`);
      }

      // SAFETY: the agent endpoint answers JSON values; the shape is decoded above.
      return decodeValue(answer).value as JsonValue;
    };

    const error = async (name: string, args: JsonValue, key?: string): Promise<string> => {
      const { answer, status } = await named(name, args, key);

      if (status !== 200) {
        throw new Error(`agent ${name} answered ${status}`);
      }

      return decodeError(answer).error;
    };

    const job: JobCalls = { error, value };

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

    const pricingFile = await checkCatalog(job, id);
    await checkWrites(job, id, pricingFile, tab);

    // The mismatch call refused with the closest current text.
    const mismatch = calls.find((entry) => entry.error?.includes("closest") === true);

    if (mismatch === undefined) {
      throw new Error("no mismatch recovery happened");
    }

    // Another account's project answers exactly like an unknown one.
    const foreign = await named("canvas", ["no-such-project"]);

    if (foreign.status !== 200 || !("error" in foreign.answer)) {
      throw new Error("a foreign project did not answer unknown");
    }

    if (!foreign.answer.error.includes("unknown project")) {
      throw new Error(`a foreign project answered: ${foreign.answer.error}`);
    }

    // A repeated key creates the same project instead of another.
    const created = decodeCreated(await value("createProject", ["keyed"], "agent-job-key"));
    const replayed = decodeCreated(await value("createProject", ["other"], "agent-job-key"));

    if (replayed.id !== created.id || replayed.name !== created.name) {
      throw new Error("a repeated key did not answer the first project");
    }

    const applied = calls.filter((entry) => entry.error === undefined);
    console.log(`\n${calls.length} agent calls, ${applied.length} applied`);

    if (calls.length > 14) {
      throw new Error(`over budget: ${calls.length} calls`);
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
