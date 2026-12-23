/**
 * Talking to Outer as an OAuth client, shared by the browser sign-in and
 * the publish connection. Both flows present the same client document
 * (`<studio origin>/oauth/client.json`, name "Outer Studio") with their
 * own redirect URI and scope; the mechanics — PKCE, the code trade, the
 * account lookup — happen once here.
 */
import { Schema } from "effect";

import type { StudioEnv } from "./auth.ts";

export const outerUrl = (env: StudioEnv): string => {
  const raw = env.OUTER_URL;

  if (raw === undefined || raw === "") {
    return "https://outer.now";
  }

  return raw.replace(/\/+$/u, "");
};

/** This app's client id: the metadata document Outer fetches. */
export const clientIdFor = (req: Request): string => `${new URL(req.url).origin}/oauth/client.json`;

/** The document Outer fetches for the client id: our name and the two redirect URIs our flows use. */
export interface ClientDocument {
  readonly client_id: string;
  readonly client_name: string;
  readonly redirect_uris: readonly string[];
}

export const clientDocument = (req: Request): ClientDocument => {
  const { origin } = new URL(req.url);

  return {
    client_id: `${origin}/oauth/client.json`,
    client_name: "Outer Studio",
    redirect_uris: [`${origin}/auth/callback`, `${origin}/outer/callback`],
  };
};

/** Where the browser goes to approve: code + PKCE S256, per OAuth 2.1. */
export const authorizeUrl = (
  outer: string,
  query: {
    readonly challenge: string;
    readonly clientId: string;
    readonly redirectUri: string;
    readonly resource: string;
    readonly scope: string;
    readonly state: string;
  },
): string => {
  const params = new URLSearchParams({
    client_id: query.clientId,
    code_challenge: query.challenge,
    code_challenge_method: "S256",
    redirect_uri: query.redirectUri,
    resource: query.resource,
    response_type: "code",
    scope: query.scope,
    state: query.state,
  });

  return `${outer}/oauth/authorize?${params}`;
};

/** The network failed or Outer answered outside OAuth: never a refusal. */
export class OuterFetchError extends Error {
  /** Seconds the caller should wait before asking Outer again, if known. */
  readonly retryAfterSec: number | null;

  constructor(message: string, retryAfterSec: number | null = null) {
    super(message);
    this.name = "OuterFetchError";
    this.retryAfterSec = retryAfterSec;
  }
}

/**
 * Seconds Outer asks us to wait: its `Retry-After` (seconds or a date)
 * when it parses, else a 30 s default. Capped at an hour either way.
 */
export const retryAfterSecs = (response: Response): number => {
  const raw = (response.headers.get("retry-after") ?? "").trim();
  const seconds = Number(raw);

  if (raw !== "" && Number.isInteger(seconds) && seconds >= 0) {
    return Math.min(seconds, 3600);
  }

  const date = Date.parse(raw);

  if (!Number.isNaN(date)) {
    return Math.max(0, Math.min(3600, Math.round((date - Date.now()) / 1000)));
  }

  return 30;
};

/** What a token grant is worth, once parsed. */
export interface GrantedTokens {
  readonly accessToken: string;
  readonly expiresInMs: number;
  readonly refreshToken: string | null;
}

const TokenAnswer = Schema.Struct({
  access_token: Schema.String,
  expires_in: Schema.Number,
  refresh_token: Schema.optional(Schema.String),
});

const decodeToken = Schema.decodeUnknownSync(TokenAnswer);

/** Trade a grant for tokens: null when Outer refuses it, throws when Outer is unreachable or 5xx. */
export const tradeTokens = async (
  outer: string,
  grant: Record<string, string>,
): Promise<GrantedTokens | null> => {
  let response: Response;

  try {
    response = await fetch(`${outer}/oauth/token`, {
      body: new URLSearchParams(grant),
      method: "POST",
    });
  } catch {
    throw new OuterFetchError("Outer is not reachable right now.");
  }

  if (response.status >= 500) {
    throw new OuterFetchError("Outer is not reachable right now.");
  }

  let body: unknown;

  try {
    body = await response.json();
  } catch {
    throw new OuterFetchError("Outer answered what is not OAuth.");
  }

  if (!response.ok) {
    return null;
  }

  let answer: typeof TokenAnswer.Type;

  try {
    answer = decodeToken(body);
  } catch {
    throw new OuterFetchError("Outer answered what is not OAuth.");
  }

  return {
    accessToken: answer.access_token,
    expiresInMs: answer.expires_in * 1000,
    refreshToken: answer.refresh_token ?? null,
  };
};

/** Who a Studio token belongs to, once parsed. */
export interface OuterAccount {
  readonly accountId: string;
  readonly displayName: string | null;
  readonly expiresAt: number;
}

const AccountAnswer = Schema.Struct({
  account_id: Schema.String,
  display_name: Schema.optional(Schema.NullOr(Schema.String)),
  expires_at: Schema.Number,
});

const decodeAccount = Schema.decodeUnknownSync(AccountAnswer);

export const fetchAccount = async (outer: string, token: string): Promise<OuterAccount | null> => {
  let response: Response;

  try {
    response = await fetch(`${outer}/oauth/account`, {
      headers: { Authorization: `Bearer ${token}` },
    });
  } catch {
    throw new OuterFetchError("Outer is not reachable right now.");
  }

  if (response.status === 429 || response.status >= 500) {
    throw new OuterFetchError("Outer is not reachable right now.", retryAfterSecs(response));
  }

  if (!response.ok) {
    return null;
  }

  let body: unknown;

  try {
    body = await response.json();
  } catch {
    throw new OuterFetchError("Outer answered what is not OAuth.");
  }

  let answer: typeof AccountAnswer.Type;

  try {
    answer = decodeAccount(body);
  } catch {
    throw new OuterFetchError("Outer answered what is not OAuth.");
  }

  return {
    accountId: answer.account_id,
    displayName: answer.display_name ?? null,
    expiresAt: answer.expires_at,
  };
};
