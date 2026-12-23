// The SWR cache behind instant revisits: a hit renders cached at once
// while the fresh response revalidates, writes land only on a DataKey
// match (late responses are dropped), mutations invalidate their keys,
// and memory stays bounded by LRU eviction.
import { describe, expect, test } from "vite-plus/test";

import { sameKey, type DataKey } from "./state.ts";
import { createSwrCache } from "./swr.ts";

const METRICS = "/api/console/apps/shop/metrics?hours=24";

function key(over: Partial<DataKey> = {}): DataKey {
  return { slug: "shop", view: "overview", range: 24, epoch: 7, ...over };
}

describe("swr cache", () => {
  test("misses before the first set, hits after", () => {
    const cache = createSwrCache();
    expect(cache.get<string>(METRICS)).toBeNull();
    cache.set(METRICS, "cached");
    expect(cache.get<string>(METRICS)).toBe("cached");
    expect(cache.size()).toBe(1);
  });

  test("hit renders cached at once, fresh replaces it", async () => {
    const cache = createSwrCache();
    cache.set(METRICS, "cached");
    let resolve!: (value: string) => void;
    const fetch = new Promise<string>((done) => {
      resolve = done;
    });
    // The shell's loud load: render the hit now, revalidate underneath.
    const shown: string[] = [];
    const hit = cache.get<string>(METRICS);
    if (hit !== null) {
      shown.push(hit);
    }
    const fresh = fetch.then((value) => {
      cache.set(METRICS, value);
      shown.push(value);
      return value;
    });
    resolve("fresh");
    await fresh;
    expect(shown).toEqual(["cached", "fresh"]);
    expect(cache.get<string>(METRICS)).toBe("fresh");
  });

  test("writes land only on a key match, late responses are dropped", () => {
    const cache = createSwrCache();
    const live = key({ view: "metrics", epoch: 9 });
    const late = key({ view: "metrics", epoch: 8 });
    // Mirrors the shell's land(): the DataKey gate runs before the panel
    // write and the cache write-through.
    const land = (response: DataKey, value: string): void => {
      if (!sameKey(live, response)) {
        return;
      }
      cache.set(METRICS, value);
    };
    land(late, "stale");
    expect(cache.get<string>(METRICS)).toBeNull();
    land(live, "fresh");
    expect(cache.get<string>(METRICS)).toBe("fresh");
  });

  test("mutation invalidation drops only the app's keys", () => {
    const cache = createSwrCache();
    cache.set("/api/console/apps/shop/secrets", ["a"]);
    cache.set("/api/console/apps/shop/domains", {});
    cache.set("/api/console/apps/other/secrets", ["b"]);
    cache.invalidate("/api/console/apps/shop/secrets");
    expect(cache.get("/api/console/apps/shop/secrets")).toBeNull();
    expect(cache.get("/api/console/apps/shop/domains")).not.toBeNull();
    cache.invalidatePrefix("/api/console/apps/shop");
    expect(cache.get("/api/console/apps/shop/domains")).toBeNull();
    expect(cache.get("/api/console/apps/other/secrets")).toEqual(["b"]);
  });

  test("evicts the least recently used entry past the limit", () => {
    const cache = createSwrCache(3);
    cache.set("a", 1);
    cache.set("b", 2);
    cache.set("c", 3);
    // Reading `a` refreshes it, so `b` is now the oldest.
    expect(cache.get("a")).toBe(1);
    cache.set("d", 4);
    expect(cache.get("b")).toBeNull();
    expect(cache.get("a")).toBe(1);
    expect(cache.get("c")).toBe(3);
    expect(cache.get("d")).toBe(4);
    expect(cache.size()).toBe(3);
  });

  test("clear empties the cache", () => {
    const cache = createSwrCache();
    cache.set("a", 1);
    cache.set("b", 2);
    cache.clear();
    expect(cache.get("a")).toBeNull();
    expect(cache.size()).toBe(0);
  });
});
