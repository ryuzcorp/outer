/**
 * Browser sign-in to Outer: OAuth 2.1 code + PKCE, no refresh token.
 * The Studio cookie holds Outer's access token itself (HttpOnly,
 * `__Host-` on https); Studio keeps no session of its own and proves the
 * token again at Outer on every use. The allowlist lives only in Outer:
 * its authorize page refuses disallowed accounts before any code exists.
 */
import { presenceName } from "./accounts.ts";
import {
  isSameOrigin,
  loginCookie,
  pkceChallenge,
  randomId,
  readLogin,
  readToken,
  safeNext,
  tokenCookie,
} from "./auth.ts";
import type { StudioEnv } from "./auth.ts";
import { respond } from "./http.ts";
import {
  OuterFetchError,
  authorizeUrl,
  clientIdFor,
  fetchAccount,
  outerUrl,
  tradeTokens,
} from "./oauth-client.ts";
import { signOut as disconnect } from "./oauth.ts";
import { studioOrigin, unconfigured } from "./origin.ts";
import { verifyStudioToken } from "./studio-token.ts";
import { darkClasses, firstPaintTheme } from "./theme-script.ts";

// The same theme rule as the app: the first-paint script sets the dark
// classes from `?theme=`, the stored choice, then the system, and the
// dark styles below hang off those classes, not a media query.
const darkBody = `html.${darkClasses.join(".")}`;

const shell = (body: string): string =>
  `<!doctype html><html><head><title>Outer Studio</title><meta name="viewport" content="width=device-width,initial-scale=1"><script>${firstPaintTheme}</script><style>body{background:#fff;color:#09090b;font-family:system-ui,sans-serif;margin:0;display:flex;justify-content:center;min-height:100vh;padding:64px 16px;box-sizing:border-box}${darkBody} body{background:#09090b;color:#fafafa}div{max-width:640px;width:100%}a{color:#1d4ed8}${darkBody} a{color:#bfdbfe}button{background:#f4f4f5;border:1px solid #e4e4e7;border-radius:8px;color:#09090b;cursor:pointer;font-size:14px;padding:8px 16px}${darkBody} button{background:#27272a;color:#fafafa;border-color:#3f3f46}</style></head><body><div>${body}</div></body></html>`;

const TOKEN_COOKIE_CAP_S = 30 * 86_400;

/**
 * Signing in did not work, and nothing here retries it on its own: the
 * page carries a link the person follows instead, so a stuck trip (blocked
 * cookies, Outer trouble, a refused code) never bounces on its own.
 */
const failed = (cookies: string[]): Response =>
  new Response(shell(`<p>Signing in did not work. <a href="/auth/sign-in">Try again</a>.</p>`), {
    headers: [
      ["Cache-Control", "no-store"],
      ["Content-Type", "text/html; charset=utf-8"],
      ...cookies.map((cookie): [string, string] => ["Set-Cookie", cookie]),
    ],
  });

/** `GET /auth/sign-in`: prove the token we hold, or start the OAuth trip. */
export const startSignIn = async (req: Request, env: StudioEnv): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const next = safeNext(new URL(req.url).searchParams.get("next"));
  const outer = outerUrl(env);

  // Already signed in: skip the trip and land where we were going. A dead
  // token falls through to Outer, whose answer decides what happens next.
  const held = readToken(origin, req);

  if (held !== null) {
    try {
      if ((await verifyStudioToken(outer, held)) !== null) {
        return new Response(null, {
          headers: { Location: next },
          status: 302,
        });
      }
    } catch {
      // Outer is unreachable: the trip would fail the same way, so fall
      // through and let the callback say so on a page with a retry link.
    }
  }

  const state = randomId();
  const login = { next, verifier: randomId() };

  return new Response(null, {
    headers: {
      Location: authorizeUrl(outer, {
        challenge: await pkceChallenge(login.verifier),
        clientId: clientIdFor(origin),
        redirectUri: new URL("/auth/callback", origin).href,
        resource: origin,
        scope: "studio",
        state,
      }),
      // This trip's cookie alone: tabs restored at once start one trip
      // each and never overwrite one another.
      "Set-Cookie": loginCookie(origin, state, login),
    },
    status: 302,
  });
};

