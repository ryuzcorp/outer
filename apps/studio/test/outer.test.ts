import { createHash } from "node:crypto";
import { createServer } from "node:http";
import type { IncomingMessage, Server } from "node:http";
import { text } from "node:stream/consumers";

import type { FileContent } from "areia/project";
import { createWebsite } from "areia/website";
import { Effect, Schema } from "effect";
import { afterEach, beforeEach, expect, test } from "vite-plus/test";

import { readExample } from "../../../packages/areia/test/example.ts";
import { requireSameOrigin, respond } from "../server/http.ts";
import type { RouteContext } from "../server/http.ts";
import { finishSignIn, signOut, startSignIn } from "../server/oauth.ts";
import { signOut as endStudioSession } from "../server/signin.ts";
import { account, deployStatus, publish, PublishRequest } from "../server/outer.ts";
import { writeCookie } from "../server/session.ts";

const EDITOR = "https://editor.test";

interface Commit {
  readonly base?: string;
  readonly deletes: readonly string[];
  readonly writes: readonly {
    readonly base64?: string;
    readonly content?: string;
    readonly path: string;
  }[];
}

/** What an app holds right after Outer creates it from its template. */
const TEMPLATE_PATHS = [
  "pages/_brand.ts",
  "pages/app.css",
  "pages/index.server.ts",
  "pages/index.tsx",
  "pages/layout.tsx",
  "pages/settings.tsx",
];

const template = (): Map<string, Buffer> =>
  new Map(TEMPLATE_PATHS.map((path) => [path, Buffer.from(`// template ${path}\n`)]));

const gitBlob = (bytes: Buffer): string =>
  createHash("sha1")
    .update(`blob ${String(bytes.length)}\0`)
    .update(bytes)
    .digest("hex");

/** One file as `read_files` answers it: numbered text, or why there is none. */
const readAnswer = (app: ReadonlyMap<string, Buffer>, path: string) => {
  const bytes = app.get(path);

  if (bytes === undefined) {
    return { code: "not_found", error: `${path} not found`, path };
  }

  // Outer's read cap, refused before anything looks at the content.
  if (bytes.length > 262_144) {
    return {
      code: "invalid_argument",
      error: `${path} is ${String(bytes.length)} bytes, over the 262144-byte read cap`,
      path,
    };
  }

  if (bytes.includes(0)) {
    return {
      code: "invalid_argument",
      error: `${path} is binary (${String(bytes.length)} bytes)`,
      path,
    };
  }

  const numbered = bytes
    .toString("utf-8")
    .replace(/\n$/u, "")
    .split("\n")
    .map((line, index) => `${String(index + 1)}│ ${line}`)
    .join("\n");

  return { blob: gitBlob(bytes), path, text: numbered };
};

interface Recorded {
  /** The files each app holds, by app name. */
  readonly apps: Map<string, Map<string, Buffer>>;
  /** Token requests, by grant. */
  readonly grants: string[];
  readonly commits: Commit[];
  readonly created: string[];
  readonly revoked: string[];
}

let outer: Server;
let outerAddress: string;
let recorded: Recorded;

/** Answers in the shapes of Outer's own MCP tools. */
type ToolArgs = Commit & {
  readonly app: string;
  /** Set on `read_files` calls that read rather than list. */
  readonly files?: readonly { readonly path: string }[];
  readonly slug: string;
};

