/**
 * Artboard hostnames: one small fixed pool per deployment, never random.
 *
 * Every live frame loads from its own `sNN--artboard.<base>` hostname so a
 * spinning frame gets its own renderer process, and the editor page's
 * `frame-src` lists exactly this pool: a frame that navigates itself
 * anywhere else is refused by the embedder's policy, and a redirect from
 * an allowed host is checked the same way. Matching is strict — lowercase,
 * exact suffix, one label, pool members only — so ports, trailing dots,
 * uppercase and nested labels never pass, and a tenant name that merely
 * contains the infix is refused instead of served.
 */

/** The infix that marks the artboard class: `<slot>--artboard.<base>`. */
export const ARTBOARD_INFIX = "--artboard.";

/** Pool size: `s01` through `s32`. */
export const POOL_SIZE = 32;

/** `s01` .. `s32`, zero-padded. */
export const slotName = (slot: number): string => `s${String(slot).padStart(2, "0")}`;

/** Every pool slot, in order. */
export const poolSlots = (): string[] =>
  Array.from({ length: POOL_SIZE }, (_, index) => slotName(index + 1));

const SLOT_PATTERN = /^s(?<slot>\d{2})$/u;

/**
 * Strict match: `<slot>--artboard.<base>` for one of `bases`, lowercase,
 * one label, a pool slot. Anything else — uppercase, trailing dots, ports
 * beyond the strip, nested labels, non-pool names — is null. Ports never
 * reach the match: the Host header's port is stripped before comparing.
 */
export const parseArtboardHost = (
  host: string,
  bases: readonly string[],
): { base: string; slot: string } | null => {
  const raw = host.split(":")[0] ?? "";

  if (raw === "" || raw !== raw.toLowerCase() || raw.endsWith(".") || raw.includes("..")) {
    return null;
  }

  for (const base of bases) {
    const suffix = `${ARTBOARD_INFIX}${base.toLowerCase()}`;

    if (!raw.endsWith(suffix)) {
      continue;
    }

    const label = raw.slice(0, -suffix.length);

    if (label === "" || label.includes(".")) {
      continue;
    }

    const match = SLOT_PATTERN.exec(label);

    if (!match) {
      continue;
    }

    const slot = Number(match[1] ?? "0");

    if (slot >= 1 && slot <= POOL_SIZE) {
      return { base: base.toLowerCase(), slot: label };
    }
  }

  return null;
};

/**
 * The artboard class, loosely: any hostname that claims the infix, whether
 * or not it is a pool member. The server 404s everything on these — a
 * squatted or malformed artboard name gets no frame page and no editor.
 */
export const isArtboardClass = (host: string): boolean => {
  const raw = host.split(":")[0] ?? "";

  return raw.toLowerCase().includes(ARTBOARD_INFIX);
};

/**
 * The policy every frame document runs under: response headers on
 * frame.html and the iframes' `csp` attribute alike (the attribute
 * survives a self-navigation the headers cannot follow). Project assets
 * arrive as data: URLs in the load message, so no remote source is
 * allowed. No directive may name a remote source: Chrome lets a prefetch
 * through as soon as any one of them would allow its address.
 */
export const FRAME_POLICY_DIRECTIVES = [
  "default-src 'none'",
  "script-src 'self' 'unsafe-eval'",
  "style-src 'unsafe-inline'",
  "img-src data: blob:",
  "font-src data: blob:",
  "media-src data: blob:",
  "connect-src 'none'",
  "worker-src 'none'",
  "child-src 'none'",
  "frame-src 'none'",
  "object-src 'none'",
  "base-uri 'none'",
  "form-action 'none'",
];

/** The frame policy as one header/attribute value (no frame-ancestors: the
 * `csp` attribute ignores it and the header adds it per host). */
export const FRAME_POLICY = FRAME_POLICY_DIRECTIVES.join("; ");

/** Every pool origin for an embedder `frame-src` list. */
export const poolOrigins = (args: { base: string; port?: string; scheme: string }): string[] => {
  const host = (slot: string): string =>
    args.port === undefined
      ? `${slot}${ARTBOARD_INFIX}${args.base}`
      : `${slot}${ARTBOARD_INFIX}${args.base}:${args.port}`;

  return poolSlots().map((slot) => `${args.scheme}://${host(slot)}`);
};
