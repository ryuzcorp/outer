// Minimal hosted fixture for the live contract jobs: the bindings in
// cloudflare.config.ts are what Outer's data adapter lists (D1 `demo`, R2
// `uploads`, DO class `Counter`), the default route proves a deploy serves,
// `/headers` echoes the request Headers for edge-auth cookie/header probes,
// and `/ws` is a WebSocket echo for the upgrade/streaming probe.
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

export default {
  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/headers") {
      return Response.json({
        method: request.method,
        path: url.pathname,
        headers: Object.fromEntries(request.headers),
        cookie: request.headers.get("cookie"),
      });
    }
    if (url.pathname === "/ws") {
      if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
        return new Response("websocket required\n", { status: 400 });
      }
      const WebSocketPair = (globalThis as { WebSocketPair?: new () => Pair })
        .WebSocketPair;
      if (!WebSocketPair) {
        return new Response("websocket unsupported\n", { status: 501 });
      }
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
    return new Response("outer data fixture\n");
  },
};
