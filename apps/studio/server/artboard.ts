/**
 * One hostname per artboard frame, from a small fixed pool. Artboard
 * iframes load from `sNN--artboard.<base>/frame.html` (localhost with the
 * preview server's port locally, `ARTBOARD_APEX` — default `outer.now` —
 * in production) so a spinning frame gets its own process instead of
 * wedging every frame that shares the editor's renderer. The editor page's
 * `frame-src` lists exactly this pool, so a frame that navigates itself
 * anywhere else is refused by the embedder's policy; the iframes' `csp`
 * attribute carries the frame policy through a navigation the response
 * headers cannot follow (about:blank inherits no headers).
 *
 * The same split is enforced server-side (middleware/01.artboard-host.ts
 * and routes/frame.html.ts): the frame page and its static script answer
 * on pool hostnames only, every other artboard-class name 404s on all
 * routes, and the editor never answers on any of them. In production
 * Outer's edge must do the same split: route `*--artboard.<apex>` here
 * with the artboard Host header intact, serve nothing else on those hosts,
 * never serve the editor there, and reserve the `--artboard` infix so no
 * tenant app can claim a name in the class.
 */

// The leaf module, not the stage barrel: the barrel pulls the canvas
// export path, which the server build never touches.
import { FRAME_POLICY_DIRECTIVES, parseArtboardHost, poolOrigins } from "areia/stage/artboard-host";

/** Bases a frame hostname may live under: plain localhost, or the apex. */
export const artboardBases = (): string[] => {
  const apex = process.env["ARTBOARD_APEX"] ?? "outer.now";

  return ["localhost", apex.toLowerCase()];
};

export { isArtboardClass } from "areia/stage/artboard-host";

/**
 * Strict match: a pool hostname (`sNN--artboard.<base>`), lowercase, one
 * label. Ports, trailing dots, uppercase and nested labels are refused,
 * and so is any non-pool name that merely contains the infix.
 */
export const isArtboardHost = (host: string): boolean =>
  parseArtboardHost(host, artboardBases()) !== null;

/**
 * The editor origin allowed to embed the frame. Development derives it
 * from the frame's own Host header (same server, same port, plain
 * hostname); production serves the editor from OUTER_EDITOR_ORIGIN and
 * frames from the artboard apex. A production build without the setting
 * fails closed with a clear error instead of guessing an origin.
 */
export const editorOrigin = (host: string): string => {
  const [rawHostname, port] = host.split(":");
  const hostname = (rawHostname ?? "").toLowerCase();

  if (hostname === "localhost" || hostname.endsWith(".localhost")) {
    return `http://localhost:${port ?? "80"}`;
  }

  const configured = process.env["OUTER_EDITOR_ORIGIN"];

  if (!configured) {
    throw new Error(
      "OUTER_EDITOR_ORIGIN is not set: refusing to guess the editor origin " +
        "outside localhost. Set it to the editor's origin.",
    );
  }

  return configured;
};

/** Real headers for the frame page: the frame policy, as headers. */
export const frameHeaders = (host: string): Headers => {
  const origin = editorOrigin(host);

  const policy = [...FRAME_POLICY_DIRECTIVES, `frame-ancestors ${origin}`].join("; ");

  return new Headers({
    "cache-control": "public, max-age=3600",
    "content-security-policy": policy,
    "content-type": "text/html; charset=utf-8",
    "origin-agent-cluster": "?1",
    "referrer-policy": "no-referrer",
    "x-content-type-options": "nosniff",
  });
};

/**
 * The editor page's policy: its frames may come only from the pool, and
 * nothing may frame the editor. Only these two directives, so the app's
 * own scripts, styles and images are untouched.
 */
export const editorPolicy = (host: string): string => {
  const [rawHostname, port] = host.split(":");
  const hostname = (rawHostname ?? "").toLowerCase();

  const origins =
    hostname === "localhost" || hostname.endsWith(".localhost")
      ? poolOrigins({ base: "localhost", port: port ?? "80", scheme: "http" })
      : poolOrigins({
          base: (process.env["ARTBOARD_APEX"] ?? "outer.now").toLowerCase(),
          scheme: "https",
        });

  return [`frame-src ${origins.join(" ")}`, "frame-ancestors 'none'"].join("; ");
};
