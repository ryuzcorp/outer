import { connect } from "node:net";
import type { Socket } from "node:net";
import { setTimeout as sleep } from "node:timers/promises";

import { decodeUpdate, encodeUpdate } from "areia/live";
import type { JsonValue } from "areia/live";
import { Schema } from "effect";
import * as Y from "yjs";

import { StudioClient } from "../client.ts";
import { readProjectContent } from "../mcp.ts";
import { backendFlags, resolveBackend } from "./backend.ts";
import type { Backend } from "./backend.ts";

/**
 * Audience attack checks against the real worker (`vp build` +
 * `vp preview`), or `--target` (workerd, Cello) with `--setup-token`.
 * Build with a setup token first, matching proof/run.ts:
 * `VITE_STUDIO_SETUP_TOKEN=... vp build`. Then run:
 * `VITE_STUDIO_SETUP_TOKEN=... bun apps/studio/server/live/proof/audience.ts`
 *
 * Every check drives public surfaces only. The property under test: no
 * project data (updates, checkpoint, state vector, presence, screenshot
 * request, version) is ever sent to a socket that has not authenticated
 * with the CURRENT token. An unauthenticated socket gets at most a fixed
 * error, and rotation cuts old sockets off even when closing them fails.
 */

let live: Backend;

const results: { check: string; detail: string; ok: boolean }[] = [];

const record = (check: string, ok: boolean, detail = ""): void => {
  results.push({ check, detail, ok });
  console.log(`${ok ? "PASS" : "FAIL"} ${check}${detail === "" ? "" : ` — ${detail}`}`);
};

/** Raw WebSocket handshake; resolves with the socket when 101 arrives. */
const rawUpgrade = (
  pathQuery: string,
  headers: Record<string, string>,
): Promise<{ socket: Socket; status: string }> => {
  const done = Promise.withResolvers<{ socket: Socket; status: string }>();

  const socket = connect(live.tcpPort, live.tcpHost, () => {
    socket.write(
      `GET ${pathQuery} HTTP/1.1\r\nHost: ${live.wsHost}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n${Object.entries(
        headers,
      )
        .map(([key, value]) => `${key}: ${value}\r\n`)
        .join("")}\r\n`,
    );
  });

  let head = "";
  socket.on("data", (chunk: Buffer) => {
    head += chunk.toString("ascii");
    const at = head.indexOf("\r\n\r\n");

    if (at !== -1) {
      const [status] = head.split("\r\n");
      socket.removeAllListeners("data");
      done.resolve({ socket, status: status ?? "" });
    }
  });
  socket.on("error", (error) => done.reject(error));
  setTimeout(() => done.reject(new Error("no handshake answer")), 10_000).unref();

  return done.promise;
};

/** One byte exclusive-or, arithmetically: the linter forbids operators. */
const xorByte = (left: number, right: number): number => {
  let out = 0;
  let weight = 1;
  let a = left;
  let b = right;

  for (let bit = 0; bit < 8; bit += 1) {
    if (a % 2 !== b % 2) {
      out += weight;
    }

    a = Math.floor(a / 2);
    b = Math.floor(b / 2);
    weight *= 2;
  }

  return out;
};

/** One masked client text frame, for raw sockets that speak for themselves. */
const wsSend = (socket: Socket, text: string): void => {
  const payload = Buffer.from(text, "utf-8");

  const mask = [
    Math.floor(Math.random() * 256),
    Math.floor(Math.random() * 256),
    Math.floor(Math.random() * 256),
    Math.floor(Math.random() * 256),
  ];

  const head: number[] = [0x81];

  if (payload.length < 126) {
    head.push(128 + payload.length);
  } else if (payload.length < 65_536) {
    head.push(128 + 126, Math.floor(payload.length / 256), payload.length % 256);
  } else {
    const high = Math.floor(payload.length / 4_294_967_296);
    const low = payload.length % 4_294_967_296;

    head.push(
      128 + 127,
      Math.floor(high / 16_777_216),
      Math.floor(high / 65_536) % 256,
      Math.floor(high / 256) % 256,
      high % 256,
      Math.floor(low / 16_777_216),
      Math.floor(low / 65_536) % 256,
      Math.floor(low / 256) % 256,
      low % 256,
    );
  }

  const masked = Buffer.from(payload);

  for (let index = 0; index < masked.length; index += 1) {
    masked[index] = xorByte(masked[index] ?? 0, mask[index % 4] ?? 0);
  }

  socket.write(Buffer.concat([Buffer.from([...head, ...mask]), masked]));
};