const answerTool = (name: string, args: ToolArgs) => {
  switch (name) {
    case "whoami": {
      return { email: "me@example.com" };
    }

    case "list_apps": {
      return { apps: [{ slug: "mine", url: "https://mine.outer.now" }] };
    }

    case "create_app": {
      recorded.created.push(args.slug);
      recorded.apps.set(args.slug, template());

      return { app: { slug: args.slug }, deploy: { status: "building" } };
    }

    case "read_files": {
      // Outer takes at most this many in one call.
      if ((args.files?.length ?? 0) > 20) {
        throw new Error("files holds 1-20 entries");
      }

      const app = recorded.apps.get(args.app) ?? template();

      return args.files === undefined
        ? {
            files: [...app].map(([path, bytes]) => ({ path, size: bytes.length })),
            sha: "head",
            truncated: false,
          }
        : {
            files: args.files.map(({ path }) => readAnswer(app, path)),
            truncated: false,
          };
    }

    case "commit": {
      recorded.commits.push(args);
      const app = recorded.apps.get(args.app) ?? new Map<string, Buffer>();

      for (const path of args.deletes) {
        app.delete(path);
      }

      for (const { base64, content, path } of args.writes) {
        app.set(
          path,
          base64 === undefined ? Buffer.from(content ?? "") : Buffer.from(base64, "base64"),
        );
      }

      return { deploy: { status: "building" } };
    }

    default: {
      return args.app === "blocked"
        ? { status: "blocked", user_message: "Fix the flagged lines." }
        : { status: "success", url: `https://${args.app}.outer.now` };
    }
  }
};

const answer = async (request: IncomingMessage) => {
  const body = await text(request);
  const form = new URLSearchParams(body);

  switch (request.url) {
    case "/oauth/token": {
      recorded.grants.push(form.get("grant_type") ?? "");
      const renewed = form.get("grant_type") === "refresh_token";

      return renewed && form.get("refresh_token") !== "refresh-1"
        ? { error: "invalid_grant" }
        : {
            access_token: renewed ? "access-2" : "access-1",
            // The first token is already old, so its first use must renew it.
            expires_in: renewed ? 3600 : 0,
            refresh_token: renewed ? "refresh-2" : "refresh-1",
          };
    }

    case "/oauth/revoke": {
      recorded.revoked.push(form.get("token") ?? "");

      return {};
    }

    default: {
      const { params } = JSON.parse(body);

      return params.arguments.slug === "taken"
        ? {
            error: {
              code: -32_602,
              data: { user_message: "That address is taken." },
              message: "slug_taken",
            },
          }
        : {
            result: {
              structuredContent: answerTool(params.name, params.arguments),
            },
          };
    }
  }
};

beforeEach(async () => {
  recorded = { apps: new Map(), commits: [], created: [], grants: [], revoked: [] };
  outer = createServer(async (request, response) => {
    if (request.headers.authorization === "Bearer revoked") {
      response.writeHead(401).end("Sign in to Outer to use this tool");

      return;
    }

    response.end(JSON.stringify(await answer(request)));
  });
  const { promise, resolve } = Promise.withResolvers<null>();
  outer.listen(0, "127.0.0.1", () => resolve(null));
  await promise;
  const address = outer.address();
  const port = address instanceof Object ? address.port : 0;
  outerAddress = `http://127.0.0.1:${port}`;
});

afterEach(() => outer.close());

const contextFor = (
  route: string,
  cookie = "",
  headers: Record<string, string> = {},
): RouteContext => ({
  env: { OUTER_URL: outerAddress, STUDIO_ORIGIN: EDITOR },
  req: {
    raw: new Request(EDITOR + route, { headers: { cookie, ...headers } }),
  },
});

/** The cookies a browser would send back after `response`. */
const cookiesOf = (response: Response): string =>
  response.headers
    .getSetCookie()
    .map((cookie) => cookie.split(";")[0])
    .join("; ");

/** The Studio account whose connection the tests use. */
const STUDIO = "account-a";

const signedIn = (accessToken = "access", expiresIn = 3_600_000): string =>
  writeCookie(
    contextFor("/"),
    "session",
    {
      studio: STUDIO,
      accessToken,
      expiresAt: Date.now() + expiresIn,
      refreshToken: "refresh-1",
    },
    EDITOR,
  );

