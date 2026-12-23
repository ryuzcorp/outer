import { connect } from "node:net";
import type { Socket } from "node:net";
import { setTimeout as sleep } from "node:timers/promises";

import { decodeUpdate, encodeUpdate } from "areia/live";
import type { JsonValue } from "areia/live";
import { Schema } from "effect";
import * as Y from "yjs";

import { StudioClient } from "areia/live";
import { authedSocket, backendFlags, resolveBackend } from "./backend.ts";
import type { Backend } from "./backend.ts";

/**
 * Adversarial checks against the real worker: a Void test app with a
 * fake Outer for sign-in. Every check drives public surfaces only: the
 * WebSocket room and the MCP endpoint. Run:
 * `bun apps/studio/server/live/proof/adversarial.ts`
 *
 * The backend signs in through the fake Outer, so sockets carry the
 * session cookie and a real Origin. A refused browser update gets the
 * room's state and a reason on the still-open socket; floods and
 * transport-level oversize frames still close. New Yjs-specific checks:
 * a malformed update and a huge (but receivable) update are refused that
 * way and change nothing; a bad state vector still closes; a replayed
 * update merges harmlessly and never closes; a syntax-breaking update is
 * adopted (persons are never refused for syntax) and echoed back; an MCP
 * retry answers from memory instead of applying twice. Forged origins are
 * stripped at decode, so claiming `origin: "agent"` lands as an ordinary
 * person edit, and a forged Yjs client id merges as a duplicate.
 * Every check that must land builds its update on the room's checkpoint,
 * like a synced tab would: foreign full-state updates race the files map
 * with undefined results and prove nothing.
 */

let live: Backend;

/** The session cookie every proof socket and request carries. */
let cookie = "";

/** A socket factory for the StudioClient seam, with the current session. */
const personSocket = (url: string): WebSocket => authedSocket(cookie, live.base)(url);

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

/** One Yjs update inserting `insert` at `at` in `file`, as both ends see it. */
const textUpdate = (file: string, at: number, insert: string): string => {
  const doc = new Y.Doc();
  const text = new Y.Text();
  doc.getMap("files").set(file, text);
  text.insert(at, insert);

  return encodeUpdate(Y.encodeStateAsUpdate(doc));
};

const CheckpointBody = Schema.Struct({
  type: Schema.Literal("sync.update"),
  update: Schema.String,
});

const decodeCheckpoint = Schema.decodeUnknownSync(CheckpointBody);

/**
 * A real client-side diff: the room's checkpoint, then one insert against
 * it. Foreign full-state updates (a fresh doc that re-creates the file)
 * race the files-map entry with undefined results — adopted but sometimes
 * dropped — so every check that must land uses this instead.
 */
const captureCheckpoint = async (project: string): Promise<string> => {
  const socket = await openSocket(project);
  const gate = Promise.withResolvers<string>();

  socket.addEventListener("message", (event) => {
    const text = messageText(event.data);

    if (text === null) {
      return;
    }

    try {
      gate.resolve(decodeCheckpoint(JSON.parse(text)).update);
    } catch {
      // Heartbeats and presence are not the checkpoint.
    }
  });
  setTimeout(() => gate.reject(new Error("no checkpoint")), 10_000).unref();

  const code = await gate.promise;
  socket.close();

  return code;
};

/**
 * Read a file through a throwaway tab socket, waiting until `want`
 * holds: every state read below goes through the room like a tab,
 * never through /mcp. Only the agent's own edits use the MCP endpoint.
 */