/**
 * Answer the server's close frame on a raw socket: workerd tears the TCP
 * connection down once the close handshake completes, and a socket that
 * never replies lingers past every deadline.
 */
const answerClose = (socket: Socket): void => {
  const reply = (chunk: Buffer): void => {
    if (chunk.length >= 2 && (chunk[0] ?? 0) === 0x88) {
      socket.off("data", reply);
      socket.write(
        Buffer.from([0x88, 0x82, 0x11, 0x22, 0x33, 0x44, xorByte(0x11, 0x03), xorByte(0x22, 0xe8)]),
      );
    }
  };

  socket.on("data", reply);
};

/**
 * Everything a raw socket received, parsed into frames. Server frames are
 * unmasked; every text payload is kept, everything else is counted. A
 * silent socket must never see a text or binary frame: pings and the
 * closing handshake are the only bytes it may ever receive.
 */
interface Heard {
  binary: number;
  bytes: number;
  control: number;
  texts: { at: number; text: string }[];
}

/** One raw socket's recording, with a way to stop listening. */
interface HeardHandle {
  readonly heard: Heard;
  readonly stop: () => void;
}

/** Text of untrusted wire bytes, or nothing for binary frames. */
const isTextData = (data: unknown): data is string => typeof data === "string";

const listen = (socket: Socket): HeardHandle => {
  const heard: Heard = { binary: 0, bytes: 0, control: 0, texts: [] };
  let rest = Buffer.alloc(0);

  const onData = (chunk: Buffer): void => {
    heard.bytes += chunk.length;
    rest = Buffer.concat([rest, chunk]);

    for (;;) {
      if (rest.length < 2) {
        return;
      }

      const opcode = (rest[0] ?? 0) % 16;
      let length = (rest[1] ?? 0) % 128;
      let at = 2;

      if (length === 126) {
        if (rest.length < 4) {
          return;
        }

        length = (rest[2] ?? 0) * 256 + (rest[3] ?? 0);
        at = 4;
      } else if (length === 127) {
        if (rest.length < 10) {
          return;
        }

        length =
          (rest[6] ?? 0) * 16_777_216 +
          (rest[7] ?? 0) * 65_536 +
          (rest[8] ?? 0) * 256 +
          (rest[9] ?? 0);
        at = 10;
      }

      if (rest.length < at + length) {
        return;
      }

      const payload = rest.subarray(at, at + length);
      rest = rest.subarray(at + length);

      if (opcode === 1) {
        heard.texts.push({ at: Date.now(), text: payload.toString("utf-8") });
      } else if (opcode === 2) {
        heard.binary += 1;
      } else if (opcode === 8) {
        // The server said goodbye: a client answers it by hanging up.
        socket.end();
      } else {
        heard.control += 1;
      }
    }
  };

  socket.on("data", onData);

  return {
    heard,
    stop: () => {
      socket.off("data", onData);
    },
  };
};

/** Wait for a raw socket to close, true when it does before the deadline. */
const waitRawClose = (socket: Socket, ms: number): Promise<boolean> => {
  const gate = Promise.withResolvers<boolean>();

  if (socket.destroyed) {
    return Promise.resolve(true);
  }

  socket.on("close", () => gate.resolve(true));
  setTimeout(() => gate.resolve(false), ms).unref();

  return gate.promise;
};

