import { expect, test } from "vite-plus/test";

import { accountAllowed, safeNext } from "../server/auth.ts";
import {
  authorizeSession,
  isProjectId,
  mintSession,
  newProjectId,
  validProjectName,
} from "../server/accounts.ts";
import { fakeStore } from "./fake-store.ts";

test("next accepts only a path on this origin", () => {
  expect(safeNext("/p/abc")).toBe("/p/abc");
  expect(safeNext("/p/abc?x=1#frag")).toBe("/p/abc?x=1#frag");
  expect(safeNext("/")).toBe("/");
  expect(safeNext(null)).toBe("/");
  expect(safeNext("")).toBe("/");
  expect(safeNext("https://evil.test/")).toBe("/");
  expect(safeNext("//evil.test/p")).toBe("/");
  expect(safeNext("/\\evil.test")).toBe("/");
  expect(safeNext("\\evil")).toBe("/");
  expect(safeNext("/p/../auth/callback")).toBe("/auth/callback");
});

test("only generated ids name a room", () => {
  expect(isProjectId(newProjectId())).toBe(true);
  expect(isProjectId("0123456789abcdef")).toBe(true);

  for (const bad of [
    "",
    "short",
    "0123456789abcde",
    "0123456789abcdefg",
    "UPPERCASE00000000",
    "-mcp-limits-",
    "live:mcp:a:1",
    "ghost-room",
    "nope-nope-nope-00",
  ]) {
    expect(isProjectId(bad)).toBe(false);
  }
});

test("nobody is allowed until STUDIO_ACCOUNTS names them", () => {
  expect(accountAllowed({}, "anyone")).toBe(false);
  expect(accountAllowed({ STUDIO_ACCOUNTS: "" }, "anyone")).toBe(false);
  expect(accountAllowed({ STUDIO_ACCOUNTS: "a1, a2" }, "a1")).toBe(true);
  expect(accountAllowed({ STUDIO_ACCOUNTS: "a1, a2" }, "a2")).toBe(true);
  expect(accountAllowed({ STUDIO_ACCOUNTS: "a1, a2" }, "a3")).toBe(false);
  expect(accountAllowed({ STUDIO_ACCOUNTS: "*" }, "whoever")).toBe(true);
});

test("project ids are random and names are bounded free text", () => {
  const seen = new Set([newProjectId(), newProjectId(), newProjectId()]);

  expect(seen.size).toBe(3);

  for (const id of seen) {
    expect(id).toMatch(/^[a-z0-9]{16}$/u);
  }

  expect(validProjectName("hello")).toBe(true);
  expect(validProjectName("a".repeat(80))).toBe(true);
  expect(validProjectName("")).toBe(false);
  expect(validProjectName("a".repeat(81))).toBe(false);
});

test("sessions authorize, expire, and follow the allowlist", async () => {
  const store = fakeStore();
  const env = { STUDIO_ACCOUNTS: "acct-1" };
  const id = await mintSession(store, "acct-1", "Ada", 1000);

  const authed = await authorizeSession(store, env, id, 2000);

  expect(authed?.accountId).toBe("acct-1");
  expect(authed?.displayName).toBe("Ada");

  expect(await authorizeSession(store, { STUDIO_ACCOUNTS: "acct-2" }, id, 2000)).toBe(null);

  const gone = await authorizeSession(store, env, id, 1000 + 30 * 86_400_000);

  expect(gone).toBe(null);
  expect(store.sessions.size).toBe(0);
});

test("a nameless account still gets a stable presence name", async () => {
  const store = fakeStore();
  const id = await mintSession(store, "acct-abcdef", null, 1000);
  const authed = await authorizeSession(store, { STUDIO_ACCOUNTS: "*" }, id, 2000);

  expect(authed?.displayName).toBe("studio-cdef");
});
