/**
 * The browser sign-in against the fake Outer: authorize, approve, trade
 * with the PKCE check, prove the account, and land with Outer's token in
 * the cookie. Every failure — wrong state or iss, open redirect, refused
 * code, Outer trouble — signs nobody in and answers a page with a retry
 * link, never another automatic redirect.
 */
import { afterEach, beforeEach, expect, test } from "vite-plus/test";

import type { StudioEnv } from "../server/auth.ts";
import { loginCookie, readLogin } from "../server/auth.ts";
import type { ClientDocument } from "../server/oauth-client.ts";
import { clientDocument } from "../server/oauth-client.ts";
import { projectPageResponse } from "../server/projects.ts";
import { currentAccount, finishSignIn, signOut, startSignIn } from "../server/signin.ts";
import { clearTokenCache } from "../server/studio-token.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import { fakeStore } from "./fake-store.ts";

const STUDIO = "https://studio.test";

let outer: FakeOuter;
let env: StudioEnv;

beforeEach(async () => {
  clearTokenCache();
  outer = await startFakeOuter();
  env = { OUTER_URL: outer.url, STUDIO_ORIGIN: STUDIO };
});

afterEach(() => outer.close());

/** The cookies a response sets, as a browser would send them back. */
const cookiesOf = (response: Response): string =>
  response.headers
    .getSetCookie()
    .map((cookie) => cookie.split(";")[0])
    .join("; ");

const loginCookieValue = (setCookie: string): string => {
  const match = /(?:^|; )(?:__Host-)?studio_login_[^=]*=(?<value>[^;]*)/u.exec(setCookie);

  return match?.groups?.["value"] === undefined ? "" : decodeURIComponent(match.groups["value"]);
};

/** Merge a response's cookies into the jar, browser-style: names win. */
const mergeCookies = (jar: string[], response: Response): string[] => {
  const names = new Map(jar.map((cookie) => [cookie.split("=")[0], cookie] as const));

  for (const set of response.headers.getSetCookie()) {
    names.set(set.split(";")[0]?.split("=")[0] ?? "", set.split(";")[0] ?? "");
  }

  return [...names.values()].filter((cookie) => cookie !== "");
};

/** Run the whole trip: sign-in, approval, callback. Returns the callback's answer. */
const signIn = async (next = "/p/abc"): Promise<{ answer: Response }> => {
  const start = await startSignIn(
    new Request(`${STUDIO}/auth/sign-in?next=${encodeURIComponent(next)}`),
    env,
  );

  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  const callback = new Request(approval.headers.get("location") ?? "", {
    headers: { cookie: cookiesOf(start) },
  });

  return { answer: await finishSignIn(callback, env) };
};

test("signing in lands on next with Outer's token, verified again on use", async () => {
  const { answer } = await signIn("/p/abc");

  expect(answer.status).toBe(302);
  expect(answer.headers.get("location")).toBe("/p/abc");

  // The token cookie lands, the trip's login cookie is cleared, and
  // Studio keeps nothing of its own: the account proves again on every
  // use.
  const set = answer.headers.getSetCookie().join("\n");
  expect(set).toMatch(/studio_session=/u);
  expect(set).toMatch(/studio_login_.*=;/u);

  // Outer saw one studio grant for this origin's resource: the callback
  // traded the code and asked who it belongs to, once each.
  expect(outer.tokenRequests.length).toBe(1);
  expect(outer.accountRequests.length).toBe(1);
  expect(outer.lastGrant()?.scope).toBe("studio");
  expect(outer.lastGrant()?.resource).toBe(STUDIO);

  const account = await currentAccount(
    new Request(`${STUDIO}/`, { headers: { cookie: cookiesOf(answer) } }),
    env,
    STUDIO,
  );

  expect(account?.accountId).toBe("acct-test-1");
  expect(account?.displayName).toBe("Test Person");
});