/** Project data on the wire: anything but a fixed error. */
const isProjectData = (text: string): boolean =>
  text.includes('"type":"sync.update"') ||
  text.includes('"type":"sync.sv"') ||
  text.includes('"type":"presence.list"') ||
  text.includes('"type":"shot.request"');

/**
 * Open a real client socket and authenticate it. Resolves once the room
 * answers the join; rejects when the room refuses the authentication.
 */
const openSocket = (project: string, token: string): Promise<WebSocket> => {
  const gate = Promise.withResolvers<WebSocket>();

  const socket = new WebSocket(`ws://${live.wsHost}/studio/live/${project}`);

  socket.addEventListener("open", () => {
    socket.send(JSON.stringify({ token, type: "auth" }));
  });

  const answered = (): void => {
    socket.removeEventListener("message", answered);
    gate.resolve(socket);
  };

  socket.addEventListener("message", answered);
  socket.addEventListener("error", () => gate.reject(new Error("no open")));
  socket.addEventListener("close", () => gate.reject(new Error("no auth")));

  setTimeout(() => gate.reject(new Error("no join")), 10_000).unref();

  return gate.promise;
};

type McpCall = (
  target: string,
  key: string,
  tool: string,
  toolArgs: JsonValue,
) => Promise<{ status: number; text: string }>;

const CheckpointBody = Schema.Struct({
  type: Schema.Literal("sync.update"),
  update: Schema.String,
});

const decodeCheckpoint = Schema.decodeUnknownSync(CheckpointBody);

/** The room's checkpoint update: what a synced tab builds its diff on. */
const captureCheckpoint = async (project: string, token: string): Promise<string> => {
  const socket = await openSocket(project, token);
  const gate = Promise.withResolvers<string>();

  socket.addEventListener("message", (event) => {
    const data: unknown = event.data;

    if (!isTextData(data)) {
      return;
    }

    try {
      gate.resolve(decodeCheckpoint(JSON.parse(data)).update);
    } catch {
      // Heartbeats are not the checkpoint.
    }
  });
  setTimeout(() => gate.reject(new Error("no checkpoint")), 10_000).unref();

  const code = await gate.promise;
  socket.close();

  return code;
};

/** One insert against a checkpoint: what a synced tab would send. */
const diffInsert = (checkpoint: string, file: string, at: number, insert: string): string => {
  const doc = new Y.Doc();
  Y.applyUpdate(doc, decodeUpdate(checkpoint));
  const before = Y.encodeStateVector(doc);

  const text = doc.getMap("files").get(file);

  if (!(text instanceof Y.Text)) {
    throw new TypeError(`${file} is not text`);
  }

  text.insert(at, insert);

  return encodeUpdate(Y.encodeStateAsUpdate(doc, before));
};

const SourceBody = Schema.Struct({ source: Schema.String });
const decodeSource = Schema.decodeUnknownSync(SourceBody);

/** Project source inside an MCP tool answer: the block, not the guidance. */
const projectSource = (answer: string): string =>
  decodeSource(JSON.parse(readProjectContent(answer))).source;

/**
 * Check 1: a socket that never authenticates hears nothing while a person
 * and an agent edit for 10 s — every byte recorded — and 100 of them
 * reconnecting in a loop hear nothing either.
 */
