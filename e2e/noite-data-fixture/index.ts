// Minimal hosted data fixture: the bindings in cloudflare.config.ts are what
// Outer's data adapter lists (D1 `demo`, R2 `uploads`, DO class `Counter`);
// the Worker itself only proves the deploy serves.
import type { Env } from "./cloudflare.config.ts";

export class Counter {
  async fetch(request: Request): Promise<Response> {
    return Response.json({ path: new URL(request.url).pathname });
  }
}

export default {
  async fetch(): Promise<Response> {
    return new Response("outer data fixture\n");
  },
};
