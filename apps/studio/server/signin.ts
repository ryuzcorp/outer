/**
 * Browser sign-in to Outer: OAuth 2.1 code + PKCE, no refresh token.
 * Studio keeps its own session (a random id in an HttpOnly cookie, its
 * SHA-256 in D1) and forgets Outer's token right after proving the
 * account. Unset `STUDIO_ACCOUNTS` means nobody: every authorization
 * checks the allowlist again, so removing an id cuts access at once.
 */
import { authorizeSession, mintSession } from "./accounts.ts";
import type { StudioStore } from "./accounts.ts";
import {
  accountAllowed,
  hashId,
  isSameOrigin,
  loginCookie,
  pkceChallenge,
  randomId,
  readLogin,
  readSessionId,
  safeNext,
  sessionCookie,
} from "./auth.ts";
import type { StudioEnv } from "./auth.ts";
import { authorizeUrl, clientIdFor, fetchAccount, outerUrl, tradeTokens } from "./oauth-client.ts";
import { studioOrigin, unconfigured } from "./origin.ts";
import { darkClasses, firstPaintTheme } from "./theme-script.ts";

// The same theme rule as the app: the first-paint script sets the dark
// classes from `?theme=`, the stored choice, then the system, and the
// dark styles below hang off those classes, not a media query.
const darkBody = `html.${darkClasses.join(".")}`;

const shell = (body: string): string =>
  `<!doctype html><html><head><title>Outer Studio</title><meta name="viewport" content="width=device-width,initial-scale=1"><script>${firstPaintTheme}</script><style>body{background:#fff;color:#09090b;font-family:system-ui,sans-serif;margin:0;display:flex;justify-content:center;min-height:100vh;padding:64px 16px;box-sizing:border-box}${darkBody} body{background:#09090b;color:#fafafa}div{max-width:640px;width:100%}a{color:#1d4ed8}${darkBody} a{color:#bfdbfe}button{background:#f4f4f5;border:1px solid #e4e4e7;border-radius:8px;color:#09090b;cursor:pointer;font-size:14px;padding:8px 16px}${darkBody} button{background:#27272a;color:#fafafa;border-color:#3f3f46}</style></head><body><div>${body}</div></body></html>`;

const failed = (cookies: string[]): Response =>
  new Response(shell(`<p>Signing in did not work. <a href="/auth/sign-in">Try again</a>.</p>`), {
    headers: [
      ["Cache-Control", "no-store"],
      ["Content-Type", "text/html; charset=utf-8"],
      ...cookies.map((cookie): [string, string] => ["Set-Cookie", cookie]),
    ],
  });

const notOpen = (cookies: string[]): Response =>
  new Response(
    shell(
      `<p>Studio is not open yet.</p><form method="post" action="/auth/sign-out"><button type="submit">Sign out</button></form>`,
    ),
    {
      headers: [
        ["Cache-Control", "no-store"],
        ["Content-Type", "text/html; charset=utf-8"],
        ...cookies.map((cookie): [string, string] => ["Set-Cookie", cookie]),
      ],
      status: 403,
    },
  );

/** `GET /auth/sign-in`: start the OAuth trip, remembering where to return. */
export const startSignIn = async (req: Request, env: StudioEnv): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const outer = outerUrl(env);

  const login = {
    next: safeNext(new URL(req.url).searchParams.get("next")),
    state: randomId(),
    verifier: randomId(),
  };

  return new Response(null, {
    headers: {
      Location: authorizeUrl(outer, {
        challenge: await pkceChallenge(login.verifier),
        clientId: clientIdFor(origin),
        redirectUri: new URL("/auth/callback", origin).href,
        resource: `${origin}/mcp`,
        scope: "studio",
        state: login.state,
      }),
      "Set-Cookie": loginCookie(origin, login),
    },
    status: 302,
  });
};

/**
 * `GET /auth/callback`: trade the code, prove the account, mint our own
 * session and forget Outer's token. Anything unexpected — wrong state or
 * `iss`, a refused code, a disallowed account — signs nobody in.
 */
export const finishSignIn = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const clear = loginCookie(origin, null);
  const query = new URL(req.url).searchParams;
  const login = readLogin(origin, req);
  const code = query.get("code");

  if (
    login === null ||
    code === null ||
    code === "" ||
    query.get("state") !== login.state ||
    query.get("iss") !== outerUrl(env)
  ) {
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

  if (account === null || !accountAllowed(env, account.accountId)) {
    return notOpen([clear]);
  }

  const id = await mintSession(store, account.accountId, account.displayName);

  return new Response(null, {
    headers: [
      ["Location", safeNext(login.next)],
      ["Set-Cookie", sessionCookie(origin, id)],
      ["Set-Cookie", clear],
    ],
    status: 302,
  });
};

/** `POST /auth/sign-out`: delete the session. Same-origin only. */
export const signOut = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  if (!isSameOrigin(origin, req)) {
    return Response.json({ error: "Not allowed from here." }, { status: 403 });
  }

  const id = readSessionId(origin, req);

  if (id !== null) {
    await store.deleteSession(await hashId(id));
  }

  return new Response(null, {
    headers: { "Set-Cookie": sessionCookie(origin, null) },
    status: 204,
  });
};

/** Who this request is, for pages and APIs: the session, proved again. */
export const currentAccount = (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  origin: string,
): Promise<{ readonly accountId: string; readonly displayName: string } | null> => {
  const id = readSessionId(origin, req);

  if (id === null) {
    return Promise.resolve(null);
  }

  return authorizeSession(store, env, id);
};
