/**
 * The MCP endpoint against the fake Outer: a bad token is 401 with the
 * protected-resource challenge, Outer trouble (429 or 5xx) is 503 with
 * its Retry-After and never 401, and 30 refused tokens a minute from one
 * address earn a 429 without asking Outer again.
 */
import { createHash, randomBytes } from "node:crypto";
import path from "node:path";

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import type { JsonValue } from "areia/live";
import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { MCP_LIMITS_ROOM, clearTokenCache, clientAddress } from "../server/mcp-auth.ts";
import type { DurableStorage, StoredValue } from "../server/live/durable.ts";
import type { RoomActionContext } from "../server/live/room-actions.ts";
import { mcpTake } from "../server/live/room-actions.ts";
import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";

test("an account holds 600 MCP calls a minute, then waits", async () => {
  const data = new Map<string, StoredValue>();

  const storage: DurableStorage = {
    delete: (key) => {
      data.delete(key);

      return Promise.resolve(true);
    },
    get: (key) => Promise.resolve(data.get(key)),
    list: ({ prefix }) =>
      Promise.resolve(new Map([...data].filter(([key]) => key.startsWith(prefix)))),
    put: (key, value) => {
      data.set(key, value);

      return Promise.resolve();
    },
  };

  const ctx: RoomActionContext = {
    params: { project: "limits" },
    room: {
      getConnection: (_id: string) => {
        // The call budget below never looks a connection up.
      },
      getConnections: () => [],
    },
    storage,
  };

  for (let index = 0; index < 600; index += 1) {
    // eslint-disable-next-line no-await-in-loop -- the minute fills one call at a time, in order.
    const taken = await mcpTake(ctx, "acct-1");

    expect(taken.ok).toBe(true);
  }

  const capped = await mcpTake(ctx, "acct-1");

  expect(capped.ok).toBe(false);

  const other = await mcpTake(ctx, "acct-2");

  expect(other.ok).toBe(true);
});

const root = path.join(import.meta.dirname, "..");

let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base: string;

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: outer.url, STUDIO_ACCOUNTS: "acct-test-1" },
  });
  base = app.url.href.replace(/\/+$/u, "");
}, 240_000);

afterAll(async () => {
  await app[Symbol.asyncDispose]();
  await outer.close();
});

beforeEach(() => {
  clearTokenCache();
  outer.switches.accountError = false;
  outer.switches.accountThrottleSec = null;
  outer.switches.accountDelayMs = 0;
});

/** An Outer token for the MCP resource, danced straight from the fake. */
const studioToken = async (): Promise<string> => {
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");

  const approval = await fetch(
    `${outer.url}/oauth/authorize?${new URLSearchParams({
      client_id: `${base}/oauth/client.json`,
      code_challenge: challenge,
      code_challenge_method: "S256",
      redirect_uri: "http://127.0.0.1:9/unused",
      resource: `${base}/mcp`,
      response_type: "code",
      scope: "studio",
      state: "mcptest",
    })}`,
    { redirect: "manual" },
  );

  const code = new URL(approval.headers.get("location") ?? "").searchParams.get("code");

  if (code === null) {
    throw new Error("the fake Outer approved nothing");
  }

  const traded = await fetch(`${outer.url}/oauth/token`, {
    body: new URLSearchParams({
      client_id: `${base}/oauth/client.json`,
      code,
      code_verifier: verifier,
      grant_type: "authorization_code",
      redirect_uri: "http://127.0.0.1:9/unused",
    }),
    headers: { "content-type": "application/x-www-form-urlencoded" },
    method: "POST",
  });

  if (!traded.ok) {
    throw new Error(`the token trade answered ${traded.status}`);
  }

  const granted: unknown = await traded.json();

  // SAFETY: both token endpoints answer `{ access_token }` on a 2xx trade; anything else threw above.
  return (granted as { access_token: string }).access_token;
};

const listed = (): JsonValue => ({
  id: 1,
  jsonrpc: "2.0",
  method: "tools/list",
  params: {},
});

const call = (token: string, address: string, body: JsonValue): Promise<Response> =>
  fetch(`${base}/mcp`, {
    body: JSON.stringify(body),
    headers: {
      authorization: `Bearer ${token}`,
      "cf-connecting-ip": address,
      "content-type": "application/json",
    },
    method: "POST",
  });