test("a signed-in visit to sign-in skips the trip and lands on next", async () => {
  const { answer } = await signIn("/p/abc");
  const cookie = cookiesOf(answer);

  const again = await startSignIn(
    new Request(`${STUDIO}/auth/sign-in?next=/p/abc`, { headers: { cookie } }),
    env,
  );

  expect(again.status).toBe(302);
  expect(again.headers.get("location")).toBe("/p/abc");
  expect(outer.tokenRequests.length).toBe(1);
});

test("a revoked token falls through to Outer instead of landing", async () => {
  const { answer } = await signIn("/p/abc");
  const cookie = cookiesOf(answer);

  // SAFETY: the cookie below was just set by the callback, so it holds the
  // JSON token the callback stored.
  const token = JSON.parse(
    decodeURIComponent(/studio_session=(?<value>[^;]*)/u.exec(cookie)?.groups?.["value"] ?? "null"),
  ) as string;

  outer.switches.revoked.add(token);
  clearTokenCache();

  const again = await startSignIn(
    new Request(`${STUDIO}/auth/sign-in?next=/p/abc`, { headers: { cookie } }),
    env,
  );

  expect(again.status).toBe(302);
  expect(again.headers.get("location")).toContain("/oauth/authorize");
});

test.each(["state", "iss"] as const)(
  "a callback with the wrong %s signs nobody in",
  async (tampered) => {
    const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
    const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });
    const back = new URL(approval.headers.get("location") ?? "");

    back.searchParams.set(tampered, tampered === "state" ? "forged" : "https://evil.test");

    const answer = await finishSignIn(
      new Request(back.href, { headers: { cookie: cookiesOf(start) } }),
      env,
    );

    expect(answer.status).toBe(200);
    expect(await answer.text()).toContain("did not work");
  },
);

test("an open redirect in next lands on /", async () => {
  const { answer } = await signIn("https://evil.test/p");

  expect(answer.status).toBe(302);
  expect(answer.headers.get("location")).toBe("/");
});

test("three trips started at once each land on their own next", async () => {
  const nexts = ["/p/one", "/p/two", "/p/three"];
  const trips: { back: string; jar: string }[] = [];
  let jar: string[] = [];

  for (const next of nexts) {
    // eslint-disable-next-line no-await-in-loop -- trips start in order, like tabs restoring.
    const start = await startSignIn(
      new Request(`${STUDIO}/auth/sign-in?next=${encodeURIComponent(next)}`),
      env,
    );

    jar = mergeCookies(jar, start);
    // eslint-disable-next-line no-await-in-loop -- approvals follow their own trips, in order.
    const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

    trips.push({ back: approval.headers.get("location") ?? "", jar: jar.join("; ") });
  }

  // Every trip set its own cookie: no trip overwrote another.
  expect(jar.filter((cookie) => cookie.includes("studio_login_"))).toHaveLength(3);

  for (const [index, trip] of trips.entries()) {
    // eslint-disable-next-line no-await-in-loop -- callbacks land in order, like tabs completing.
    const answer = await finishSignIn(
      new Request(trip.back, { headers: { cookie: trip.jar } }),
      env,
    );

    expect(answer.status).toBe(302);
    expect(answer.headers.get("location")).toBe(nexts[index]);

    // Only this trip's login cookie is cleared; the others stay standing.
    const cleared = answer.headers
      .getSetCookie()
      .filter((cookie) => cookie.includes("studio_login_"));

    expect(cleared).toHaveLength(1);
    expect(new URL(trip.back).searchParams.get("state")).not.toBe(null);
  }
});