/**
 * `GET /auth/callback`: trade the code, prove the account, and keep
 * Outer's token in the cookie. Anything unexpected — wrong state or
 * `iss`, a refused code, Outer trouble — signs nobody in and answers a
 * page with a retry link, never another automatic redirect.
 */
export const finishSignIn = async (req: Request, env: StudioEnv): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const query = new URL(req.url).searchParams;
  const state = query.get("state") ?? "";
  const login = readLogin(origin, req, state);
  const clear = loginCookie(origin, state, null);
  const code = query.get("code");

  if (login === null || code === null || code === "" || query.get("iss") !== outerUrl(env)) {
    return failed([clear]);
  }

  let tokens;

  try {
    tokens = await tradeTokens(outerUrl(env), {
      client_id: clientIdFor(origin),
      code,
      code_verifier: login.verifier,
      grant_type: "authorization_code",
      redirect_uri: new URL("/auth/callback", origin).href,
    });
  } catch {
    return failed([clear]);
  }

  if (tokens === null) {
    return failed([clear]);
  }

  let account;

  try {
    account = await fetchAccount(outerUrl(env), tokens.accessToken);
  } catch {
    return failed([clear]);
  }

  if (account === null) {
    return failed([clear]);
  }

  return new Response(null, {
    headers: [
      ["Location", safeNext(login.next)],
      [
        "Set-Cookie",
        tokenCookie(
          origin,
          tokens.accessToken,
          Math.min(tokens.expiresInMs / 1000, TOKEN_COOKIE_CAP_S),
        ),
      ],
      ["Set-Cookie", clear],
    ],
    status: 302,
  });
};

/**
 * `POST /auth/sign-out`: revoke the token at Outer (ending Outer's
 * session itself), end the publish connection the same way, clear both
 * cookies, and lead to Outer's address. Same-origin only.
 */
export const signOut = async (req: Request, env: StudioEnv): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  if (!isSameOrigin(origin, req)) {
    return Response.json({ error: "Not allowed from here." }, { status: 403 });
  }

  const token = readToken(origin, req);

  if (token !== null) {
    // Best effort: the cookie is cleared whatever Outer answers, so a
    // failed revoke signs out here and the token dies with its session.
    await fetch(`${outerUrl(env)}/oauth/revoke`, {
      body: new URLSearchParams({ token }),
      method: "POST",
    }).catch(() => null);
  }

  const published = await respond(disconnect({ env, req: { raw: req } }));

  return new Response(null, {
    headers: [
      ["Location", outerUrl(env)],
      ["Set-Cookie", tokenCookie(origin, null, 0)],
      ...published.headers.getSetCookie().map((cookie): [string, string] => ["Set-Cookie", cookie]),
    ],
    status: 302,
  });
};

/**
 * Who this request is, for pages and APIs: the token, proved again at
 * Outer (a good answer is remembered for a minute). Null when signed
 * out; throws when Outer is unreachable, which callers answer as 503.
 */
export const currentAccount = async (
  req: Request,
  env: StudioEnv,
  origin: string,
): Promise<{ readonly accountId: string; readonly displayName: string } | null> => {
  const token = readToken(origin, req);

  if (token === null) {
    return null;
  }

  let caller;

  try {
    caller = await verifyStudioToken(outerUrl(env), token);
  } catch (error) {
    if (error instanceof OuterFetchError) {
      throw error;
    }

    throw new OuterFetchError("Outer is not reachable right now.");
  }

  if (caller === null) {
    return null;
  }

  return {
    accountId: caller.accountId,
    displayName: presenceName(caller.accountId, caller.displayName),
  };
};
