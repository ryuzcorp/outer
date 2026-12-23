import { DurableStore, keyStoreOf, peekAuth, peekStudioToken, studioToken } from "./durable.ts";
import type { DurableStorage, KeyStore } from "./durable.ts";
import { LivePool } from "./pool.ts";

/**
 * Production wiring for the live routes: one pool per storage, so the room
 * hooks, the room actions and the MCP route share one document per project.
 * The proof harness builds its own pool on FileStore instead.
 */

const pools = new WeakMap<DurableStorage, LivePool>();

/** One pool per storage: the room, its actions and MCP stay on one document. */
export const poolFor = (
  storage: DurableStorage,
  budget?: (name: string, tokens: number) => boolean,
): LivePool => {
  const ready = pools.get(storage);

  if (ready !== undefined) {
    return ready;
  }

  const keys: KeyStore = keyStoreOf(storage);
  const fresh = new LivePool((name) => new DurableStore(keys, name), budget);
  pools.set(storage, fresh);

  return fresh;
};

/** The project's bearer token, from beside its document. */
export const tokenFor = (storage: DurableStorage): Promise<string> =>
  studioToken(keyStoreOf(storage));

/**
 * The project's bearer token without minting: null when the project was
 * never provisioned. Authenticating paths use this, so a stranger naming
 * an unknown project creates no token and no room state.
 */
export const peekFor = (storage: DurableStorage): Promise<string | null> =>
  peekStudioToken(keyStoreOf(storage));

/**
 * The project's token and its generation in one read: the socket auth
 * path marks the connection from this single pair, so a rotation between
 * two reads cannot strand it on a mixed generation.
 */
export const peekAuthFor = (
  storage: DurableStorage,
): Promise<{ gen: number; token: string } | null> => peekAuth(keyStoreOf(storage));