test("a first visit chains straight to the project, no page in between", async () => {
  const store = fakeStore();
  const now = Date.now();

  await store.insertProjectCapped({
    accountId: "acct-test-1",
    createdAt: now,
    id: "aaa0000000000001",
    name: "First",
    updatedAt: now,
  });

  const page = (cookie: string): Request =>
    new Request(`${STUDIO}/p/aaa0000000000001`, { headers: { cookie } });

  // No token: straight into the sign-in trip, keeping where to land.
  const answer = await projectPageResponse(page(""), env, store, "aaa0000000000001", STUDIO);
  const gated = answer instanceof Response ? answer : null;

  expect(gated?.status).toBe(302);
  expect(gated?.headers.get("location")).toBe("/auth/sign-in?next=%2Fp%2Faaa0000000000001");

  // One trip: sign-in redirects to Outer, Outer approves at once, and the
  // callback lands on the project. No page renders in between.
  const trip = await startSignIn(new Request(`${STUDIO}${gated?.headers.get("location")}`), env);
  expect(trip.status).toBe(302);

  const tripTo = new URL(trip.headers.get("location") ?? "");
  expect(tripTo.origin).toBe(outer.url);
  expect(tripTo.pathname).toBe("/oauth/authorize");

  const approval = await fetch(trip.headers.get("location") ?? "", { redirect: "manual" });
  expect(approval.status).toBe(302);

  const landing = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", {
      headers: { cookie: cookiesOf(trip) },
    }),
    env,
  );

  expect(landing.status).toBe(302);
  expect(landing.headers.get("location")).toBe("/p/aaa0000000000001");

  // Exactly one round trip: one authorize, one code trade, one account
  // proof at the callback.
  expect(outer.authorizeRequests.length).toBe(1);
  expect(outer.tokenRequests.length).toBe(1);
  expect(outer.accountRequests.length).toBe(1);

  // The token opens the project at once, proving a second time.
  const open = await projectPageResponse(
    page(cookiesOf(landing)),
    env,
    store,
    "aaa0000000000001",
    STUDIO,
  );

  expect(open).toMatchObject({ id: "aaa0000000000001" });
  expect(outer.accountRequests.length).toBe(2);
});

