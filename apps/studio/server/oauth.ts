/** The publish connection to Outer: OAuth 2.1 with PKCE and our client document. */
import { Effect, Option } from "effect";

import { OUTER_CHANNEL } from "../editor/outer/channel.ts";
import { OuterError, routeOrigin, signedOut } from "./http.ts";
import type { RouteContext } from "./http.ts";
import { authorizeUrl, clientIdFor, outerUrl as outerOrigin, tradeTokens } from "./oauth-client.ts";
import { readCookie, writeCookie } from "./session.ts";
import type { Session } from "./session.ts";

const base64Url = (bytes: Uint8Array): string => {
  let binary = "";

  for (const byte of bytes) {
    binary += String.fromCodePoint(byte);
  }

  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
};

const randomText = (): string => base64Url(crypto.getRandomValues(new Uint8Array(32)));

const callbackUrl = (origin: string): string => new URL("/outer/callback", origin).href;

const requestTokens = (
  context: RouteContext,
  grant: Record<string, string>,
  origin: string,
): Effect.Effect<Omit<Session, "studio">, OuterError> =>
  Effect.gen(function* steps() {
    const tokens = yield* Effect.tryPromise({
      catch: () => new OuterError({ message: "Outer is not reachable right now.", status: 502 }),
      try: () =>
        tradeTokens(outerOrigin(context.env), {
          client_id: clientIdFor(origin),
          ...grant,
        }),
    });

    if (tokens === null || tokens.refreshToken === null) {
      return yield* Effect.fail(
        new OuterError({ message: "Outer refused the grant.", status: 401 }),
      );
    }

    return {
      accessToken: tokens.accessToken,
      expiresAt: Date.now() + tokens.expiresInMs,
      refreshToken: tokens.refreshToken,
    };
  });

/** Send the popup to Outer's sign-in page. */
export const startSignIn = (context: RouteContext): Effect.Effect<Response, OuterError> =>
  Effect.gen(function* steps() {
    const outer = outerOrigin(context.env);
    const origin = yield* routeOrigin(context);
    const clientId = clientIdFor(origin);
    const state = randomText();
    const verifier = randomText();

    const digest = yield* Effect.promise(() =>
      crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier)),
    );

    const challenge = base64Url(new Uint8Array(digest));

    const location = authorizeUrl(outer, {
      challenge,
      clientId,
      redirectUri: callbackUrl(origin),
      resource: `${outer}/mcp`,
      scope: "apps offline_access",
      state,
    });

    return new Response(null, {
      headers: {
        Location: location,
        "Set-Cookie": writeCookie(context, "login", { state, verifier }, origin),
      },
      status: 302,
    });
  });

/** The popup's last page: tells the editor to look again, then closes. */
export const popupPage = (message: string, cookies: string[]): Response => {
  const nonce = randomText();

  const response = new Response(
    `<!doctype html><title>Outer Studio</title><p>${message}</p>
<script nonce="${nonce}">
  new BroadcastChannel("${OUTER_CHANNEL}").postMessage("");
  close();
</script>`,
    {
      headers: {
        "Cache-Control": "no-store",
        "Content-Security-Policy": `default-src 'none'; frame-ancestors 'none'; script-src 'nonce-${nonce}'`,
        "Content-Type": "text/html; charset=utf-8",
      },
    },
  );

  for (const cookie of cookies) {
    response.headers.append("Set-Cookie", cookie);
  }

  return response;
};

/** Outer sent the popup back: trade the code for tokens of this `studio` account. */
export const finishSignIn = (
  context: RouteContext,
  studio: string,
): Effect.Effect<Response, OuterError> =>
  Effect.gen(function* steps() {
    const origin = yield* routeOrigin(context);

    return yield* Effect.gen(function* inner() {
      const query = new URL(context.req.raw.url).searchParams;
      const login = Option.getOrNull(yield* readCookie(context, "login"));
      const code = query.get("code");

      if (
        !login ||
        !code ||
        query.get("state") !== login.state ||
        query.get("iss") !== outerOrigin(context.env)
      ) {
        return yield* signedOut();
      }

      const tokens = yield* requestTokens(
        context,
        {
          code,
          code_verifier: login.verifier,
          grant_type: "authorization_code",
          redirect_uri: callbackUrl(origin),
        },
        origin,
      );

      return popupPage("Connected. You can close this window.", [
        writeCookie(context, "session", { ...tokens, studio }, origin),
        writeCookie(context, "login", null, origin),
      ]);
    }).pipe(
      Effect.catchTag("OuterError", () =>
        Effect.succeed(
          popupPage("Signing in did not work. Close this window and try again.", [
            writeCookie(context, "login", null, origin),
          ]),
        ),
      ),
    );
  });

/** The connection `studio` made in this browser; another account's is none. */
export const connection = (
  context: RouteContext,
  studio: string,
): Effect.Effect<Session, OuterError> =>
  readCookie(context, "session").pipe(
    Effect.flatMap(Effect.fromOption),
    Effect.mapError(signedOut),
    Effect.filterOrFail((session) => session.studio === studio, signedOut),
  );

/**
 * The current session, renewed when it is about to end. `cookie` is set after
 * a renewal and must reach the browser whatever happens next: Outer accepts a
 * refresh token once, and takes its second use for theft.
 */
export const currentSession = (
  context: RouteContext,
  studio: string,
): Effect.Effect<{ readonly cookie?: string; readonly session: Session }, OuterError> =>
  Effect.gen(function* steps() {
    const origin = yield* routeOrigin(context);

    const session = yield* connection(context, studio);

    if (session.expiresAt > Date.now() + 60_000) {
      return { session };
    }

    const tokens = yield* requestTokens(
      context,
      {
        grant_type: "refresh_token",
        refresh_token: session.refreshToken,
      },
      origin,
    ).pipe(Effect.mapError(signedOut));

    const renewed = { ...tokens, studio };

    return {
      cookie: writeCookie(context, "session", renewed, origin),
      session: renewed,
    };
  });

/** Forget the session here, and ask Outer to forget it too. */
export const signOut = (context: RouteContext): Effect.Effect<Response, OuterError> =>
  Effect.gen(function* steps() {
    const origin = yield* routeOrigin(context);
    const session = Option.getOrNull(yield* readCookie(context, "session"));

    for (const token of session ? [session.refreshToken, session.accessToken] : []) {
      yield* Effect.tryPromise(() =>
        fetch(`${outerOrigin(context.env)}/oauth/revoke`, {
          body: new URLSearchParams({ token }),
          method: "POST",
        }),
      ).pipe(Effect.ignore);
    }

    return new Response(null, {
      headers: { "Set-Cookie": writeCookie(context, "session", null, origin) },
      status: 204,
    });
  });
