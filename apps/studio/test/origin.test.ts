/**
 * One configured origin: STUDIO_ORIGIN decides everything, request URLs,
 * Host and forwarding headers decide nothing. Unset, only localhost
 * answers as itself; anything else fails closed.
 */
import { expect, test } from "vite-plus/test";

import { editorOrigin } from "../server/artboard.ts";
import { startSignIn } from "../server/signin.ts";
import { studioOrigin, unconfigured } from "../server/origin.ts";

const req = (url: string, headers: Record<string, string> = {}): Request =>
  new Request(url, { headers });

test("STUDIO_ORIGIN wins over the request, Host and forwarding headers", () => {
  const env = { STUDIO_ORIGIN: "https://studio.outer.now/" };

  const origin = studioOrigin(env, req("http://localhost:8787/auth/sign-in"));

  expect(origin).toBe("https://studio.outer.now");

  // A spoofed Host and proto change nothing: the configured origin stands.
  const spoofed = studioOrigin(
    env,
    req("http://localhost:8787/", {
      "x-forwarded-host": "evil.example",
      "x-forwarded-proto": "https",
    }),
  );

  expect(spoofed).toBe("https://studio.outer.now");
});

const from = (value: string): string | null =>
  studioOrigin({ STUDIO_ORIGIN: value }, req("http://localhost:8787/"));

test("a set STUDIO_ORIGIN must be its own https origin", () => {
  expect(from("https://studio.outer.now")).toBe("https://studio.outer.now");
  expect(from("https://studio.outer.now/")).toBe("https://studio.outer.now");
  expect(from("http://localhost:3000")).toBe("http://localhost:3000");

  for (const bad of [
    "notaurl",
    "studio.outer.now",
    "//studio.outer.now/x",
    "https://studio.outer.now/app",
    "https://studio.outer.now:443",
    "http://studio.outer.now",
    "http://192.168.0.9:3000",
  ]) {
    expect(from(bad)).toBeNull();
  }
});

test("unset, only loopback answers as itself", () => {
  expect(studioOrigin({}, req("http://localhost:8787/"))).toBe("http://localhost:8787");
  expect(studioOrigin({}, req("http://127.0.0.1:8787/"))).toBe("http://127.0.0.1:8787");
  expect(studioOrigin({}, req("http://[::1]:8787/"))).toBe("http://[::1]:8787");
  expect(studioOrigin({}, req("http://editor.localhost:8787/"))).toBe(
    "http://editor.localhost:8787",
  );

  // An evil host, a spoofed Host header and plain http all fail closed.
  expect(studioOrigin({}, req("http://evil.example/"))).toBe(null);
  expect(
    studioOrigin({}, req("http://evil.example/", { "x-forwarded-host": "studio.outer.now" })),
  ).toBe(null);
  expect(studioOrigin({}, req("http://studio.outer.now/"))).toBe(null);
});

test("an undetermined origin answers 500 with a clear log line", async () => {
  const errors: string[] = [];
  const logged = console.error;

  console.error = (message?: string) => {
    errors.push(`${message ?? ""}`);
  };

  try {
    const answer = unconfigured(req("http://evil.example/"));

    expect(answer.status).toBe(500);
    expect(await answer.json()).toEqual({ error: "Studio is not configured." });
    expect(errors).toEqual([
      "[studio] STUDIO_ORIGIN is not set and evil.example is not local; refusing.",
    ]);
  } finally {
    console.error = logged;
  }
});

test("sign-in without an origin fails closed", async () => {
  const answer = await startSignIn(req("http://evil.example/auth/sign-in?next=/"), {});

  expect(answer.status).toBe(500);
  expect(await answer.json()).toEqual({ error: "Studio is not configured." });
});

test("sign-in from plain http serves the configured https origin", async () => {
  const answer = await startSignIn(req("http://localhost:8787/auth/sign-in?next=/"), {
    OUTER_URL: "https://outer.now",
    STUDIO_ACCOUNTS: "*",
    STUDIO_ORIGIN: "https://studio.outer.now",
  });

  expect(answer.status).toBe(302);

  const location = new URL(answer.headers.get("location") ?? "");

  expect(location.origin).toBe("https://outer.now");
  expect(location.searchParams.get("redirect_uri")).toBe("https://studio.outer.now/auth/callback");
  expect(location.searchParams.get("resource")).toBe("https://studio.outer.now/mcp");

  const set = answer.headers.getSetCookie().join("\n");

  expect(set).toMatch(/__Host-studio_login=/u);
  expect(set).toMatch(/Secure/u);
});

test("only STUDIO_ORIGIN may embed a production artboard", () => {
  const host = "s01--artboard.outer.now";
  const request = req(`http://${host}/frame.html`, { "x-forwarded-host": "evil.example" });

  expect(editorOrigin({ STUDIO_ORIGIN: "https://studio.outer.now" }, request, host)).toBe(
    "https://studio.outer.now",
  );
  expect(editorOrigin({}, request, host)).toBeNull();

  const local = "s01--artboard.localhost:5250";
  expect(editorOrigin({}, req(`http://${local}/frame.html`), local)).toBe("http://localhost:5250");
});