test("signing in, using, renewing and leaving an account", async () => {
  const start = await respond(startSignIn(contextFor("/outer/connect")));
  const page = new URL(start.headers.get("Location") ?? "");
  const query = Object.fromEntries(page.searchParams);

  expect(page.origin + page.pathname).toBe(`${outerAddress}/oauth/authorize`);
  expect(query).toMatchObject({
    client_id: `${EDITOR}/oauth/client.json`,
    code_challenge_method: "S256",
    redirect_uri: `${EDITOR}/outer/callback`,
    resource: `${outerAddress}/mcp`,
    scope: "apps offline_access",
  });

  const back = new URLSearchParams({
    code: "code-1",
    iss: outerAddress,
    state: query.state ?? "",
  });

  const landed = await respond(
    finishSignIn(contextFor(`/outer/callback?${back}`, cookiesOf(start)), STUDIO),
  );

  expect(await landed.text()).toContain("Connected");

  for (const cookie of landed.headers.getSetCookie()) {
    expect(cookie).toMatch(/Path=\/; HttpOnly; SameSite=Lax; Secure$/u);
  }

  const apps = await respond(account(contextFor("/outer/apps", cookiesOf(landed)), STUDIO));

  expect(await apps.json()).toEqual({
    apps: [{ slug: "mine", url: "https://mine.outer.now" }],
    email: "me@example.com",
  });
  expect(recorded.grants).toEqual(["authorization_code", "refresh_token"]);

  const left = await respond(signOut(contextFor("/outer/disconnect", cookiesOf(apps))));

  expect(recorded.revoked).toEqual(["refresh-2", "access-2"]);
  expect(left.headers.get("Set-Cookie")).toMatch(/^__Host-areia_outer=; Max-Age=0/u);
});

test.each(["state=other", "state=STATE&iss=https://evil.test", "code="])(
  "a callback with %s signs nobody in",
  async (change) => {
    const start = await respond(startSignIn(contextFor("/outer/connect")));
    const page = new URL(start.headers.get("Location") ?? "");
    const state = page.searchParams.get("state") ?? "";

    const query = new URLSearchParams({
      code: "code-1",
      iss: outerAddress,
      state,
      ...Object.fromEntries(new URLSearchParams(change.replace("STATE", state))),
    });

    const landed = await respond(
      finishSignIn(contextFor(`/outer/callback?${query}`, cookiesOf(start)), STUDIO),
    );

    expect(await landed.text()).toContain("did not work");
    expect(cookiesOf(landed)).toBe("__Host-areia_outer_login=");
    expect(recorded.grants).toEqual([]);
  },
);

test("without a session, or with one Outer no longer accepts, it asks to connect", async () => {
  const expired = writeCookie(
    contextFor("/"),
    "session",
    {
      studio: STUDIO,
      accessToken: "access",
      expiresAt: 0,
      refreshToken: "revoked",
    },
    EDITOR,
  );

  const responses = await Promise.all(
    ["", "__Host-areia_outer=garbage", expired, signedIn("revoked")].map((cookie) =>
      respond(account(contextFor("/outer/apps", cookie), STUDIO)),
    ),
  );

  expect(responses.map(({ status }) => status)).toEqual([401, 401, 401, 401]);
  expect(await responses.at(-1)?.json()).toEqual({
    error: "Connect Outer first.",
  });
});

test.each<Record<string, string>>([{}, { origin: "https://evil.test" }, { origin: "null" }])(
  "another website cannot change anything: %o",
  async (headers) => {
    const response = await respond(
      requireSameOrigin(contextFor("/outer/publish", signedIn(), headers)).pipe(
        Effect.as(new Response()),
      ),
    );

    expect(response.status).toBe(403);
  },
);

test.each<Record<string, string>>([
  { origin: EDITOR },
  { origin: "null", "sec-fetch-site": "same-origin" },
  { "sec-fetch-site": "same-origin" },
])("our own page may change things: %o", async (headers) => {
  // Chromium sends `Origin: null` on form navigations (and no `Origin` on
  // fetch) from our `Referrer-Policy: no-referrer` pages; `Sec-Fetch-Site`
  // still reports the trip honestly.
  const response = await respond(
    requireSameOrigin(contextFor("/outer/publish", signedIn(), headers)).pipe(
      Effect.as(new Response()),
    ),
  );

  expect(response.status).toBe(200);
});

