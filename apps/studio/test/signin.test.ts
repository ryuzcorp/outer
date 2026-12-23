/**
 * The browser sign-in against the fake Outer: authorize, approve, trade
 * with the PKCE check, prove the account, and land with our own session.
 * Every failure — wrong state or iss, open redirect, refused code,
 * disallowed account, unreachable Outer — signs nobody in.
 */
import { afterEach, beforeEach, expect, test } from "vite-plus/test";

import { authorizeSession } from "../server/accounts.ts";
import type { StudioEnv } from "../server/auth.ts";
import { readLogin } from "../server/auth.ts";
import type { ClientDocument } from "../server/oauth-client.ts";
import { clientDocument } from "../server/oauth-client.ts";
import { currentAccount, finishSignIn, signOut, startSignIn } from "../server/signin.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import { fakeStore } from "./fake-store.ts";
import type { FakeStore } from "./fake-store.ts";

const STUDIO = "https://studio.test";

let outer: FakeOuter;
let env: StudioEnv;

beforeEach(async () => {
  outer = await startFakeOuter();
  env = { OUTER_URL: outer.url, STUDIO_ACCOUNTS: "acct-test-1", STUDIO_ORIGIN: STUDIO };
});

afterEach(() => outer.close());

/** The cookies a response sets, as a browser would send them back. */
const cookiesOf = (response: Response): string =>
  response.headers
    .getSetCookie()
    .map((cookie) => cookie.split(";")[0])
    .join("; ");

const loginCookieValue = (setCookie: string): string => {
  const match = /(?:^|; )(?:__Host-)?studio_login=(?<value>[^;]*)/u.exec(setCookie);

  return match?.groups?.["value"] === undefined ? "" : decodeURIComponent(match.groups["value"]);
};

/** Run the whole trip: sign-in, approval, callback. Returns the callback's answer. */
const signIn = async (next = "/p/abc"): Promise<{ answer: Response; store: FakeStore }> => {
  const store = fakeStore();

  const start = await startSignIn(
    new Request(`${STUDIO}/auth/sign-in?next=${encodeURIComponent(next)}`),
    env,
  );

  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  const callback = new Request(approval.headers.get("location") ?? "", {
    headers: { cookie: cookiesOf(start) },
  });

  return { answer: await finishSignIn(callback, env, store), store };
};

test("signing in lands on next with our own session, forgetting Outer's token", async () => {
  const { answer, store } = await signIn("/p/abc");

  expect(answer.status).toBe(302);
  expect(answer.headers.get("location")).toBe("/p/abc");

  const set = answer.headers.getSetCookie().join("\n");
  expect(set).toMatch(/studio_session=/u);
  expect(set).toMatch(/studio_login=;/u);
  expect(store.sessions.size).toBe(1);

  // Outer saw one studio grant, and never hears from the session again:
  // the callback traded the code and asked who it belongs to, once each.
  expect(outer.tokenRequests.length).toBe(1);
  expect(outer.accountRequests.length).toBe(1);
  expect(outer.lastGrant()?.scope).toBe("studio");
  expect(outer.lastGrant()?.resource).toBe(`${STUDIO}/mcp`);

  const account = await currentAccount(
    new Request(`${STUDIO}/`, { headers: { cookie: cookiesOf(answer) } }),
    env,
    store,
    STUDIO,
  );

  expect(account?.accountId).toBe("acct-test-1");
  expect(account?.displayName).toBe("Test Person");
});

test.each(["state", "iss"] as const)(
  "a callback with the wrong %s signs nobody in",
  async (tampered) => {
    const store = fakeStore();
    const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
    const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });
    const back = new URL(approval.headers.get("location") ?? "");

    back.searchParams.set(tampered, tampered === "state" ? "forged" : "https://evil.test");

    const answer = await finishSignIn(
      new Request(back.href, { headers: { cookie: cookiesOf(start) } }),
      env,
      store,
    );

    expect(answer.status).toBe(200);
    expect(await answer.text()).toContain("did not work");
    expect(store.sessions.size).toBe(0);
  },
);

test("an open redirect in next lands on /", async () => {
  const { answer } = await signIn("https://evil.test/p");

  expect(answer.status).toBe(302);
  expect(answer.headers.get("location")).toBe("/");
});