const silentCheck = async (project: string, token: string, mcp: McpCall): Promise<void> => {
  await mcp(project, token, "edit_artboard", {
    create: "abcdef",
    file: "doc.txt",
    old: "",
  });
  await mcp(project, token, "update_canvas", {
    ops: [
      {
        file: "doc.txt",
        height: 100,
        id: "doc",
        name: "Doc",
        op: "add",
        width: 100,
        x: 0,
        y: 0,
      },
    ],
  });

  const person = new StudioClient(`ws://${live.wsHost}/studio/live`, project, token, "person", {});

  person.connect();

  const waitPerson = async (): Promise<void> => {
    if (person.currentVersion > 0) {
      return;
    }

    await sleep(200);
    await waitPerson();
  };

  await waitPerson();

  const first = await rawUpgrade(`/studio/live/${project}`, {});
  answerClose(first.socket);
  const firstHeard = listen(first.socket);

  // Ten seconds of edits: a person typing and an agent writing.
  const stop = Date.now() + 10_000;
  let round = 0;

  const edit = async (): Promise<void> => {
    if (Date.now() >= stop) {
      return;
    }

    round += 1;
    const before = person.view.get("doc.txt") ?? "";
    await person.submitEdits([
      {
        end: before.length,
        file: "doc.txt",
        insert: `/* p${round} */`,
        start: before.length,
      },
    ]);
    await mcp(project, token, "edit_artboard", {
      create: `agent ${round}\n`,
      file: `agent-${round}.txt`,
      old: "",
    });
    await sleep(400);
    await edit();
  };

  await edit();
  await sleep(1000);

  const firstTexts = firstHeard.heard.texts.filter((entry) => isProjectData(entry.text));

  // The close frame can arrive well after the 5 s drop in preview; the
  // old suite waits the same way, and only proves it eventually lands.
  const firstClosed = await waitRawClose(first.socket, 25_000);

  record(
    "silent socket hears no project data in 10 s of edits",
    firstTexts.length === 0 && firstHeard.heard.binary === 0 && firstClosed,
    `${firstHeard.heard.bytes} bytes, ${firstHeard.heard.texts.length} text frames, closed: ${String(firstClosed)}`,
  );
  firstHeard.stop();
  first.socket.destroy();

  // 100 strangers reconnecting in a loop: open, hold briefly, close, open
  // again. None may ever hear a text or binary frame.
  let loopBytes = 0;
  let loopFrames = 0;

  for (let wave = 0; wave < 2; wave += 1) {
    const sockets: Socket[] = [];
    const heard: Heard[] = [];

    for (let i = 0; i < 50; i += 1) {
      // oxlint-disable-next-line no-await-in-loop -- one socket at a time: fifty parallel handshakes trip the per-address pending cap.
      const { socket } = await rawUpgrade(`/studio/live/${project}`, {});
      sockets.push(socket);
      heard.push(listen(socket).heard);
    }

    // oxlint-disable-next-line no-await-in-loop -- each wave edits, then waits, so the strangers above hear a full round of project traffic.
    await mcp(project, token, "edit_artboard", {
      create: `wave ${wave}\n`,
      file: `wave-${wave}.txt`,
      old: "",
    });
    // oxlint-disable-next-line no-await-in-loop -- pacing between waves.
    await sleep(800);

    for (const [index, socket] of sockets.entries()) {
      loopBytes += heard[index]?.bytes ?? 0;
      loopFrames += (heard[index]?.texts.length ?? 0) + (heard[index]?.binary ?? 0);
      socket.destroy();
    }
  }

  person.close();

  record(
    "100 reconnecting strangers hear nothing",
    loopFrames === 0,
    `${loopBytes} bytes over 100 reconnects, ${loopFrames} data frames`,
  );
};

/** Check 2: a wrong token closes with no document, then silence; a right token after a wrong one authenticates. */
const wrongTokenCheck = async (project: string, token: string): Promise<void> => {
  const wrong = await rawUpgrade(`/studio/live/${project}`, {});
  answerClose(wrong.socket);
  const wrongHeard = listen(wrong.socket);
  wsSend(wrong.socket, JSON.stringify({ token: "wrong", type: "auth" }));

  const wrongClosed = await waitRawClose(wrong.socket, 5000);
  await sleep(2000);

  const wrongTexts = wrongHeard.heard.texts.filter((entry) => isProjectData(entry.text));

  record(
    "wrong token closes with no document, then silence",
    wrongClosed && wrongTexts.length === 0 && wrongHeard.heard.binary === 0,
    wrongClosed ? `${wrongHeard.heard.bytes} bytes, then nothing` : "still open",
  );
  wrongHeard.stop();
  wrong.socket.destroy();

  // A right token after a wrong one: a fresh socket authenticates and joins.
  const right = await openSocket(project, token);
  let joined = false;
  right.addEventListener("message", (event) => {
    const data: unknown = event.data;

    if (isTextData(data) && data.includes('"type":"sync.update"')) {
      joined = true;
    }
  });
  await sleep(1500);

  record(
    "right token authenticates after a wrong one",
    joined && right.readyState === WebSocket.OPEN,
    joined ? "joined" : "no join",
  );
  right.close();
};