/** Publish the launch example with a page at each of `addresses`. */
const publishLaunch = async (
  slug: string,
  isNew: boolean,
  cookie = signedIn(),
  addresses: readonly string[] = ["/"],
  replace = false,
  /** Project files beyond the example, or in place of a page's. */
  extra: readonly (readonly [string, FileContent])[] = [],
) => {
  const example = await readExample("launch");

  const files = new Map<string, FileContent>([
    ...example,
    ...addresses.slice(1).map((address) => {
      const name = `pages${address}.tsx`;

      return [name, "export default () => <p>page</p>;\n"] as const;
    }),
    ...extra,
  ]);

  const { deletes, writes } = createWebsite(
    files,
    addresses.map((address, index) => ({
      file: index === 0 ? "launch.composition.tsx" : `pages${address}.tsx`,
      name: address,
      path: address,
      x: index,
      y: 0,
    })),
  );

  const written = [...writes].map(([path, content]) =>
    content instanceof Uint8Array
      ? { base64: Buffer.from(content).toString("base64"), path }
      : { content, path },
  );

  const context = contextFor("/outer/publish", cookie);

  return respond(publish(context, STUDIO, { deletes, files: written, isNew, replace, slug }));
};

test("a new website creates the app and commits every file where it belongs", async () => {
  const response = await publishLaunch("fresh", true);
  const [commit] = recorded.commits;

  expect(response.status).toBe(200);
  expect(recorded.created).toEqual(["fresh"]);
  expect(commit?.writes.map(({ path }) => path)).toEqual(
    expect.arrayContaining([
      "pages/index.tsx",
      "pages/_site/hero.tsx",
      "pages/_site/shore.m4a",
      "pages/_site/areia/index.ts",
    ]),
  );
  expect(commit?.deletes).toContain("pages/settings.tsx");

  const status = await respond(
    deployStatus(contextFor("/outer/status", signedIn()), STUDIO, "fresh"),
  );

  expect(await status.json()).toEqual({
    status: "success",
    url: "https://fresh.outer.now",
  });
});

const PAGES = ["/", "/pricing", "/blog/post"];

const appFiles = (slug: string): Map<string, Buffer> => recorded.apps.get(slug) ?? new Map();

/** Publish the three pages to a new app, as the editor does the first time. */
const published = async (): Promise<Map<string, Buffer>> => {
  await publishLaunch("fresh", true, signedIn(), PAGES);

  return appFiles("fresh");
};

const again = (addresses: readonly string[], replace = false) =>
  publishLaunch("fresh", false, signedIn(), addresses, replace);

test("publishing the same site again needs no answer and removes nothing", async () => {
  const app = await published();
  const before = [...app.keys()].toSorted();
  const response = await again(PAGES);

  expect(response.status).toBe(200);
  expect(recorded.created).toEqual(["fresh"]);
  expect(recorded.commits.at(-1)).toMatchObject({ base: "head", deletes: [] });
  expect([...app.keys()].toSorted()).toEqual(before);
});

test("a page removed from the canvas is taken down, and nothing else", async () => {
  const app = await published();
  app.set("pages/about.tsx", Buffer.from("export default () => <p>mine</p>;\n"));
  const response = await again(["/"]);

  expect(response.status).toBe(200);
  expect([...app.keys()].filter((path) => /pricing|blog/u.test(path))).toEqual([]);
  // Neither the template's files nor a page added by hand are the site's.
  expect([...app.keys()]).toEqual(
    expect.arrayContaining(["pages/_brand.ts", "pages/app.css", "pages/about.tsx"]),
  );
});

