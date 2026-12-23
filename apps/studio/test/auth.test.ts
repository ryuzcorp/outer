import { expect, test } from "vite-plus/test";

import { safeNext } from "../server/auth.ts";
import { isProjectId, newProjectId, presenceName, validProjectName } from "../server/accounts.ts";

test("next accepts only a path on this origin, never back into auth", () => {
  expect(safeNext("/p/abc")).toBe("/p/abc");
  expect(safeNext("/p/abc?x=1#frag")).toBe("/p/abc?x=1#frag");
  expect(safeNext("/")).toBe("/");
  expect(safeNext(null)).toBe("/");
  expect(safeNext("")).toBe("/");
  expect(safeNext("https://evil.test/")).toBe("/");
  expect(safeNext("//evil.test/p")).toBe("/");
  expect(safeNext("/\\evil.test")).toBe("/");
  expect(safeNext("\\evil")).toBe("/");
  expect(safeNext("/p/../auth/callback")).toBe("/");

  // The sign-in and callback pages are never a destination: sending a
  // landing there would bounce between Studio and Outer forever.
  expect(safeNext("/auth/sign-in")).toBe("/");
  expect(safeNext("/auth/sign-in?next=/p/abc")).toBe("/");
  expect(safeNext("/auth/callback?code=x")).toBe("/");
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
    "-agent-limits-",
    "-mcp-limits-",
    "live:agent:a:1",
    "ghost-room",
    "nope-nope-nope-00",
  ]) {
    expect(isProjectId(bad)).toBe(false);
  }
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

test("a nameless account still gets a stable presence name", () => {
  expect(presenceName("acct-abcdef", null)).toBe("studio-cdef");
  expect(presenceName("acct-abcdef", "")).toBe("studio-cdef");
  expect(presenceName("acct-abcdef", "Ada")).toBe("Ada");
});
