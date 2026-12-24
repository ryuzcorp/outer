import { createServer } from "node:http";
import type { IncomingMessage, Server } from "node:http";
import { text } from "node:stream/consumers";

import { createWebsite } from "areia/website";
import { Effect, Schema } from "effect";
import { afterEach, beforeEach, expect, test } from "vite-plus/test";

import { readExample } from "../../../packages/areia/test/example.ts";
import { requireSameOrigin, respond } from "../server/http.ts";
import type { RouteContext } from "../server/http.ts";
import { finishSignIn, signOut, startSignIn } from "../server/oauth.ts";
import { account, deployStatus, publish, PublishRequest } from "../server/outer.ts";
import { writeCookie } from "../server/session.ts";

const EDITOR = "https://editor.test";

interface Commit {
  readonly deletes: readonly string[];
  readonly writes: readonly { readonly path: string }[];
}

/** What an app holds right after Outer creates it from its template. */
const TEMPLATE = [
  "pages/_brand.ts",
  "pages/app.css",
  "pages/index.server.ts",
  "pages/index.tsx",
  "pages/layout.tsx",
  "pages/settings.tsx",
];

interface Recorded {
  /** The files each app holds, by address. */
  readonly apps: Map<string, Set<string>>;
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
const answerTool = (name: string, args: Commit & { app: string; slug: string }) => {
  switch (name) {
    case "whoami": {
      return { email: "me@example.com" };
    }

    case "list_apps": {
      return { apps: [{ slug: "mine", url: "https://mine.outer.now" }] };
    }

    case "create_app": {
      recorded.created.push(args.slug);
      recorded.apps.set(args.slug, new Set(TEMPLATE));

      return { app: { slug: args.slug }, deploy: { status: "building" } };
    }

    case "read_files": {
      return {
        files: [...(recorded.apps.get(args.app) ?? TEMPLATE)].map((path) => ({ path })),
        truncated: false,
      };
    }

    case "commit": {
      recorded.commits.push(args);
      const app = recorded.apps.get(args.app) ?? new Set();

      for (const path of args.deletes) {
        app.delete(path);
      }

      for (const { path } of args.writes) {
        app.add(path);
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

const signedIn = (accessToken = "access", expiresIn = 3_600_000): string =>
  writeCookie(
    contextFor("/"),
    "session",
    {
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
    finishSignIn(contextFor(`/outer/callback?${back}`, cookiesOf(start))),
  );

  expect(await landed.text()).toContain("Connected");

  for (const cookie of landed.headers.getSetCookie()) {
    expect(cookie).toMatch(/Path=\/; HttpOnly; SameSite=Lax; Secure$/u);
  }

  const apps = await respond(account(contextFor("/outer/apps", cookiesOf(landed))));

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
      finishSignIn(contextFor(`/outer/callback?${query}`, cookiesOf(start))),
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
      accessToken: "access",
      expiresAt: 0,
      refreshToken: "revoked",
    },
    EDITOR,
  );

  const responses = await Promise.all(
    ["", "__Host-areia_outer=garbage", expired, signedIn("revoked")].map((cookie) =>
      respond(account(contextFor("/outer/apps", cookie))),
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
) => {
  const example = await readExample("launch");

  const files = new Map([
    ...example,
    ...addresses.slice(1).map((address) => {
      const name = `pages${address}.tsx`;

      return [name, "export default () => <p>page</p>;\n"] as const;
    }),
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

  return respond(publish(context, { deletes, files: written, isNew, slug }));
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

  const status = await respond(deployStatus(contextFor("/outer/status", signedIn()), "fresh"));

  expect(await status.json()).toEqual({
    status: "success",
    url: "https://fresh.outer.now",
  });
});

test("publishing again updates the same app and takes removed pages down", async () => {
  await publishLaunch("fresh", true, signedIn(), ["/", "/pricing", "/blog/post"]);
  const response = await publishLaunch("fresh", false);
  const files = [...(recorded.apps.get("fresh") ?? [])];

  expect(response.status).toBe(200);
  expect(recorded.created).toEqual(["fresh"]);
  expect(files.filter((path) => /pricing|blog/u.test(path))).toEqual([]);
  // The template's own files are not the site's to remove.
  expect(files).toEqual(expect.arrayContaining(["pages/_brand.ts", "pages/app.css"]));
});

test("publish decodes slugs and payloads within bounds", () => {
  const decode = Schema.decodeUnknownSync(PublishRequest);

  expect(() => decode({ deletes: [], files: [], isNew: true, slug: "ok" })).not.toThrow();

  // A slug past 64 characters refuses at decode, before any app is touched.
  expect(() => decode({ deletes: [], files: [], isNew: true, slug: "s".repeat(100) })).toThrow();

  expect(() =>
    decode({
      deletes: [],
      files: [{ content: "x".repeat(300_000), path: "pages/a.tsx" }],
      isNew: true,
      slug: "ok",
    }),
  ).toThrow();
});

test("publish refuses paths the document would never hold", async () => {
  const context = contextFor("/outer/publish", signedIn());

  const response = await respond(
    publish(context, {
      deletes: [],
      files: [{ content: "evil", path: "pages/_site/a\\b.tsx" }],
      isNew: true,
      slug: "hostile",
    }),
  );

  expect(response.status).toBe(400);
  expect(recorded.commits).toEqual([]);
  expect(recorded.created).toEqual([]);
});

test("an app made another way is never overwritten", async () => {
  recorded.apps.set("foreign", new Set(TEMPLATE));
  const response = await publishLaunch("foreign", false);

  expect(response.status).toBe(409);
  expect(recorded.commits).toEqual([]);
});

test("Outer's own words reach the user", async () => {
  const taken = await publishLaunch("taken", true);
  expect(await taken.json()).toEqual({ error: "That address is taken." });

  const blocked = await respond(deployStatus(contextFor("/outer/status", signedIn()), "blocked"));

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
  const response = await respond(account(contextFor("/outer/apps", signedIn())));

  expect(response.headers.get("Set-Cookie")).toBeNull();
});

test("a file Outer would refuse is caught before the app is created", async () => {
  const response = await respond(
    publish(contextFor("/outer/publish", signedIn()), {
      deletes: [],
      files: [{ content: "x".repeat(300_000), path: "pages/_site/big.tsx" }],
      isNew: true,
      slug: "fresh",
    }),
  );

  expect(await response.json()).toEqual({
    error: "big.tsx is too large for Outer (256 KB of text at most).",
  });
  expect(recorded.created).toEqual([]);
});
