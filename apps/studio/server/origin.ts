import type { StudioEnv } from "./auth.ts";

/**
 * The one origin Studio answers as. Runtime variable `STUDIO_ORIGIN`
 * (production `https://studio.outer.now`): redirect URIs, the client
 * document, the resource, the protected-resource metadata, every
 * same-origin check and the `__Host-`/Secure cookies all use it and
 * nothing else. `request.url`, Host and `X-Forwarded-*` never decide
 * origin — Cello runs without trusted forwarding, so `request.url` says
 * http:// in production.
 *
 * Unset, only a request to localhost (with any subdomain), 127.0.0.1 or
 * [::1] uses its own origin; any other host has no origin to answer as
 * and fails closed with a 500 and a clear log line. Host still splits
 * the editor from the artboard pool hostnames: that is routing, not
 * origin.
 */

const localHost = (host: string): boolean =>
  host === "localhost" || host === "127.0.0.1" || host === "[::1]" || host.endsWith(".localhost");

/** This request's origin, or null when no origin can be determined. */
export const studioOrigin = (env: StudioEnv, req: Request): string | null => {
  const raw = env.STUDIO_ORIGIN?.trim().replace(/\/+$/u, "") ?? "";

  if (raw !== "") {
    // A set value must be an absolute URL that is its own origin, https
    // unless loopback; anything else fails closed exactly like unset.
    let parsed: URL;

    try {
      parsed = new URL(raw);
    } catch {
      console.error(`[studio] STUDIO_ORIGIN is not a URL: ${raw}; refusing.`);

      return null;
    }

    if (parsed.origin !== raw || (parsed.protocol !== "https:" && !localHost(parsed.hostname))) {
      console.error(`[studio] STUDIO_ORIGIN must be its own https origin: ${raw}; refusing.`);

      return null;
    }

    return parsed.origin;
  }

  const url = new URL(req.url);

  if (localHost(url.hostname)) {
    return url.origin;
  }

  return null;
};

/** Fail closed with a 500 and a clear log line: no origin, no answer. */
export const unconfigured = (req: Request): Response => {
  console.error(
    `[studio] STUDIO_ORIGIN is not set and ${new URL(req.url).host} is not local; refusing.`,
  );

  return Response.json({ error: "Studio is not configured." }, { status: 500 });
};