/** Check 3: rotation cuts the old socket even when it never closes (Cello). */
const rotationCutCheck = async (
  base: string,
  project: string,
  token: string,
  mcp: McpCall,
): Promise<string> => {
  const checkpoint = await captureCheckpoint(project, token);
  const before = await openSocket(project, token);
  const heard: { at: number; text: string }[] = [];
  let closed = false;

  before.addEventListener("message", (event) => {
    const data: unknown = event.data;

    if (isTextData(data)) {
      heard.push({ at: Date.now(), text: data });
    }
  });
  before.addEventListener("close", () => {
    closed = true;
  });

  const rotated = await fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name: project, rotate: true }),
    headers: {
      authorization: `Bearer ${token}`,
      "content-type": "application/json",
    },
    method: "POST",
  });

  const RotatedBody = Schema.Struct({ token: Schema.String });

  const fresh = Schema.decodeUnknownSync(RotatedBody)(await rotated.json()).token;

  const rotationAt = Date.now();

  if (fresh === "") {
    before.close();
    record("token rotation mints a new token", false, "empty token");

    return token;
  }

  record(
    "token rotation mints a new token",
    rotated.status === 200 && fresh !== token,
    String(rotated.status),
  );

  // The old socket may close (workerd) or linger (Cello 0.8.0): either way
  // it must hear no project data after the rotation, and its edits must
  // not land.
  await sleep(live.remote ? 8000 : 3000);

  const afterRotation = heard.filter(
    (entry) => entry.at >= rotationAt && isProjectData(entry.text),
  );

  record(
    "old socket hears no project data after rotation",
    afterRotation.length === 0,
    closed
      ? `closed, ${afterRotation.length} data frames after`
      : `still open, ${afterRotation.length} data frames after`,
  );

  if (!closed && before.readyState === WebSocket.OPEN) {
    before.send(
      JSON.stringify({
        type: "sync.update",
        update: diffInsert(checkpoint, "doc.txt", 0, "ROTATION-LEAK"),
      }),
    );
    await sleep(2000);
  }

  const afterMcp = await mcp(project, fresh, "read_artboard", {
    artboard: "doc",
  });

  let leak = true;
  let afterDetail = `status ${afterMcp.status}`;

  try {
    leak = projectSource(afterMcp.text).includes("ROTATION-LEAK");
  } catch {
    afterDetail = `unreadable answer: ${afterMcp.text.slice(0, 120)}`;
  }

  record(
    "old socket's edits are not applied after rotation",
    afterMcp.status === 200 && !leak,
    closed
      ? `closed socket edits nothing (${afterDetail})`
      : `open socket edit ignored (${afterDetail})`,
  );
  before.close();

  // The old token authenticates nothing anymore.
  const stale = await openSocket(project, token).catch(() => null);

  record(
    "old token authenticates nothing after rotation",
    stale === null,
    stale === null ? "closed" : "still accepted",
  );

  if (stale !== null) {
    stale.close();
  }

  return fresh;
};

/**
 * Check 4: after the process dies (eviction with everything wiped), an
 * authenticated socket still hears the next edit and a silent one does not.
 */