test("a published file changed by hand is kept until the user agrees", async () => {
  const app = await published();
  const mine = Buffer.from("// edited by hand\n");
  app.set("pages/layout.tsx", mine);
  // Edited, and no longer part of the site: deleting it would lose the edit too.
  app.set("pages/pricing/index.tsx", mine);
  const commits = recorded.commits.length;
  const refused = await again(["/", "/blog/post"]);

  expect(refused.status).toBe(409);
  const answerBody = await refused.json();
  expect(answerBody).toMatchObject({
    code: "changed",
    error: expect.stringContaining('"fresh" was changed outside Studio.'),
  });
  expect(answerBody).toMatchObject({ error: expect.stringContaining("pages/layout.tsx") });
  expect(answerBody).toMatchObject({
    error: expect.stringContaining("pages/pricing/index.tsx"),
  });
  expect(recorded.commits).toHaveLength(commits);

  const replaced = await again(["/", "/blog/post"], true);

  expect(replaced.status).toBe(200);
  expect(app.get("pages/layout.tsx")).not.toEqual(mine);
  expect(app.has("pages/pricing/index.tsx")).toBe(false);
});

test("a page made by hand at an address the site wants is asked about first", async () => {
  await publishLaunch("fresh", true);
  const app = appFiles("fresh");
  app.set("pages/pricing.tsx", Buffer.from("export default () => <p>mine</p>;\n"));
  const refused = await again(["/", "/pricing"]);

  expect(await refused.json()).toMatchObject({
    code: "changed",
    error: expect.stringContaining("pages/pricing.tsx"),
  });

  await again(["/", "/pricing"], true);

  expect(app.has("pages/pricing.tsx")).toBe(false);
  expect(app.has("pages/pricing/index.tsx")).toBe(true);
});

test("an edit that keeps the size is found in a site of many files", async () => {
  const addresses = ["/", ...Array.from({ length: 24 }, (_, index) => `/p${String(index)}`)];
  await publishLaunch("fresh", true, signedIn(), addresses);
  const app = appFiles("fresh");
  const last = "pages/p23/index.tsx";
  const size = app.get(last)?.length ?? 0;
  app.set(last, Buffer.from("/".repeat(size)));

  const refused = await again(addresses);

  expect(await refused.json()).toMatchObject({ error: expect.stringContaining(last) });
});

test("the refusal names five files and counts the rest", async () => {
  const addresses = ["/", "/a", "/b", "/c"];
  await publishLaunch("fresh", true, signedIn(), addresses);
  const app = appFiles("fresh");

  for (const path of app.keys()) {
    if (path.endsWith("index.tsx")) {
      app.set(path, Buffer.from("// mine\n"));
    }
  }

  app.set("pages/layout.tsx", Buffer.from("// mine\n"));
  app.set("pages/style.css", Buffer.from("/* mine */\n"));

  const refused = await again(addresses);

  expect(await refused.json()).toMatchObject({
    error: expect.stringMatching(/Publishing would replace (?:[^,]+, ){4}\S+ and 1 more\.$/u),
  });
});

test("a file too large for Outer to read is published again, guarded and removed", async () => {
  // A drawing of 400 KB: text, but past what `read_files` returns.
  const art = new TextEncoder().encode(`<svg>${" ".repeat(400_000)}</svg>`);

  const big = [
    ["big.svg", art],
    ["pages/big.tsx", 'import art from "../big.svg";\nexport default () => <img src={art} />;\n'],
  ] as const;

  const publishBig = (isNew: boolean) =>
    publishLaunch("fresh", isNew, signedIn(), ["/", "/big"], false, big);

  await publishBig(true);
  const app = appFiles("fresh");
  const drawing = "pages/_site/big.svg";
  expect(app.get(drawing)?.length).toBe(art.length);

  const unchanged = await publishBig(false);
  expect(unchanged.status).toBe(200);

  app.set(drawing, Buffer.from("<svg/>"));
  const refused = await publishBig(false);
  expect(await refused.json()).toMatchObject({ error: expect.stringContaining(drawing) });

  app.set(drawing, Buffer.from(art));
  const removed = await again(["/"]);
  expect(removed.status).toBe(200);
  expect(app.has(drawing)).toBe(false);
});

