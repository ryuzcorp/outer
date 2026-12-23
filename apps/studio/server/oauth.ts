/** Signing in to Outer: OAuth 2.1 with PKCE and a self-registered client. */
import { Effect, Option, Schema } from "effect";

import { OUTER_CHANNEL } from "../editor/outer/channel.ts";
import { fetchJson, outerUrl, signedOut } from "./http.ts";
import type { OuterError, RouteContext } from "./http.ts";
import { readCookie, writeCookie } from "./session.ts";
import type { Session } from "./session.ts";

const base64Url = (bytes: Uint8Array<ArrayBuffer>): string =>
  btoa(String.fromCodePoint(...bytes))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replaceAll("=", "");

const randomText = (): string => base64Url(crypto.getRandomValues(new Uint8Array(32)));

const callbackUrl = ({ req }: RouteContext): string => new URL("/outer/callback", req.raw.url).href;

const TokenAnswer = Schema.Struct({
  access_token: Schema.String,
  expires_in: Schema.Number,
  refresh_token: Schema.String,
});

const requestTokens = (
  context: RouteContext,
  clientId: string,
  grant: Record<string, string>,
): Effect.Effect<Session, OuterError> =>
  fetchJson(
    `${outerUrl(context)}/oauth/token`,
    {
      body: new URLSearchParams({ client_id: clientId, ...grant }),
      method: "POST",
    },
    TokenAnswer,
  ).pipe(
    Effect.map((answer) => ({
      accessToken: answer.access_token,
      clientId,
      expiresAt: Date.now() + answer.expires_in * 1000,
      refreshToken: answer.refresh_token,
    })),
  );

/** Send the popup to Outer's sign-in page. */
export const startSignIn = (context: RouteContext): Effect.Effect<Response, OuterError> =>
  Effect.gen(function* steps() {
    const { client_id: clientId } = yield* fetchJson(
      `${outerUrl(context)}/oauth/register`,
      {
        body: JSON.stringify({
          client_name: "Areia",
          redirect_uris: [callbackUrl(context)],
          token_endpoint_auth_method: "none",
        }),
        headers: { "Content-Type": "application/json" },
        method: "POST",
      },
      Schema.Struct({ client_id: Schema.String }),
    );

    const state = randomText();
    const verifier = randomText();

    const digest = yield* Effect.promise(() =>
      crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier)),
    );

    const query = new URLSearchParams({
      client_id: clientId,
      code_challenge: base64Url(new Uint8Array(digest)),
      code_challenge_method: "S256",
      redirect_uri: callbackUrl(context),
      resource: `${outerUrl(context)}/mcp`,
      response_type: "code",
      scope: "apps offline_access",
      state,
    });

    return new Response(null, {
      headers: {
        Location: `${outerUrl(context)}/oauth/authorize?${query}`,
        "Set-Cookie": writeCookie(context, "login", {
          clientId,
          state,
          verifier,
        }),
      },
      status: 302,
    });
  });

/** The popup's last page: tells the editor to look again, then closes. */
export const popupPage = (message: string, cookies: string[]): Response => {
  const nonce = randomText();

  const response = new Response(
    `<!doctype html><title>Areia</title><p>${message}</p>
<script nonce="${nonce}">
  new BroadcastChannel("${OUTER_CHANNEL}").postMessage("");
  close();
</script>`,
    {
      headers: {
        "Cache-Control": "no-store",
        "Content-Security-Policy": `default-src 'none'; script-src 'nonce-${nonce}'`,
        "Content-Type": "text/html; charset=utf-8",
      },
    },
  );

  for (const cookie of cookies) {
    response.headers.append("Set-Cookie", cookie);
  }

  return response;
};

/** Outer sent the popup back: trade the code for tokens. */
export const finishSignIn = (context: RouteContext): Effect.Effect<Response> =>
  Effect.gen(function* steps() {
    const query = new URL(context.req.raw.url).searchParams;
    const login = Option.getOrNull(yield* readCookie(context, "login"));
    const code = query.get("code");

    if (
      !login ||
      !code ||
      query.get("state") !== login.state ||
      query.get("iss") !== outerUrl(context)
    ) {
      return yield* signedOut();
    }

    const session = yield* requestTokens(context, login.clientId, {
      code,
      code_verifier: login.verifier,
      grant_type: "authorization_code",
      redirect_uri: callbackUrl(context),
    });

    return popupPage("Connected. You can close this window.", [
      writeCookie(context, "session", session),
      writeCookie(context, "login", null),
    ]);
  }).pipe(
    Effect.catchTag("OuterError", () =>
      Effect.succeed(
        popupPage("Signing in did not work. Close this window and try again.", [
          writeCookie(context, "login", null),
        ]),
      ),
    ),
  );

/**
 * The current session, renewed when it is about to end. `cookie` is set after
 * a renewal and must reach the browser whatever happens next: Outer accepts a
 * refresh token once, and takes its second use for theft.
 */
export const currentSession = (
  context: RouteContext,
): Effect.Effect<{ readonly cookie?: string; readonly session: Session }, OuterError> =>
  Effect.gen(function* steps() {
    const session = yield* readCookie(context, "session").pipe(
      Effect.flatMap(Effect.fromOption),
      Effect.mapError(signedOut),
    );

    if (session.expiresAt > Date.now() + 60_000) {
      return { session };
    }

    const renewed = yield* requestTokens(context, session.clientId, {
      grant_type: "refresh_token",
      refresh_token: session.refreshToken,
    }).pipe(Effect.mapError(signedOut));

    return {
      cookie: writeCookie(context, "session", renewed),
      session: renewed,
    };
  });

/** Forget the session here, and ask Outer to forget it too. */
export const signOut = (context: RouteContext): Effect.Effect<Response> =>
  Effect.gen(function* steps() {
    const session = Option.getOrNull(yield* readCookie(context, "session"));

    for (const token of session ? [session.refreshToken, session.accessToken] : []) {
      yield* Effect.tryPromise(() =>
        fetch(`${outerUrl(context)}/oauth/revoke`, {
          body: new URLSearchParams({ token }),
          method: "POST",
        }),
      ).pipe(Effect.ignore);
    }

    return new Response(null, {
      headers: { "Set-Cookie": writeCookie(context, "session", null) },
      status: 204,
    });
  });
