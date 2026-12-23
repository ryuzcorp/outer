/**
 * Who may call Studio's MCP endpoint: a bearer token Outer issued for
 * this Studio's `/mcp` resource, proved against Outer's `/oauth/account`.
 * A good answer is remembered for at most 60 seconds (keyed by the
 * token's SHA-256, bounded, never past the token's own expiry); a bad
 * one is never remembered, and concurrent checks of one token share one
 * request. Outer unreachable or 5xx is 503, never a sign-out.
 */
import { OuterFetchError, fetchAccount } from "./oauth-client.ts";

/** The account a verified MCP token belongs to. */
export interface McpCaller {
  readonly accountId: string;
  readonly displayName: string | null;
  readonly expiresAt: number;
}

interface Cached {
  readonly at: number;
  readonly caller: McpCaller;
}

const CACHE_TTL_MS = 60_000;
const CACHE_MAX = 1000;

const cache = new Map<string, Cached>();
const inflight = new Map<string, Promise<McpCaller | null>>();

const sha256hex = async (value: string): Promise<string> => {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));

  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
};

const hashToken = (token: string): Promise<string> => sha256hex(`token:${token}`);

/**
 * The client address a bad-token budget counts: the edge header first,
 * then the proxy chain. No socket address reaches a worker; the edge
 * always sets the header in production, so only headerless local
 * callers share the fallback bucket.
 */
export const clientAddress = (req: Request): string => {
  const connecting = req.headers.get("cf-connecting-ip")?.split(",")[0]?.trim();

  if (connecting !== undefined && connecting !== "") {
    return connecting;
  }

  const forwarded = req.headers.get("x-forwarded-for")?.split(",")[0]?.trim();

  if (forwarded !== undefined && forwarded !== "") {
    return forwarded;
  }

  return "direct";
};

/** Hash an address before it becomes storage: buckets, never identities. */
export const hashAddress = (address: string): Promise<string> => sha256hex(`address:${address}`);

/** Forget every cached answer: tests only. */
export const clearTokenCache = (): void => {
  cache.clear();
  inflight.clear();
};

const remember = (key: string, caller: McpCaller, now: number): void => {
  if (cache.size >= CACHE_MAX) {
    const oldest = cache.keys().next();

    if (!oldest.done) {
      cache.delete(oldest.value);
    }
  }

  cache.set(key, { at: now, caller });
};

/**
 * Prove a bearer token against Outer. Null when it is missing, revoked
 * or for another resource; throws when Outer is unreachable or 5xx.
 */
export const verifyStudioToken = async (
  outer: string,
  token: string,
  now: number = Date.now(),
): Promise<McpCaller | null> => {
  const key = await hashToken(token);
  const known = cache.get(key);

  if (known !== undefined && now < Math.min(known.at + CACHE_TTL_MS, known.caller.expiresAt)) {
    return known.caller;
  }

  cache.delete(key);

  const pending = inflight.get(key);

  if (pending !== undefined) {
    return pending;
  }

  const check = (async (): Promise<McpCaller | null> => {
    let account;

    try {
      account = await fetchAccount(outer, token);
    } catch (error) {
      if (error instanceof OuterFetchError) {
        throw error;
      }

      throw new OuterFetchError("Outer is not reachable right now.");
    }

    if (account === null) {
      return null;
    }

    const caller: McpCaller = {
      accountId: account.accountId,
      displayName: account.displayName,
      expiresAt: account.expiresAt,
    };

    remember(key, caller, Date.now());

    return caller;
  })();

  inflight.set(key, check);

  try {
    return await check;
  } finally {
    inflight.delete(key);
  }
};

/** The 401 challenge naming this endpoint's protected resource. */
export const mcpChallenge = (origin: string): string =>
  `Bearer resource_metadata="${origin}/.well-known/oauth-protected-resource/mcp"`;

/** The protected-resource document both well-known paths answer. */
export interface ProtectedResourceDocument {
  readonly authorization_servers: readonly string[];
  readonly bearer_methods_supported: readonly string[];
  readonly resource: string;
  readonly scopes_supported: readonly string[];
}

export const protectedResourceDocument = (
  origin: string,
  outer: string,
): ProtectedResourceDocument => ({
  authorization_servers: [outer],
  bearer_methods_supported: ["header"],
  resource: `${origin}/mcp`,
  scopes_supported: ["studio"],
});

/** The room id rate windows live under: no project row ever has this id. */
export const MCP_LIMITS_ROOM = "-mcp-limits-";