test("a tampered verifier fails the PKCE check and signs nobody in", async () => {
  const store = fakeStore();
  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
  const raw = loginCookieValue(cookiesOf(start));
  // SAFETY: the login cookie was just written by startSignIn above, so it
  // parses; the test only replaces the verifier inside it.
  const parsed = JSON.parse(raw) as { verifier?: unknown };
  const forged = JSON.stringify({ ...parsed, verifier: "forged" });
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  const answer = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", {
      headers: { cookie: `__Host-studio_login=${encodeURIComponent(forged)}` },
    }),
    env,
    store,
  );

  expect(await answer.text()).toContain("did not work");
  expect(store.sessions.size).toBe(0);
});

test("a fixed session cookie never becomes the session", async () => {
  const store = fakeStore();
  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  const answer = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", {
      headers: {
        cookie: `${cookiesOf(start)}; __Host-studio_session=${encodeURIComponent(JSON.stringify("fixed"))}`,
      },
    }),
    env,
    store,
  );

  const session = answer.headers
    .getSetCookie()
    .find((cookie) => cookie.startsWith("__Host-studio_session="))
    ?.split(";")[0]
    ?.slice("__Host-studio_session=".length);

  expect(answer.status).toBe(302);
  expect(session).toBeDefined();
  expect(decodeURIComponent(session ?? "")).not.toContain("fixed");
});

test("an account the instance disallows sees Studio is not open yet", async () => {
  const store = fakeStore();
  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  const answer = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", { headers: { cookie: cookiesOf(start) } }),
    { ...env, STUDIO_ACCOUNTS: "someone-else" },
    store,
  );

  expect(answer.status).toBe(403);
  expect(await answer.text()).toContain("not open yet");
  expect(store.sessions.size).toBe(0);
});

test("an expired session authorizes nothing and is dropped", async () => {
  const { answer, store: signed } = await signIn();
  const [session] = [...signed.sessions.values()];

  expect(session).toBeDefined();

  const now = session === undefined ? 0 : session.createdAt + 31 * 86_400_000;

  // SAFETY: the session cookie was just written by finishSignIn above, so
  // it holds the JSON session id the expiry check below presents.
  const presented = JSON.parse(
    decodeURIComponent(
      /(?:^|; )(?:__Host-)?studio_session=(?<value>[^;]*)/u.exec(cookiesOf(answer))?.groups?.[
        "value"
      ] ?? "null",
    ),
  ) as string;

  expect(await authorizeSession(signed, env, presented, now)).toBe(null);
  expect(signed.sessions.size).toBe(0);
});

test("signing out deletes the session and clears the cookie", async () => {
  const { answer, store } = await signIn();
  const cookie = cookiesOf(answer);

  const left = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, { headers: { cookie, origin: STUDIO }, method: "POST" }),
    env,
    store,
  );

  expect(left.status).toBe(204);
  expect(store.sessions.size).toBe(0);

  expect(
    await currentAccount(new Request(`${STUDIO}/`, { headers: { cookie } }), env, store, STUDIO),
  ).toBe(null);
});

test("sign-out from another website is refused", async () => {
  const store = fakeStore();

  const answer = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, {
      headers: { origin: "https://evil.test" },
      method: "POST",
    }),
    env,
    store,
  );

  expect(answer.status).toBe(403);
});

test("the client document names Outer Studio with both redirect URIs", () => {
  const document: ClientDocument = clientDocument(STUDIO);

  expect(document.client_id).toBe(`${STUDIO}/oauth/client.json`);
  expect(document.client_name).toBe("Outer Studio");
  expect(document.redirect_uris).toContain(`${STUDIO}/auth/callback`);
  expect(document.redirect_uris).toContain(`${STUDIO}/outer/callback`);
});

test("a login cookie that does not parse completes nothing", async () => {
  const answer = await finishSignIn(
    new Request(`${STUDIO}/auth/callback?code=x&state=y`, {
      headers: { cookie: "__Host-studio_login=%%%" },
    }),
    env,
    fakeStore(),
  );

  expect(await answer.text()).toContain("did not work");
  expect(
    readLogin(STUDIO, new Request(STUDIO, { headers: { cookie: "__Host-studio_login=%%%" } })),
  ).toBe(null);
});
