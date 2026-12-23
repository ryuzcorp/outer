/**
 * Who may use Studio: the Outer token in the browser's cookie, proved
 * against Outer's `/oauth/account`. A good answer is remembered for at
 * most 60 seconds (keyed by the token's SHA-256, bounded, never past the
 * token's own expiry); a bad one is never remembered, and concurrent
 * checks of one token share one request. Outer unreachable, 429 or 5xx
 * throws; a 401 is null, which signs the browser out.
 */
import { OuterFetchError, fetchAccount } from "./oauth-client.ts";

/** The account a verified Studio token belongs to. */
export interface StudioCaller {
  readonly accountId: string;
  readonly displayName: string | null;
  readonly expiresAt: number;
}

interface Cached {
  readonly at: number;
  readonly caller: StudioCaller;
}

const CACHE_TTL_MS = 60_000;
const CACHE_MAX = 1000;

const cache = new Map<string, Cached>();
const inflight = new Map<string, Promise<StudioCaller | null>>();

const sha256hex = async (value: string): Promise<string> => {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));

  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
};

const hashToken = (token: string): Promise<string> => sha256hex(`token:${token}`);

/** Forget every cached answer: tests only. */
export const clearTokenCache = (): void => {
  cache.clear();
  inflight.clear();
};

const remember = (key: string, caller: StudioCaller, now: number): void => {
  if (cache.size >= CACHE_MAX) {
    const oldest = cache.keys().next();

    if (!oldest.done) {
      cache.delete(oldest.value);
    }
  }

  cache.set(key, { at: now, caller });
};

/**
 * Prove a token against Outer. Null when it is missing, revoked or for
 * another resource; throws when Outer is unreachable or 5xx.
 */
export const verifyStudioToken = async (
  outer: string,
  token: string,
  now: number = Date.now(),
): Promise<StudioCaller | null> => {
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

  const check = (async (): Promise<StudioCaller | null> => {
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

    const caller: StudioCaller = {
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