test("signing out of Studio ends its publish connection, which no other account can use", async () => {
  const start = await respond(startSignIn(contextFor("/outer/connect")));
  const state = new URL(start.headers.get("Location") ?? "").searchParams.get("state") ?? "";
  const back = new URLSearchParams({ code: "code-1", iss: outerAddress, state });

  const landed = await respond(
    finishSignIn(contextFor(`/outer/callback?${back}`, cookiesOf(start)), "account-a"),
  );

  const cookie = cookiesOf(landed);

  // Another account in the same browser, had the cookie outlived the first.
  const other = await respond(account(contextFor("/outer/apps", cookie), "account-b"));
  expect(other.status).toBe(401);
  expect(await other.json()).toEqual({ error: "Connect Outer first." });
  expect(recorded.grants).toEqual(["authorization_code"]);

  const left = await endStudioSession(
    new Request(`${EDITOR}/auth/sign-out`, {
      headers: { cookie, origin: EDITOR },
      method: "POST",
    }),
    { OUTER_URL: outerAddress, STUDIO_ORIGIN: EDITOR },
  );

  expect(recorded.revoked).toEqual(["refresh-1", "access-1"]);
  expect(left.headers.getSetCookie()).toContainEqual(
    expect.stringMatching(/^__Host-areia_outer=; Max-Age=0/u),
  );
});

test("publish decodes slugs and payloads within bounds", () => {
  const decode = Schema.decodeUnknownSync(PublishRequest);

  expect(() =>
    decode({ deletes: [], files: [], isNew: true, replace: false, slug: "ok" }),
  ).not.toThrow();

  // A slug past 64 characters refuses at decode, before any app is touched.
  expect(() =>
    decode({ deletes: [], files: [], isNew: true, replace: false, slug: "s".repeat(100) }),
  ).toThrow();

  expect(() =>
    decode({
      deletes: [],
      files: [{ content: "x".repeat(300_000), path: "pages/a.tsx" }],
      isNew: true,
      replace: false,
      slug: "ok",
    }),
  ).toThrow();
});

test("publish refuses paths the document would never hold", async () => {
  const context = contextFor("/outer/publish", signedIn());

  const response = await respond(
    publish(context, STUDIO, {
      deletes: [],
      files: [{ content: "evil", path: "pages/_site/a\\b.tsx" }],
      isNew: true,
      replace: false,
      slug: "hostile",
    }),
  );

  expect(response.status).toBe(400);
  expect(recorded.commits).toEqual([]);
  expect(recorded.created).toEqual([]);
});

test("an app made another way is never overwritten", async () => {
  recorded.apps.set("foreign", template());
  const response = await publishLaunch("foreign", false);

  expect(response.status).toBe(409);
  expect(recorded.commits).toEqual([]);
});

test("Outer's own words reach the user", async () => {
  const taken = await publishLaunch("taken", true);
  expect(await taken.json()).toEqual({ error: "That address is taken." });

  const blocked = await respond(
    deployStatus(contextFor("/outer/status", signedIn()), STUDIO, "blocked"),
  );

  expect(await blocked.json()).toMatchObject({
    status: "blocked",
    user_message: "Fix the flagged lines.",
  });
});

test("a renewed session reaches the browser even when the action fails", async () => {
  const response = await publishLaunch("taken", true, signedIn("old", 0));

  expect(response.status).toBe(422);
  expect(response.headers.get("Set-Cookie")).toContain("refresh-2");
});

test("a session that was not renewed is not written again", async () => {
  const response = await respond(account(contextFor("/outer/apps", signedIn()), STUDIO));

  expect(response.headers.get("Set-Cookie")).toBeNull();
});

test("a file Outer would refuse is caught before the app is created", async () => {
  const response = await respond(
    publish(contextFor("/outer/publish", signedIn()), STUDIO, {
      deletes: [],
      files: [{ content: "x".repeat(300_000), path: "pages/_site/big.tsx" }],
      isNew: true,
      replace: false,
      slug: "fresh",
    }),
  );

  expect(await response.json()).toEqual({
    error: "big.tsx is too large for Outer (256 KB of text at most).",
  });
  expect(recorded.created).toEqual([]);
});
