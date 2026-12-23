import { defineHandler } from "void";

import { editorOrigin, frameHeaders, isArtboardHost } from "../server/artboard.ts";
import type { StudioEnv } from "../server/auth.ts";
import { unconfigured } from "../server/origin.ts";

/**
 * One artboard frame, on its own hostname. Served only on artboard hosts;
 * anything else gets a 404 (see middleware/01.artboard-host.ts). The
 * Content-Security-Policy that used to ride in the iframe's srcdoc lives
 * here as real headers, plus frame-ancestors for the editor alone and
 * Origin-Agent-Cluster so the hostname gets its own process.
 */
export const GET = defineHandler((c) => {
  const host = c.req.header("host") ?? "";

  if (!isArtboardHost(host)) {
    return new Response("Not here.", { status: 404 });
  }

  // SAFETY: Void types the env as its own bindings object; the var read
  // from it is a plain string, checked where it is used.
  const origin = editorOrigin(c.env as StudioEnv, c.req.raw, host);

  if (origin === null) {
    return unconfigured(c.req.raw);
  }

  const headers = frameHeaders(origin);

  // The script runs after the body exists: it appends its stage on boot,
  // and in the head document.body is still null.
  return new Response(
    `<!doctype html><html><head><meta charset="utf-8"></head><body><script src="/areia-frame.min.js"></script></body></html>`,
    { headers },
  );
});
