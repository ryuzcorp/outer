import { DurableStore, isBuried, keyStoreOf } from "./durable.ts";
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

  const fresh = new LivePool(
    (name) => new DurableStore(keys, name),
    budget,
    (name) => isBuried(keys, name),
  );

  pools.set(storage, fresh);

  return fresh;
};