test("the client address prefers the edge header, then the proxy chain", () => {
  expect(clientAddress(new Request("http://studio.test/mcp"))).toBe("direct");
  expect(
    clientAddress(
      new Request("http://studio.test/mcp", {
        headers: { "x-forwarded-for": "10.1.2.3, 10.0.0.1" },
      }),
    ),
  ).toBe("10.1.2.3");
  expect(
    clientAddress(
      new Request("http://studio.test/mcp", {
        headers: { "cf-connecting-ip": "10.9.9.9", "x-forwarded-for": "10.1.2.3" },
      }),
    ),
  ).toBe("10.9.9.9");
});

test("the official MCP client connects, lists tools and calls one", async () => {
  const token = await studioToken();
  const client = new Client({ name: "test", version: "1.0.0" });

  await client.connect(
    new StreamableHTTPClientTransport(new URL(`${base}/mcp`), {
      requestInit: { headers: { authorization: `Bearer ${token}` } },
    }),
  );

  expect(client.getServerVersion()?.name).toBe("outer-studio");
  await client.ping();

  const { tools } = await client.listTools();
  const edit = tools.find((tool) => tool.name === "edit_artboard");
  expect(Object.keys(edit?.inputSchema.properties ?? {}).toSorted()).toEqual([
    "artboard",
    "attempt",
    "create",
    "file",
    "new",
    "old",
    "project",
  ]);
  expect(edit?.inputSchema.required).toEqual(["project"]);

  const created = await client.callTool({ arguments: { name: "By hand" }, name: "create_project" });
  expect(created.isError ?? false).toBe(false);

  const projects = await client.callTool({ arguments: {}, name: "list_projects" });
  expect(JSON.stringify(projects.content)).toContain("By hand");

  await client.close();
});

test("a tool naming a malformed project answers unknown, like another account's", async () => {
  const token = await studioToken();

  const unknownOf = async (project: string): Promise<string> => {
    const answer = await call(token, "10.20.30.50", {
      id: 2,
      jsonrpc: "2.0",
      method: "tools/call",
      params: { arguments: { project }, name: "get_canvas" },
    });

    expect(answer.status).toBe(200);

    // SAFETY: tools/call answers a JSON-RPC object with a result on 200; the shape is asserted next.
    const json = (await answer.json()) as {
      result: { content: { text: string }[]; isError?: boolean };
    };

    expect(json.result.isError).toBe(true);

    return json.result.content[0]?.text ?? "";
  };

  // The reserved limits room is not an address: no room is touched.
  expect(await unknownOf(MCP_LIMITS_ROOM)).toContain("unknown project");
  expect(await unknownOf("0123456789abcdef")).toContain("unknown project");
});

test("a bad token is 401 with the protected-resource challenge", async () => {
  const answer = await call("bad-token", "10.20.30.40", listed());

  expect(answer.status).toBe(401);

  const challenge = answer.headers.get("www-authenticate") ?? "";

  expect(challenge).toContain("resource_metadata=");
  expect(challenge).toContain("/.well-known/oauth-protected-resource/mcp");
});

test("Outer 429 becomes 503 with its Retry-After, never 401", async () => {
  outer.switches.accountThrottleSec = 17;
  const token = await studioToken();
  const seen = outer.accountRequests.length;

  const answer = await call(token, "10.20.30.41", listed());

  expect(answer.status).toBe(503);
  expect(answer.headers.get("retry-after")).toBe("17");
  expect(answer.headers.get("www-authenticate")).toBeNull();

  // Trouble is never remembered: asking again asks Outer again.
  const again = await call(token, "10.20.30.41", listed());

  expect(again.status).toBe(503);
  expect(outer.accountRequests.length).toBe(seen + 2);
});

test("Outer 5xx becomes 503 with a default Retry-After", async () => {
  outer.switches.accountError = true;
  const token = await studioToken();

  const answer = await call(token, "10.20.30.42", listed());

  expect(answer.status).toBe(503);
  expect(answer.headers.get("retry-after")).toBe("30");
});

test("thirty refused tokens a minute per address, then 429 without asking Outer", async () => {
  const seen = outer.accountRequests.length;

  for (let index = 0; index < 30; index += 1) {
    // eslint-disable-next-line no-await-in-loop -- the budget counts one refusal per call, in order.
    const answer = await call("flood-token", "10.20.30.43", listed());

    expect(answer.status).toBe(401);
  }

  expect(outer.accountRequests.length).toBe(seen + 30);

  const refused = await call("flood-token", "10.20.30.43", listed());

  expect(refused.status).toBe(429);
  expect(refused.headers.get("retry-after")).toBe("60");
  expect(outer.accountRequests.length).toBe(seen + 30);

  // Another address still gets its own answer from Outer.
  const other = await call("flood-token", "10.20.30.44", listed());

  expect(other.status).toBe(401);
  expect(outer.accountRequests.length).toBe(seen + 31);
});