const evictionCheck = async (project: string, token: string, mcp: McpCall): Promise<void> => {
  const back = new StudioClient(`ws://${live.wsHost}/studio/live`, project, token, "back", {});

  back.connect();

  const waitBack = async (): Promise<void> => {
    if (back.currentVersion > 0) {
      return;
    }

    await sleep(200);
    await waitBack();
  };

  await waitBack();

  await live.kill();
  await sleep(1500);
  await live.boot();

  // The authenticated client reconnects and re-authenticates on its own;
  // the next edit must reach it: module memory died with the process.
  await mcp(project, token, "edit_artboard", {
    create: "post-kill\n",
    file: "after.txt",
    old: "",
  });

  const waitAfter = async (left = 150): Promise<boolean> => {
    if ((back.view.get("after.txt") ?? "").includes("post-kill")) {
      return true;
    }

    if (left === 0) {
      return false;
    }

    await sleep(200);

    return waitAfter(left - 1);
  };

  record(
    "authenticated socket hears edits after the process died",
    await waitAfter(),
    "re-authed across the wipe",
  );
  back.close();

  // A silent socket after the wipe hears nothing while edits flow.
  const silent = await rawUpgrade(`/studio/live/${project}`, {});
  answerClose(silent.socket);
  const silentHeard = listen(silent.socket);

  for (let i = 0; i < 6; i += 1) {
    // oxlint-disable-next-line no-await-in-loop -- the six edits land one at a time so the reconnected socket hears each in order.
    await mcp(project, token, "edit_artboard", {
      create: `evict ${i}\n`,
      file: `evict-${i}.txt`,
      old: "",
    });
    // oxlint-disable-next-line no-await-in-loop -- pacing between edits.
    await sleep(500);
  }

  const silentTexts = silentHeard.heard.texts.filter((entry) => isProjectData(entry.text));

  record(
    "silent socket hears nothing after the process died",
    silentTexts.length === 0 && silentHeard.heard.binary === 0,
    `${silentHeard.heard.bytes} bytes during 6 edits`,
  );
  silentHeard.stop();
  silent.socket.destroy();
};

const main = async (): Promise<void> => {
  const project = `audience-${Date.now() % 100_000}`;

  live = resolveBackend(backendFlags(5297), "");

  if (!live.remote && live.setupToken === "") {
    throw new Error("set VITE_STUDIO_SETUP_TOKEN to the token the proof build baked in");
  }

  await live.boot();

  const { base } = live;

  try {
    const decodeToken = Schema.decodeUnknownSync(Schema.Struct({ token: Schema.String }));

    const provision = async (name: string): Promise<string> => {
      const response = await fetch(`${base}/studio/projects`, {
        body: JSON.stringify({ name }),
        headers: {
          "content-type": "application/json",
          "x-setup-token": live.setupToken,
        },
        method: "POST",
      });

      return decodeToken(await response.json()).token;
    };

    const mcp: McpCall = async (
      target: string,
      key: string,
      tool: string,
      toolArgs: JsonValue,
    ): Promise<{ status: number; text: string }> => {
      const response = await fetch(`${base}/studio/mcp/${target}`, {
        body: JSON.stringify({
          id: 1,
          jsonrpc: "2.0",
          method: "tools/call",
          params: { arguments: toolArgs, name: tool },
        }),
        headers: {
          authorization: `Bearer ${key}`,
          "content-type": "application/json",
        },
        method: "POST",
      });

      const answer: unknown = await response.json();

      let text = "";

      try {
        const McpAnswer = Schema.Struct({
          result: Schema.optional(
            Schema.Struct({
              content: Schema.optional(
                Schema.Array(Schema.Struct({ text: Schema.optional(Schema.String) })),
              ),
            }),
          ),
        });

        const [first] = Schema.decodeUnknownSync(McpAnswer)(answer).result?.content ?? [];

        text = first?.text ?? "";
      } catch {
        text = "";
      }

      return { status: response.status, text };
    };

    let token = await provision(project);

    await silentCheck(project, token, mcp);
    await wrongTokenCheck(project, token);
    token = await rotationCutCheck(base, project, token, mcp);
    await evictionCheck(project, token, mcp);

    const failed = results.filter((entry) => !entry.ok);
    console.log(`\n${results.length - failed.length}/${results.length} audience checks passed`);

    if (failed.length > 0) {
      process.exitCode = 1;
    }
  } finally {
    live.done();
  }
};

await main().catch((error: Error) => {
  console.error(error.message);
  process.exit(1);
});