const watchText = async (
  project: string,
  file: string,
  want: (text: string) => boolean = () => true,
  timeoutMs = 30_000,
): Promise<string> => {
  const watcher = new StudioClient(
    `ws://${live.wsHost}/studio/live`,
    project,
    {},
    {
      createWebSocket: personSocket,
    },
  );

  watcher.connect();

  // Poll the synced view, not the rate-limited endpoint: the watch
  // ends when the text lands, so a slow room only waits longer.
  const pollText = async (start: number): Promise<string> => {
    const text = watcher.view.get(file);

    if (text !== undefined && want(text)) {
      return text;
    }

    if (Date.now() - start > timeoutMs) {
      throw new Error(`watch for ${file} timed out`);
    }

    await sleep(250);

    return pollText(start);
  };

  try {
    return await pollText(Date.now());
  } finally {
    watcher.close();
  }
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

const McpContent = Schema.Struct({ text: Schema.optional(Schema.String) });

const McpAnswer = Schema.Struct({
  result: Schema.optional(Schema.Struct({ content: Schema.optional(Schema.Array(McpContent)) })),
});

const decodeMcp = Schema.decodeUnknownSync(McpAnswer);
const decodeMessageText = Schema.decodeUnknownSync(Schema.String);

/** The shapes a socket message arrives in; text is what the proof reads. */
type SocketData = string | Buffer | ArrayBuffer;

/** Text of a socket message, or null for binary frames the proof ignores. */
const messageText = (data: SocketData): string | null => {
  try {
    return decodeMessageText(data);
  } catch {
    return null;
  }
};

/**
 * Open a real client socket: the upgrade already proved the session, so
 * the first message is the room's join answer. Resolves with the socket
 * once the room answers; rejects when the room refuses the handshake.
 */
const openSocket = (project: string): Promise<WebSocket> => {
  const gate = Promise.withResolvers<WebSocket>();

  const socket = personSocket(`ws://${live.wsHost}/studio/live/${project}`);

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

/**
 * Answer the server's close frame on a raw socket: workerd tears the TCP
 * connection down once the close handshake completes, and a socket that
 * never replies lingers past every deadline. Real tabs reply through the
 * browser; raw probes answer here. Only the close frame is ever answered:
 * the checks below attach this before the server may send anything.
 */
const answerClose = (socket: Socket): void => {
  const reply = (chunk: Buffer): void => {
    if (chunk.length >= 2 && (chunk[0] ?? 0) === 0x88) {
      socket.off("data", reply);
      // An empty masked close with code 1000, masked arithmetically like
      // wsSend above: the linter forbids the operators.
      socket.write(
        Buffer.from([0x88, 0x82, 0x11, 0x22, 0x33, 0x44, xorByte(0x11, 0x03), xorByte(0x22, 0xe8)]),
      );
    }
  };

  socket.on("data", reply);
};

/**
 * Open one socket with retries: a burst of simultaneous handshakes may shed
 * past the admission cap, so a refused handshake is backpressure to retry.
 * Browsers reconnect the same way.
 */
const openSocketRetry = async (project: string, left = 5): Promise<WebSocket> => {
  try {
    return await openSocket(project);
  } catch {
    if (left === 0) {
      throw new Error("no open");
    }

    await sleep(200);

    return openSocketRetry(project, left - 1);
  }
};

type McpCall = (
  target: string,
  key: string,
  tool: string,
  toolArgs: Record<string, JsonValue>,
) => Promise<{ status: number; text: string }>;

/**
 * After 45 s idle the room may have hibernated and dropped the socket.
 * Either the idle tab still hears the poke, or a fresh tab syncs the full
 * document with it. Both read through the synced document, never by
 * grepping the base64 checkpoint for plaintext.
 */
const checkIdleHibernation = async (project: string, key: string, mcp: McpCall): Promise<void> => {
  const idle = new StudioClient(
    `ws://${live.wsHost}/studio/live`,
    project,
    {},
    {
      createWebSocket: personSocket,
    },
  );

  idle.connect();

  const waitIdle = async (): Promise<void> => {
    if (idle.currentVersion > 0) {
      return;
    }

    await sleep(200);
    await waitIdle();
  };

  await waitIdle();
  await sleep(45_000);

  await mcp(project, key, "edit_artboard", {
    create: "idle-poke",
    file: "poke.txt",
    old: "",
  });
  await sleep(3000);

  if ((idle.view.get("poke.txt") ?? "").includes("idle-poke")) {
    idle.close();
    record("idle connection still hears the room", true, "after 45 s idle");

    return;
  }

  idle.close();

  const back = new StudioClient(
    `ws://${live.wsHost}/studio/live`,
    project,
    {},
    {
      createWebSocket: personSocket,
    },
  );

  back.connect();

  const waitBack = async (left = 50): Promise<boolean> => {
    if ((back.view.get("poke.txt") ?? "").includes("idle-poke")) {
      return true;
    }

    if (left === 0) {
      return false;
    }

    await sleep(200);

    return waitBack(left - 1);
  };

  const caughtUp = await waitBack();
  back.close();
  record(
    "idle connection still hears the room",
    caughtUp,
    caughtUp ? "resynced after hibernation drop" : "no state after drop",
  );
};

/**
 * A browser socket closed by the server resolves true; an open one times
 * out. The default covers a quiet box; checks under load pass an explicit
 * deadline, because a loaded room can take severalfold longer.
 */
const waitClosed = (socket: WebSocket, ms = 5000): Promise<boolean> => {
  const gate = Promise.withResolvers<boolean>();
  socket.addEventListener("close", () => gate.resolve(true));
  setTimeout(() => gate.resolve(false), ms).unref();

  return gate.promise;
};

interface RawChecks {
  readonly mcp: McpCall;
  readonly project: string;
  readonly token: string;
}

/** Checks 12-14: syntax-breaking and oversize raw updates, MCP retry memory. */
const rawUpdateChecks = async (checks: RawChecks): Promise<void> => {
  const { mcp, project, token: key } = checks;

  // 12. Persons are never refused for syntax: a raw update that stops
  // parsing is adopted as an ordinary edit and echoed back with a version.
  await mcp(project, key, "edit_artboard", {
    create: "export default 1\n",
    file: "parse.tsx",
    old: "",
  });
  const tsxProbe = await openSocket(project);
  await sleep(1500);

  const tsxHeard: string[] = [];
  tsxProbe.addEventListener("message", (event) => {
    const text = messageText(event.data);

    if (text !== null) {
      tsxHeard.push(text);
    }
  });
  tsxProbe.send(
    JSON.stringify({
      type: "sync.update",
      update: textUpdate("parse.tsx", 0, "((("),
    }),
  );
  await sleep(2000);

  const tsxOpen = tsxProbe.readyState === WebSocket.OPEN;

  const tsxEchoed = tsxHeard.some(
    (text) => text.includes('"type":"sync.update"') && text.includes('"version"'),
  );

  const tsxClean = !tsxHeard.some((text) => text.includes('"type":"error"'));

  record(
    "syntax-breaking raw update adopted and echoed",
    tsxOpen && tsxEchoed && tsxClean,
    tsxOpen ? "echoed with a version, no error" : "closed",
  );
  tsxProbe.close();

  // 13. A huge raw update (valid shape, over the file bound) is refused
  // with the room's state and a reason, on the still-open socket.
  const hugeDoc = new Y.Doc();
  const hugeText = new Y.Text();
  hugeDoc.getMap("files").set("huge.txt", hugeText);
  hugeText.insert(0, "z".repeat(300_000));
  const hugeCode = encodeUpdate(Y.encodeStateAsUpdate(hugeDoc));
  const hugeProbe = await openSocket(project);
  await sleep(1500);

  const hugeHeard: string[] = [];
  hugeProbe.addEventListener("message", (event) => {
    const text = messageText(event.data);

    if (text !== null) {
      hugeHeard.push(text);
    }
  });
  hugeProbe.send(JSON.stringify({ type: "sync.update", update: hugeCode }));
  await sleep(2000);

  const hugeOpen = hugeProbe.readyState === WebSocket.OPEN;

  const hugeRefused =
    hugeHeard.some((text) => text.includes("file size bound")) &&
    hugeHeard.some((text) => text.includes('"type":"sync.update"'));

  record(
    "huge raw update refused, socket stays open",
    hugeOpen && hugeRefused,
    hugeOpen ? "state and size reason, still open" : "closed",
  );
  hugeProbe.close();

  // 14. An MCP retry answers from memory instead of applying twice.
  const first = await mcp(project, key, "edit_artboard", {
    attempt: "attack-retry-1",
    file: "doc.txt",
    new: "abcdef RETRIED",
    old: "abcdef",
  });

  const second = await mcp(project, key, "edit_artboard", {
    attempt: "attack-retry-1",
    file: "doc.txt",
    new: "abcdef RETRIED",
    old: "abcdef",
  });

  // A replay keeps the version, says so, and applies nothing twice: the
  // file holds exactly one copy of the retried edit.
  const firstN = /applied as update (?<version>\d+)/u.exec(first.text)?.groups?.version;

  const secondN = /already applied as update (?<version>\d+)/u.exec(second.text)?.groups?.version;

  const reread = await watchText(project, "doc.txt");

  const copies = reread.split("RETRIED").length - 1;

  record(
    "MCP retry answers from memory",
    firstN !== undefined && firstN === secondN && copies === 1,
    second.text.slice(0, 80),
  );
};

/** Checks 17-19: forged origins, resent refusals and forged client ids. */
const originClaimCheck = async (checks: RawChecks): Promise<void> => {
  const { project } = checks;

  // An update that claims `origin: "agent"` gains nothing: decoding
  // strips the forged origin, the room adopts it as an ordinary person
  // edit and broadcasts it without one. The diff builds on the
  // checkpoint, so the rest of the file stands.
  const forgeBase = await captureCheckpoint(project);
  const forger = await openSocket(project);
  const witness = await openSocket(project);
  await sleep(1500);

  const witnessed: string[] = [];
  witness.addEventListener("message", (event) => {
    const text = messageText(event.data);

    if (text !== null) {
      witnessed.push(text);
    }
  });
  forger.send(
    JSON.stringify({
      origin: "agent",
      type: "sync.update",
      update: diffInsert(forgeBase, "doc.txt", 0, "FORGED-ORIGIN"),
    }),
  );
  await sleep(2000);

  const forgedSource = await watchText(project, "doc.txt");

  const forgedLanded = forgedSource.includes("FORGED-ORIGIN") && forgedSource.includes("abcdef");

  const forgedClean =
    forger.readyState === WebSocket.OPEN && !witnessed.some((text) => text.includes('"origin"'));

  record(
    "forged agent origin has no effect",
    forgedLanded && forgedClean,
    forgedLanded ? "ordinary edit, no origin broadcast" : "missing or closed",
  );
  forger.close();
  witness.close();
};

/** A client that keeps resending a refused update is answered, not looped
 * and not disconnected; everyone else keeps editing. */
const resendRefusalCheck = async (checks: RawChecks): Promise<void> => {
  const { project } = checks;

  // A path violation refuses small: sixty heavy resends would spend the
  // project's update budget and close by design, which is a different
  // check. One token a resend never trips it.
  const stubbornDoc = new Y.Doc();
  stubbornDoc.getMap("files").set("../evil.txt", new Y.Text("x"));
  const stubbornCode = encodeUpdate(Y.encodeStateAsUpdate(stubbornDoc));

  const resender = await openSocket(project);
  await sleep(1500);

  let refusalCount = 0;
  resender.addEventListener("message", (event) => {
    if (messageText(event.data)?.includes('"type":"error"') === true) {
      refusalCount += 1;
    }
  });

  const other = new StudioClient(
    `ws://${live.wsHost}/studio/live`,
    project,
    {},
    {
      createWebSocket: personSocket,
    },
  );

  other.connect();

  const waitOther = async (): Promise<void> => {
    if (other.currentVersion > 0) {
      return;
    }

    await sleep(200);
    await waitOther();
  };

  await waitOther();

  // Sixty resends, one marker each: sequential like the room's own turns,
  // so every marker lands on the current end in typed order.
  const resendOnce = async (left: number): Promise<void> => {
    if (left === 0) {
      return;
    }

    resender.send(JSON.stringify({ type: "sync.update", update: stubbornCode }));

    const beforeText = other.view.get("doc.txt") ?? "";

    await other.submitEdits([
      {
        end: beforeText.length,
        file: "doc.txt",
        insert: `/* keep ${left} */`,
        start: beforeText.length,
      },
    ]);
    await sleep(100);
    await resendOnce(left - 1);
  };

  await resendOnce(60);
  await sleep(2000);

  const keptText = await watchText(project, "doc.txt");

  const keptMarks = [...keptText.matchAll(/\/\* keep (?<n>\d+) \*\//gu)].map((match) =>
    Number(match.groups?.n ?? -1),
  );

  const keptOrdered =
    keptMarks.length === 60 &&
    keptMarks.every((value, index) => index === 0 || value < (keptMarks.at(index - 1) ?? 0));

  record(
    "resent refusals never loop nor starve others",
    resender.readyState === WebSocket.OPEN && refusalCount > 0 && keptOrdered,
    `${refusalCount} refusals answered, ${keptMarks.length}/60 other markers in order`,
  );
  resender.close();
  other.close();
};

/** Forging another Yjs client id gains nothing: two divergent diffs from
 * one id share every item id, so the second is a duplicate the room
 * drops. The first stands, the rest of the file stands, both sockets stay
 * open, and authorship still comes from the connection. */
const forgeClientIdCheck = async (checks: RawChecks): Promise<void> => {
  const { project } = checks;

  const forgeIdBase = await captureCheckpoint(project);

  const forgeDiff = (mark: string): string => {
    const doc = new Y.Doc();
    Y.applyUpdate(doc, decodeUpdate(forgeIdBase));
    doc.clientID = 424_242;
    const baseVector = Y.encodeStateVector(doc);

    const text = doc.getMap("files").get("doc.txt");

    if (!(text instanceof Y.Text)) {
      throw new TypeError("doc.txt is not text");
    }

    text.insert(0, mark);

    return encodeUpdate(Y.encodeStateAsUpdate(doc, baseVector));
  };

  const forgeA = await openSocket(project);
  const forgeB = await openSocket(project);

  forgeA.send(JSON.stringify({ type: "sync.update", update: forgeDiff("FORGE-A") }));
  await sleep(1000);
  forgeB.send(JSON.stringify({ type: "sync.update", update: forgeDiff("FORGE-B") }));
  await sleep(2000);

  const forgedIdSource = await watchText(project, "doc.txt");

  const forgedIdSingle =
    forgedIdSource.includes("FORGE-A") &&
    !forgedIdSource.includes("FORGE-B") &&
    forgedIdSource.includes("abcdef");

  const forgedIdAlive =
    forgeA.readyState === WebSocket.OPEN && forgeB.readyState === WebSocket.OPEN;

  record(
    "forged client id merges as one replica, room stays up",
    forgedIdSingle && forgedIdAlive,
    forgedIdAlive ? "first stands, duplicate dropped" : "a socket closed",
  );
  forgeA.close();
  forgeB.close();
};

/**
 * Check 1: the upgrade is the whole gate. Without a session cookie the
 * handshake answers 401 and no socket ever exists, so nothing can leak;
 * with a session but no traffic the open socket hears nothing
 * unsolicited.
 */
const sessionGateChecks = async (authProject: string): Promise<void> => {
  const bare = await rawUpgrade(`/studio/live/${authProject}`, {
    Origin: live.base,
  });

  record("socket without a session never opens", !bare.status.includes("101"), bare.status);
  bare.socket.destroy();

  const silentWs = await rawUpgrade(`/studio/live/${authProject}`, {
    Cookie: cookie,
    Origin: live.base,
  });

  record("socket opens with a session", silentWs.status.includes("101"), silentWs.status);

  answerClose(silentWs.socket);

  let silentHeard = "";

  silentWs.socket.on("data", (chunk: Buffer) => {
    silentHeard += chunk.toString("ascii");
  });

  // The join itself answers with the document; afterwards an idle socket
  // hears nothing unsolicited.
  await sleep(500);
  silentHeard = "";
  await sleep(2000);

  const silentEarly = silentHeard === "";

  record(
    "silent socket hears nothing unsolicited",
    silentWs.socket.destroyed === false && silentEarly,
    silentEarly ? "open, nothing sent" : "leaked",
  );
  silentWs.socket.destroy();
};

/**
 * Check 22: signing out cuts a live socket. The room reproves a used
 * connection at most once a minute: the next beat after the sign-out
 * finds no session, stops the socket hearing and telling, and closes it
 * with 4001, while the Outer token keeps answering the MCP endpoint.
 */
const signOutCheck = async (
  base: string,
  project: string,
  key: string,
  mcp: McpCall,
): Promise<void> => {
  let heardAfter = 0;
  let watching = false;

  const watched = new StudioClient(
    `ws://${live.wsHost}/studio/live`,
    project,
    {
      onVersion: () => {
        if (watching) {
          heardAfter += 1;
        }
      },
    },
    { createWebSocket: personSocket },
  );

  const synced = async (): Promise<void> => {
    if (watched.currentVersion > 0) {
      return;
    }

    await sleep(200);
    await synced();
  };

  watched.connect();
  await synced();

  // An edit right before the sign-out proves the socket is live: its
  // version lands, then nothing more may. The sign-out waits for that
  // version, so a late echo of the edit itself can never count as
  // hearing after the sign-out.
  const proved = watched.currentVersion;

  await mcp(project, key, "edit_artboard", {
    create: "revocation base\n",
    file: "revocation.txt",
    old: "",
  });

  const waitProved = async (left = 150): Promise<void> => {
    if (watched.currentVersion > proved) {
      return;
    }

    if (left === 0) {
      throw new Error("the revocation edit never landed");
    }

    await sleep(200);
    await waitProved(left - 1);
  };

  await waitProved();

  const gone = await fetch(`${base}/auth/sign-out`, {
    headers: { cookie, origin: base },
    method: "POST",
  });

  record("sign-out deletes the session", gone.status === 204, String(gone.status));
  watching = true;

  // The room reproves a used connection at most once a minute; the next
  // beat after the sign-out finds no session and the socket stops
  // hearing, though its knocks keep answering 401.
  await sleep(90_000);

  watched.close();

  record(
    "a signed-out socket hears nothing more",
    heardAfter === 0,
    `${heardAfter} versions after sign-out`,
  );

  // The Outer token is a different credential: the MCP endpoint keeps
  // answering while the session socket hears nothing.
  const canvas = await mcp(project, key, "get_canvas", {});

  record(
    "the MCP token survives the sign-out",
    canvas.text.includes("doc"),
    canvas.text.slice(0, 60),
  );
};

const oversizeMessageCheck = async (checks: RawChecks): Promise<void> => {
  const { project } = checks;

  const fat = await openSocket(project);
  await sleep(1500);

  const fatHeard: string[] = [];
  fat.addEventListener("message", (event) => {
    const text = messageText(event.data);

    if (text !== null) {
      fatHeard.push(text);
    }
  });
  fat.send(
    JSON.stringify({
      type: "sync.update",
      update: `x${"y".repeat(600_000)}`,
    }),
  );
  await sleep(2000);

  const fatOpen = fat.readyState === WebSocket.OPEN;

  const fatRefused =
    fatHeard.some((text) => text.includes('"type":"error"')) &&
    fatHeard.some((text) => text.includes('"type":"sync.update"'));

  record(
    "oversize message refused, socket stays open",
    fatOpen && fatRefused,
    fatOpen ? "state and reason, still open" : "closed",
  );
  fat.close();
};

/** Check 9: a malformed update is refused with the room's state and a
 * reason, on the still-open socket; the document stands. */
const malformedUpdateCheck = async (checks: RawChecks): Promise<void> => {
  const { project } = checks;

  const probe = await openSocket(project);

  const beforeDoc = await watchText(project, "doc.txt");

  await sleep(1500);

  const probeHeard: string[] = [];
  probe.addEventListener("message", (event) => {
    const text = messageText(event.data);

    if (text !== null) {
      probeHeard.push(text);
    }
  });
  probe.send(JSON.stringify({ type: "sync.update", update: "!!!nope!!!" }));
  await sleep(2000);

  const probeOpen = probe.readyState === WebSocket.OPEN;

  const probeRefused =
    probeHeard.some((text) => text.includes('"type":"error"')) &&
    probeHeard.some((text) => text.includes('"type":"sync.update"'));

  const afterDoc = await watchText(project, "doc.txt");

  record(
    "malformed update refused, socket stays open, document stands",
    probeOpen && probeRefused && beforeDoc === afterDoc,
    probeOpen ? "state and reason, unchanged" : "closed",
  );
  probe.close();
};

/** Check 11: a replayed update merges harmlessly and never closes. */
const replayCheck = async (checks: RawChecks): Promise<void> => {
  const { project } = checks;

  const replayBase = await captureCheckpoint(project);
  const replayUpdate = diffInsert(replayBase, "doc.txt", 0, "REPLAY");
  const replay = await openSocket(project);
  replay.send(JSON.stringify({ type: "sync.update", update: replayUpdate }));
  await sleep(1000);
  replay.send(JSON.stringify({ type: "sync.update", update: replayUpdate }));
  await sleep(1000);

  const replayed = await watchText(project, "doc.txt");

  const replayOnce =
    replayed.includes("REPLAY") &&
    replayed.indexOf("REPLAY") === replayed.lastIndexOf("REPLAY") &&
    replayed.includes("abcdef");

  record(
    "replayed update applies once, socket stays open",
    replayOnce && replay.readyState === WebSocket.OPEN,
    replayed.slice(0, 80),
  );
  replay.close();
};

const main = async (): Promise<void> => {
  // A fresh project per run: the worker's storage outlives a single run,
  // so reusing a name would resync against a previous run's text.
  const name = `attack-${Date.now() % 100_000}`;

  live = await resolveBackend(backendFlags(5293));

  await live.boot();

  const { base } = live;

  try {
    const IdBody = Schema.Struct({ id: Schema.String });
    const decodeId = Schema.decodeUnknownSync(IdBody);

    cookie = await live.cookie();
    const key = await live.outerToken();

    const provision = async (projectName: string): Promise<string> => {
      const response = await fetch(`${base}/studio/projects`, {
        body: JSON.stringify({ name: projectName }),
        headers: {
          "content-type": "application/json",
          cookie,
        },
        method: "POST",
      });

      if (response.status !== 201) {
        throw new Error(`provisioning answered ${response.status}`);
      }

      return decodeId(await response.json()).id;
    };

    const mcp: McpCall = async (
      target: string,
      bearer: string,
      tool: string,
      toolArgs: Record<string, JsonValue>,
    ): Promise<{ status: number; text: string }> => {
      const response = await fetch(`${base}/mcp`, {
        body: JSON.stringify({
          id: 1,
          jsonrpc: "2.0",
          method: "tools/call",
          params: { arguments: { ...toolArgs, project: target }, name: tool },
        }),
        headers: {
          authorization: `Bearer ${bearer}`,
          "content-type": "application/json",
        },
        method: "POST",
      });

      const answer: unknown = await response.json();

      let text = "";

      try {
        const [first] = decodeMcp(answer)?.result?.content ?? [];
        text = first?.text ?? "";
      } catch {
        text = "";
      }

      return { status: response.status, text };
    };

    // 0. Without a session there is no provisioning, as in production.
    const anonymous = await fetch(`${base}/studio/projects`, {
      body: JSON.stringify({ name: "stranger" }),
      headers: { "content-type": "application/json" },
      method: "POST",
    });

    record(
      "provisioning without a session is refused",
      anonymous.status === 401,
      String(anonymous.status),
    );

    // 1. Wrong or missing credentials are refused on both surfaces. The
    // upgrade itself proves the session: no socket without an account
    // ever exists, and a bad bearer answers 401 with the resource it
    // takes the token for, never the document.
    const project = await provision(name);

    await sessionGateChecks(project);

    const wrongMcp = await mcp(project, "wrong", "get_canvas", {});

    record("wrong MCP token refused", wrongMcp.status === 401, String(wrongMcp.status));

    // 2. A foreign Origin is refused on the WebSocket, even with a valid
    // session: only our own pages open sockets.
    const evil = await rawUpgrade(`/studio/live/${project}`, {
      Cookie: cookie,
      Origin: "https://evil.test",
    });

    record("foreign origin refused", !evil.status.includes("101"), evil.status);
    evil.socket.destroy();

    // 3. An oversize message is refused with the room's state and a reason,
    // on the still-open socket. (A bare raw socket may die here instead:
    // it never answers pings. A real tab answers, so the check uses one.)
    await oversizeMessageCheck({ mcp, project, token: key });

    // 4. Seed through the MCP, then check convergence basics.
    await mcp(project, key, "edit_artboard", {
      create: "abcdef",
      file: "doc.txt",
      old: "",
    });
    await mcp(project, key, "update_canvas", {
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

    // 5. Two inserts at the same offset both land: the known merge limit
    // says both inserts survive, and every copy converges on one text.
    // Both build on the same checkpoint, like two synced tabs would.
    const base5 = await captureCheckpoint(project);
    const c1 = await openSocket(project);
    const c2 = await openSocket(project);

    c1.send(
      JSON.stringify({
        type: "sync.update",
        update: diffInsert(base5, "doc.txt", 0, "ONE"),
      }),
    );
    c2.send(
      JSON.stringify({
        type: "sync.update",
        update: diffInsert(base5, "doc.txt", 0, "TWO"),
      }),
    );

    const source = await watchText(
      project,
      "doc.txt",
      (text) => text.includes("ONE") && text.includes("TWO"),
    );

    const ordered = source.includes("ONE") && source.includes("TWO");
    record("same-offset inserts converge", ordered, source.slice(0, 120));

    c1.close();
    c2.close();

    // 6. Flood above the rate: the offender is closed, the room survives.
    const fl = await openSocket(project);
    await sleep(1000);

    const flClosed = waitClosed(fl);

    for (let i = 0; i < 150; i += 1) {
      fl.send(
        JSON.stringify({
          type: "sync.update",
          update: textUpdate(`f${i}.txt`, 0, "x"),
        }),
      );
    }

    const floodClosed = await flClosed;

    const afterFlood = await openSocket(project);
    let floodHeard = false;
    afterFlood.addEventListener("message", (event) => {
      if (messageText(event.data)?.includes("sync.update") === true) {
        floodHeard = true;
      }
    });
    await sleep(2000);

    record(
      "flood is rate-limited, room survives",
      floodClosed && floodHeard,
      floodClosed ? "offender closed, room answers" : "offender stayed open",
    );
    fl.close();
    afterFlood.close();

    // 7. Thirty connections to one project: one account holds that many,
    // and the thirty-first is refused. The handshakes ramp in small
    // batches with a settle between them: a real crowd never lands in the
    // same millisecond, and Cello 0.8.0 refuses work past 64 events in
    // flight per cell, so an unpaced burst sheds handshakes that are not
    // a product refusal.
    const openCrowd = async (batch: number): Promise<WebSocket[]> => {
      if (batch >= 30) {
        return [];
      }

      const opened = await Promise.all(
        Array.from({ length: 10 }, () => openSocketRetry(project, 20)),
      );

      await sleep(500);

      return [...opened, ...(await openCrowd(batch + 10))];
    };

    const crowd = await openCrowd(0);

    record("30 connections open", crowd.length === 30, `${crowd.length} open`);

    // The thirty-first socket from the same account is refused: the room
    // never lets it join, so it hears nothing instead of wedging the
    // room. The handshake may still answer 101 first — peer.close() on
    // this path does not always end the socket, the missing mark is the
    // real cut — so the check watches for the join instead of the close:
    // no state vector, no document, ever.
    const extra = await rawUpgrade(`/studio/live/${project}`, {
      Cookie: cookie,
      Origin: live.base,
    });

    answerClose(extra.socket);

    let extraHeard = "";

    extra.socket.on("data", (chunk: Buffer) => {
      extraHeard += chunk.toString("ascii");
    });
    await sleep(5000);

    const neverJoined =
      !extraHeard.includes('"type":"sync.sv"') && !extraHeard.includes('"type":"sync.update"');

    record(
      "thirty-first connection never joins",
      neverJoined,
      neverJoined ? extra.status : `leaked ${extraHeard.length} bytes`,
    );
    extra.socket.destroy();

    for (const socket of crowd) {
      socket.close();
    }

    await sleep(1000);

    // 8. Size bounds refuse with a reason. Past the file bound the tool
    // contract refuses at decode, before the room ever sees the call.
    const tooBig = await mcp(project, key, "edit_artboard", {
      create: "z".repeat(300_000),
      file: "big.bin",
      old: "",
    });

    record(
      "oversize file refused",
      tooBig.text.includes("edit_artboard needs"),
      tooBig.text.slice(0, 100),
    );

    // 9. A malformed update is refused with the room's state and a reason,
    // on the still-open socket; the document stands.
    await malformedUpdateCheck({ mcp, project, token: key });

    // 10. A bad state vector closes only its socket.
    const svProbe = await openSocket(project);
    const svClosed = waitClosed(svProbe);
    svProbe.send(JSON.stringify({ sv: "!!!", type: "sync.sv" }));

    record("bad state vector closed", await svClosed, "vector rejected");
    svProbe.close();

    // 11. A replayed update merges harmlessly and never closes.
    await replayCheck({ mcp, project, token: key });

    await rawUpdateChecks({ mcp, project, token: key });

    // 15. An idle connection may not survive hibernation: the room drops
    // sockets it cannot hold, and the client resyncs on reconnect. After
    // 45 s idle, either the socket still hears the poke, or a fresh socket
    // gets the full document with it.
    await checkIdleHibernation(project, key, mcp);

    // 16. A client that never reads must not wedge the room for the rest.
    // The deaf socket authenticates, then stays connected and unread for
    // 60 s while the agent writes and another client edits; the server's
    // memory must stay flat and the hearing client's appends must all
    // land in order.
    const deaf = await rawUpgrade(`/studio/live/${project}`, {
      Cookie: cookie,
      Origin: live.base,
    });

    await sleep(500);

    const hearing = new StudioClient(
      `ws://${live.wsHost}/studio/live`,
      project,
      {},
      {
        createWebSocket: personSocket,
      },
    );

    hearing.connect();

    const waitHearing = async (): Promise<void> => {
      if (hearing.currentVersion > 0) {
        return;
      }

      await sleep(200);
      await waitHearing();
    };

    await waitHearing();

    const rss: number[] = [];

    const floodOnce = async (left: number): Promise<void> => {
      if (left === 0) {
        return;
      }

      await mcp(project, key, "edit_artboard", {
        create: "x",
        file: `deaf-${left}.txt`,
        old: "",
      });

      if (left % 10 === 0) {
        // The whole server process tree, not the supervisor CLI: measuring
        // the bare `vp` pid missed the worker and always read near zero.
        const kb = live.rssKb();

        if (kb !== null) {
          rss.push(kb);
        }
      }

      await floodOnce(left - 1);
    };

    const probeOnce = async (left: number): Promise<void> => {
      if (left === 0) {
        return;
      }

      const beforeText = hearing.view.get("doc.txt") ?? "";
      const mark = `/* probe ${left} */`;

      await hearing.submitEdits([
        {
          end: beforeText.length,
          file: "doc.txt",
          insert: mark,
          start: beforeText.length,
        },
      ]);
      await sleep(1000);
      await probeOnce(left - 1);
    };

    await Promise.all([floodOnce(120), probeOnce(60)]);

    const probeText = await watchText(project, "doc.txt");

    const marks = [...probeText.matchAll(/\/\* probe (?<n>\d+) \*\//gu)].map((match) =>
      Number(match.groups?.n ?? -1),
    );

    const marksOrdered =
      marks.length === 60 &&
      marks.every((value, index) => index === 0 || value < (marks.at(index - 1) ?? 0));

    const rssGrowth = rss.length < 2 ? 0 : (rss.at(-1) ?? 0) - (rss.at(0) ?? 0);

    record(
      "room survives a client that never reads",
      marksOrdered && rssGrowth < 50_000,
      `${marks.length}/60 probes in order, RSS +${rssGrowth} KB over 60 s`,
    );
    hearing.close();
    deaf.socket.destroy();

    // 17. An update that claims `origin: "agent"` gains nothing.
    await originClaimCheck({ mcp, project, token: key });

    // 18. A client that keeps resending a refused update is answered, not
    // looped and not disconnected; everyone else keeps editing.
    await resendRefusalCheck({ mcp, project, token: key });

    // 19. Forging another Yjs client id gains nothing.
    await forgeClientIdCheck({ mcp, project, token: key });

    // 20. A project at the size limit refuses with a reason, not a crash.
    // A creation answers "created ...", a replacement "applied as update":
    // either one means the project grew and the fill goes on. Quarter-
    // megabyte files fill the 16 MB project at the 68th, so the bound
    // below only stops a runaway fill.
    const fillOnce = async (i: number): Promise<string> => {
      if (i >= 100) {
        return "";
      }

      const answer = await mcp(project, key, "edit_artboard", {
        create: "z".repeat(250_000),
        file: `bulk-${i}.txt`,
        old: "",
      });

      // The update budget speaks first when the fill is this fast: a real
      // agent waits and retries.
      if (answer.text.includes("retry shortly")) {
        await sleep(1000);

        return fillOnce(i);
      }

      if (!answer.text.includes("applied as update") && !answer.text.includes("created ")) {
        return answer.text;
      }

      return fillOnce(i + 1);
    };

    const sized = await fillOnce(0);

    record("project at the size limit refused", sized.includes("size bound"), sized.slice(0, 100));

    // 21. The process dies; the document does not. A client that reconnects
    // after the eviction gets the whole document, not a gap: the synced
    // files include a bulk file from before the kill. A project deleted
    // before the kill stays gone after it: the upgrade is refused, and a
    // new project still works. Only a real server keeps its storage
    // across a kill: the local test app recreates it, so this check runs
    // only --target.
    if (live.remote) {
      const doomed = await provision(`doomed-${Date.now() % 100_000}`);

      const deleted = await fetch(`${base}/studio/projects/${doomed}`, {
        headers: { cookie },
        method: "DELETE",
      });

      record("delete removes the project", deleted.status === 200, String(deleted.status));

      await live.kill();
      await sleep(1500);
      await live.boot();

      const revived = new StudioClient(
        `ws://${live.wsHost}/studio/live`,
        project,
        {},
        {
          createWebSocket: personSocket,
        },
      );

      revived.connect();

      // A large project restores from the bucket on first touch; under load
      // that can take severalfold longer than the join, so the deadline is
      // generous and only proves the full state lands, not how fast.
      const waitRevived = async (left = 150): Promise<boolean> => {
        if (revived.view.has("bulk-0.txt")) {
          return true;
        }

        if (left === 0) {
          return false;
        }

        await sleep(200);

        return waitRevived(left - 1);
      };

      const resynced = await waitRevived();

      record(
        "client resyncs after the process died",
        resynced,
        resynced ? "full state with pre-kill content" : "no full state after restart",
      );
      revived.close();

      // A freshly restarted cell answers slowly: retry a hung handshake,
      // but a join ever is a failure either way.
      let ghostStatus = "no handshake answer";

      for (let attempt = 0; attempt < 3; attempt += 1) {
        try {
          // eslint-disable-next-line no-await-in-loop -- one knock at a time: a second simultaneous handshake would shed like a crowd.
          const ghost = await rawUpgrade(`/studio/live/${doomed}`, {
            Cookie: cookie,
            Origin: live.base,
          });

          ghostStatus = ghost.status;
          ghost.socket.destroy();
          break;
        } catch {
          // Hung: the next attempt knocks again.
        }
      }

      record("deleted project stays gone after a kill", !ghostStatus.includes("101"), ghostStatus);

      const reborn = await fetch(`${base}/studio/projects`, {
        body: JSON.stringify({ name: `reborn-${Date.now() % 100_000}` }),
        headers: { "content-type": "application/json", cookie },
        method: "POST",
      });

      record("new projects work after a kill", reborn.status === 201, String(reborn.status));
    } else {
      console.log("SKIP client resyncs after the process died (local storage is recreated)");
    }

    // 22. Signing out cuts a live socket: the next recheck finds no
    // session and the socket hears nothing more, while the Outer token
    // keeps answering the MCP endpoint.
    await signOutCheck(base, project, key, mcp);

    const failed = results.filter((entry) => !entry.ok);
    console.log(`\n${results.length - failed.length}/${results.length} adversarial checks passed`);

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
