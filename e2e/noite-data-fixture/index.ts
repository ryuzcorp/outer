// Minimal hosted fixture for the live contract jobs: the bindings in
// cloudflare.config.ts are what Outer's data adapter lists (D1 `demo`, R2
// `uploads`, DO class `Counter`), the default route is a real HTML page with
// one same-origin link (the after-live crawl's positive evidence), `/about`
// is that link's target, `/headers` echoes the request Headers for edge-auth
// cookie/header probes, and `/ws` is a WebSocket echo for the upgrade probe.
import type { Env } from "./cloudflare.config.ts";

export class Counter {
  async fetch(request: Request): Promise<Response> {
    return Response.json({ path: new URL(request.url).pathname });
  }
}

type Pair = { 0: unknown; 1: WebSocketLike };
type WebSocketLike = {
  accept: () => void;
  addEventListener: (name: string, handler: (event: { data: unknown }) => void) => void;
  send: (data: string) => void;
};

// The crawl's positive evidence: visible text plus one same-origin link it
// may follow. The cross-origin link must never be fetched (the crawler only
// forwards same-origin paths), so the fixture can prove both halves.
function homePage(): string {
  return `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>outer data fixture</title></head>
<body>
<h1>outer data fixture</h1>
<p>This hosted page is real app content for the after-live crawl.</p>
<a href="/about">About this fixture</a>
<a href="https://cross-origin.invalid/away">Elsewhere</a>
</body>
</html>
`;
}

function aboutPage(): string {
  return `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>About the fixture</title></head>
<body>
<h1>About this fixture</h1>
<p>The crawl followed the same-origin link and found this page.</p>
</body>
</html>
`;
}

function html(body: string): Response {
  return new Response(body, {
    headers: { "content-type": "text/html; charset=utf-8" },
  });
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const counted = await hit(env, url.pathname);
    if (counted) return counted;
    if (url.pathname === "/headers") {
      return Response.json({
        method: request.method,
        path: url.pathname,
        headers: Object.fromEntries(request.headers),
        cookie: request.headers.get("cookie"),
      });
    }
    // The app-path contract's positive D1 read. Only that probe calls this
    // route, so the other lanes' default pages and crawls are unchanged.
    if (url.pathname === "/d1") {
      const row = await env.DB.prepare(
        "SELECT note FROM data_probe WHERE id = 1",
      ).first<{ note: string }>();
      return Response.json(
        { note: row?.note ?? "missing" },
        { headers: { "cache-control": "no-store" } },
      );
    }
    if (url.pathname === "/ws") {
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
        return new Response("websocket required\n", { status: 400 });
      }
      // The Workers runtime adds WebSocketPair; the DOM lib lacks it, so the
      // optional field is declared on a named global view and checked below.
      const workersGlobal = globalThis as typeof globalThis & {
        WebSocketPair?: new () => Pair;
      };
      if (!workersGlobal.WebSocketPair) {
        return new Response("websocket unsupported\n", { status: 501 });
      }
      const WebSocketPair = workersGlobal.WebSocketPair;
      const pair = new WebSocketPair();
      const client = pair[0];
      const server = pair[1];
      server.accept();
      server.addEventListener("message", (event) => {
        server.send(`echo:${String(event.data)}`);
      });
      return new Response(null, {
        status: 101,
        webSocket: client,
      } as unknown as ResponseInit);
    }
    if (url.pathname === "/about") {
      return html(aboutPage());
    }
    return html(homePage());
  },
};

// Tenant-hit counter for the edge contract: record every fetch in D1,
// except the `/__hits` read itself, so a test can prove a request never
// reached this worker by comparing snapshots around it. Defined after the
// default export so its bytes stay behind the publish-gate marker line:
// Noite's gate manifest caps each file excerpt at 4 KiB, and the marker
// the gate must see sits at the end of `fetch` above.
async function hit(env: Env, path: string): Promise<Response | undefined> {
  if (path === "/__hits") {
    const row = await env.DB.prepare(
      "SELECT COUNT(*) AS n FROM hit",
    ).first<{ n: number }>();
    return Response.json({ n: row?.n ?? 0 });
  }
  await env.DB.prepare("INSERT INTO hit DEFAULT VALUES").run();
}
