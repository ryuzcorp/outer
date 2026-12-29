import { defineMiddleware } from "void";

import { editorPolicy, isArtboardClass, isArtboardHost } from "../server/artboard.ts";

/**
 * Host split between the editor and its artboard frames. On a pool
 * hostname only the frame page and its static script may answer (with
 * framing and sniffing headers); any other artboard-class name 404s on
 * every route, so a squatted or malformed artboard name gets no frame and
 * no editor. The editor never answers on any of them: without the split a
 * frame and the editor could share an origin, and per-hostname processes
 * would collapse back into one.
 *
 * Every other response carries the editor policy — its frames come only
 * from the pool, and nothing may frame the editor — plus nosniff and an
 * empty referrer. The policy names only frame-src and frame-ancestors, so
 * the app's own scripts, styles and images are untouched.
 */
export default defineMiddleware(async (c, next) => {
  const host = c.req.header("host") ?? "";
  const { pathname } = new URL(c.req.url);

  if (isArtboardHost(host)) {
    if (pathname === "/frame.html" || pathname === "/areia-frame.min.js") {
      // Hono sets these headers on the downstream response, so they are
      // written after the inner app runs, not returned through next().
      // eslint-disable-next-line node/callback-return -- the headers below must run after next(), so the callback value is intentionally not returned.
      await next();
      c.header("referrer-policy", "no-referrer");
      c.header("x-content-type-options", "nosniff");

      return;
    }

    return c.text("Not here.", 404);
  }

  if (isArtboardClass(host)) {
    return c.text("Not here.", 404);
  }

  if (pathname === "/frame.html") {
    return c.text("Not here.", 404);
  }

  // Hono sets these headers on the downstream response, so they are
  // written after the inner app runs, not returned through next().
  // eslint-disable-next-line node/callback-return -- the headers below must run after next(), so the callback value is intentionally not returned.
  await next();

  // A route that names its own policy (media bytes, served hostile) keeps
  // it: the editor policy below would unsandbox them.
  if (c.res.headers.get("content-security-policy") === null) {
    c.header("content-security-policy", editorPolicy(host));
  }

  c.header("referrer-policy", "no-referrer");
  c.header("x-content-type-options", "nosniff");
});