test("blocked cookies end on a page, never in a loop", async () => {
  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in?next=/p/abc`), env);
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  // The browser kept nothing: the callback has no login cookie at all.
  const answer = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", { headers: {} }),
    env,
  );

  expect(answer.status).toBe(200);
  expect(await answer.text()).toContain("Try again");
  // A page, not another redirect: following the link starts a new trip
  // by hand instead of bouncing on its own.
  expect(answer.headers.get("location")).toBe(null);
});

test("twenty abandoned trips stay under header limits", () => {
  const states = Array.from({ length: 20 }, (_, index) => `abandoned-state-${index}`);

  const jar = states.map(
    (state) =>
      loginCookie(STUDIO, state, { next: "/p/abc", verifier: `verifier-${state}` }).split(";")[0] ??
      "",
  );

  // A browser sends every trip cookie on every request: 20 abandoned
  // trips stay far under the usual 8 KB header limit.
  expect(jar.join("; ").length).toBeLessThan(4096);
});

test("a tampered verifier fails the PKCE check and signs nobody in", async () => {
  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
  const raw = loginCookieValue(cookiesOf(start));
  // SAFETY: the login cookie was just written by startSignIn above, so it
  // parses; the test only replaces the verifier inside it.
  const parsed = JSON.parse(raw) as { next?: unknown; verifier?: unknown };
  const forged = JSON.stringify({ ...parsed, verifier: "forged" });
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });
  const state = new URL(start.headers.get("location") ?? "").searchParams.get("state") ?? "";

  const answer = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", {
      headers: { cookie: `__Host-studio_login_${state}=${encodeURIComponent(forged)}` },
    }),
    env,
  );

  expect(await answer.text()).toContain("did not work");
});

test("a forged token cookie never becomes a session", async () => {
  const forged = `__Host-studio_session=${encodeURIComponent(JSON.stringify("forged"))}`;

  expect(
    await currentAccount(new Request(`${STUDIO}/`, { headers: { cookie: forged } }), env, STUDIO),
  ).toBe(null);
});

test("an account Outer disallows never reaches the callback", async () => {
  outer.switches.accountAllowed = false;

  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  // Outer refuses the client itself with the contract's page: Studio's
  // callback never runs, so nothing lands, nothing is stored.
  expect(approval.status).toBe(403);
  expect(await approval.text()).toContain("not open yet");
});

test("a disallowed token proves nothing and is signed out", async () => {
  const { answer } = await signIn();
  const cookie = cookiesOf(answer);

  outer.switches.accountAllowed = false;
  clearTokenCache();

  expect(
    await currentAccount(new Request(`${STUDIO}/`, { headers: { cookie } }), env, STUDIO),
  ).toBe(null);
});

test("Outer trouble answers a retry page, never a sign-in", async () => {
  const start = await startSignIn(new Request(`${STUDIO}/auth/sign-in`), env);
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  outer.switches.accountError = true;

  const answer = await finishSignIn(
    new Request(approval.headers.get("location") ?? "", { headers: { cookie: cookiesOf(start) } }),
    env,
  );

  expect(answer.status).toBe(200);
  expect(await answer.text()).toContain("did not work");
});

test("Outer trouble proving the token throws, so callers answer 503", async () => {
  const { answer } = await signIn();
  const cookie = cookiesOf(answer);

  outer.switches.accountError = true;
  clearTokenCache();

  await expect(
    currentAccount(new Request(`${STUDIO}/`, { headers: { cookie } }), env, STUDIO),
  ).rejects.toThrow("not reachable");
});

test("signing out revokes at Outer, clears the cookie and leads to Outer", async () => {
  const { answer } = await signIn();
  const cookie = cookiesOf(answer);
  const before = outer.accountRequests.length;

  const left = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, { headers: { cookie, origin: STUDIO }, method: "POST" }),
    env,
  );

  expect(left.status).toBe(302);
  expect(left.headers.get("location")).toBe(outer.url);

  const cleared = left.headers.getSetCookie().join("\n");
  expect(cleared).toMatch(/studio_session=;/u);

  // The token died with the session: Outer answers 401 from here on.
  clearTokenCache();

  expect(
    await currentAccount(new Request(`${STUDIO}/`, { headers: { cookie } }), env, STUDIO),
  ).toBe(null);
  expect(outer.accountRequests.length).toBeGreaterThan(before);
});

test("sign-out from another website is refused", async () => {
  const answer = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, {
      headers: { origin: "https://evil.test" },
      method: "POST",
    }),
    env,
  );

  expect(answer.status).toBe(403);
});

test("sign-out from our own no-referrer page passes on Sec-Fetch-Site", async () => {
  // Chromium sends `Origin: null` on form navigations (and no `Origin` on
  // fetch) from our `Referrer-Policy: no-referrer` pages; `Sec-Fetch-Site`
  // still reports the trip honestly.
  const { answer } = await signIn();
  const cookie = cookiesOf(answer);

  const nullOrigin = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, {
      headers: { cookie, origin: "null", "sec-fetch-site": "same-origin" },
      method: "POST",
    }),
    env,
  );

  expect(nullOrigin.status).toBe(302);

  const missingOrigin = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, {
      headers: { cookie, "sec-fetch-site": "same-origin" },
      method: "POST",
    }),
    env,
  );

  expect(missingOrigin.status).toBe(302);
});

test("a null Origin alone is still refused", async () => {
  // A sandboxed attacker's frame also sends `Origin: null`, but its
  // `Sec-Fetch-Site` is `cross-site`, never `same-origin`.
  const answer = await signOut(
    new Request(`${STUDIO}/auth/sign-out`, {
      headers: { origin: "null" },
      method: "POST",
    }),
    env,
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
      headers: { cookie: "__Host-studio_login_y=%%%" },
    }),
    env,
  );

  expect(await answer.text()).toContain("did not work");
  expect(
    readLogin(
      STUDIO,
      new Request(STUDIO, { headers: { cookie: "__Host-studio_login_y=%%%" } }),
      "y",
    ),
  ).toBe(null);
});
