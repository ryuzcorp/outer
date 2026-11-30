// Per-tab stale-while-revalidate cache for console reads.
//
// The shell primes its panels from here on every loud navigation: a cached
// value renders at once (no skeleton) while the fresh response revalidates
// underneath. Responses still land through the `DataKey` gate in
// `state.ts`, so a late response can never repaint the wrong view — the
// cache only ever holds the last good response per request URL.
//
// Bounded (LRU, 100 entries) and never shared across sign-out: the shell
// clears it on sign-out and drops an app's prefix on rename/delete.
export interface SwrCache {
  get<T>(key: string): T | null;
  set<T>(key: string, value: T): void;
  invalidate(key: string): void;
  invalidatePrefix(prefix: string): void;
  clear(): void;
  size(): number;
}

export function createSwrCache(limit = 100): SwrCache {
  const entries = new Map<string, unknown>();

  function evict(): void {
    while (entries.size > limit) {
      const oldest = entries.keys().next();
      if (oldest.done) {
        return;
      }
      entries.delete(oldest.value);
    }
  }

  return {
    get<T>(key: string): T | null {
      if (!entries.has(key)) {
        return null;
      }
      const value = entries.get(key) as T;
      // Refresh recency: a value just shown stays cached.
      entries.delete(key);
      entries.set(key, value);
      return value;
    },
    set<T>(key: string, value: T): void {
      entries.delete(key);
      entries.set(key, value);
      evict();
    },
    invalidate(key: string): void {
      entries.delete(key);
    },
    invalidatePrefix(prefix: string): void {
      for (const key of [...entries.keys()]) {
        if (key.startsWith(prefix)) {
          entries.delete(key);
        }
      }
    },
    clear(): void {
      entries.clear();
    },
    size(): number {
      return entries.size;
    },
  };
}

/** The console tab's cache. Module state: one per tab, gone on unload. */
export const swr: SwrCache = createSwrCache(100);
