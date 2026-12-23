/**
 * A small fake Outer for the Studio tests: an authorize page that approves
 * at once, a token endpoint with the PKCE check, and `/oauth/account`.
 * Switches flip tokens to revoked, the account endpoint to 500 or 429,
 * or its answer to slow, so one double covers the unit and browser suites.
 */
import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";
import type { IncomingMessage, Server, ServerResponse } from "node:http";

export interface FakeOuterSwitches {
  /** Tokens in this set answer 401, like revoked or unknown ones. */
  readonly revoked: Set<string>;
  /** When false, `/oauth/authorize` answers 403: the account may not use Studio. */
  accountAllowed: boolean;
  /** When true, `/oauth/account` answers 500 instead. */
  accountError: boolean;
  /** When set, `/oauth/account` answers 429 with this Retry-After instead. */
  accountThrottleSec: number | null;
  /** When set, `/oauth/account` waits this long before answering. */
  accountDelayMs: number;
}

interface Grant {
  readonly accountId: string;
  readonly codeChallenge: string;
  readonly displayName: string | null;
  readonly redirectUri: string;
  readonly resource: string;
  readonly scope: string;
}

interface IssuedToken {
  readonly accountId: string;
  readonly displayName: string | null;
  readonly expiresAt: number;
  readonly refreshToken: string | null;
  readonly resource: string;
  readonly scope: string;
}

const b64 = (bytes: Buffer): string =>
  bytes.toString("base64").replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");

const randomToken = (prefix: string): string => `${prefix}_${b64(randomBytes(24))}`;

const pkceOk = (verifier: string, challenge: string): boolean => {
  const digest = b64(createHash("sha256").update(verifier, "utf-8").digest());

  if (digest.length !== challenge.length) {
    return false;
  }

  return timingSafeEqual(Buffer.from(digest), Buffer.from(challenge));
};

const readBody = (req: IncomingMessage): Promise<URLSearchParams> => {
  const { promise, reject, resolve } = Promise.withResolvers<URLSearchParams>();
  const chunks: Buffer[] = [];

  req.on("data", (chunk: Buffer) => chunks.push(chunk));
  req.on("end", () => {
    try {
      resolve(new URLSearchParams(Buffer.concat(chunks).toString("utf-8")));
    } catch (error) {
      reject(error);
    }
  });
  req.on("error", reject);

  return promise;
};

const localPort = (server: Server): number => {
  const address = server.address();

  if (!(address instanceof Object)) {
    throw new TypeError("the fake Outer is not listening on TCP");
  }

  return address.port;
};

const json = <Body>(res: ServerResponse, status: number, body: Body): void => {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(body));
};

export interface FakeOuter {
  readonly accountRequests: { authorization: string | null }[];
  readonly authorizeRequests: Record<string, string>[];
  /** Flip `/oauth/account` to 500 or 429, slow it, or revoke a token mid-test. */
  readonly switches: FakeOuterSwitches;
  readonly tokenRequests: Record<string, string>[];
  readonly url: string;
  readonly close: () => Promise<void>;
  /** The last code approved, with the scope and resource it was bound to. */
  readonly lastGrant: () => Grant | null;
}

interface FakeState {
  readonly accountId: string;
  readonly codes: Map<string, Grant>;
  readonly displayName: string | null;
  readonly issued: Map<string, IssuedToken>;
  readonly refresh: Map<string, string>;
  readonly server: Server;
  lastGrant: Grant | null;
}

/**
 * A first-party Studio client (scope exactly `studio`) held to contract
 * C1: the resource is the redirect URI's origin, the redirect is
 * `<origin>/auth/callback`, and the client id names that origin's
 * document. Other clients (the publish connection) pass unchecked.
 */
const studioClientOk = (get: (name: string) => string | null): boolean => {
  if (get("scope") !== "studio") {
    return true;
  }

  let redirect: URL;

  try {
    redirect = new URL(get("redirect_uri") ?? "");
  } catch {
    return false;
  }

  return (
    get("resource") === redirect.origin &&
    redirect.pathname === "/auth/callback" &&
    get("client_id") === `${redirect.origin}/oauth/client.json`
  );
};

/**
 * The authorize page approves at once, binding the code to the request.
 * A malformed request or a first-party client off contract is a 400; a
 * disallowed account is a 403.
 */
const handleAuthorize = (
  state: FakeState,
  switches: FakeOuterSwitches,
  query: URLSearchParams,
  res: ServerResponse,
): void => {
  const single = (name: string): string | null => query.get(name);

  if (
    single("response_type") !== "code" ||
    single("client_id") === null ||
    single("redirect_uri") === null ||
    single("code_challenge") === null ||
    single("code_challenge_method") !== "S256" ||
    single("scope") === null ||
    single("resource") === null ||
    single("state") === null ||
    !studioClientOk(single)
  ) {
    res.writeHead(400, { "Content-Type": "text/plain" });
    res.end("bad authorize request");

    return;
  }

  if (!switches.accountAllowed) {
    res.writeHead(403, { "Content-Type": "text/plain" });
    res.end("Studio is not open yet.");

    return;
  }

  const grant: Grant = {
    accountId: state.accountId,
    codeChallenge: single("code_challenge") ?? "",
    displayName: state.displayName,
    redirectUri: single("redirect_uri") ?? "",
    resource: single("resource") ?? "",
    scope: single("scope") ?? "",
  };

  const code = randomToken("code");

  state.codes.set(code, grant);
  state.lastGrant = grant;

  const back = new URL(grant.redirectUri);
  back.searchParams.set("code", code);
  back.searchParams.set("state", single("state") ?? "");
  back.searchParams.set("iss", `http://127.0.0.1:${localPort(state.server)}`);

  res.writeHead(302, { Location: back.href });
  res.end();
};

/** What the fake token endpoint answers for a grant it accepts. */
interface GrantedPair {
  readonly access_token: string;
  readonly expires_in: number;
  readonly refresh_token?: string;
  readonly scope: string;
  readonly token_type: "Bearer";
}

/** Mint the token pair an authorization code earns. Null when refused. */
const issueForCode = (state: FakeState, params: URLSearchParams): GrantedPair | null => {
  const grant = state.codes.get(params.get("code") ?? "");
  state.codes.delete(params.get("code") ?? "");

  if (
    grant === undefined ||
    !pkceOk(params.get("code_verifier") ?? "", grant.codeChallenge) ||
    params.get("redirect_uri") !== grant.redirectUri ||
    (params.get("resource") !== null && params.get("resource") !== grant.resource)
  ) {
    return null;
  }

  const access = randomToken("fake_at");

  const refreshToken = grant.scope.split(" ").includes("offline_access")
    ? randomToken("fake_rt")
    : null;

  state.issued.set(access, {
    accountId: grant.accountId,
    displayName: grant.displayName,
    expiresAt: Date.now() + 3_600_000,
    refreshToken,
    resource: grant.resource,
    scope: grant.scope,
  });

  if (refreshToken !== null) {
    state.refresh.set(refreshToken, access);
  }

  return {
    access_token: access,
    expires_in: 3600,
    scope: grant.scope,
    token_type: "Bearer",
    ...(refreshToken === null ? null : { refresh_token: refreshToken }),
  };
};

/** Rotate a refresh token once: the old pair dies with it. */
const issueForRefresh = (state: FakeState, params: URLSearchParams): GrantedPair | null => {
  const presented = params.get("refresh_token") ?? "";
  const access = state.refresh.get(presented);
  const current = access === undefined ? undefined : state.issued.get(access);

  if (access === undefined || current === undefined || current.refreshToken !== presented) {
    return null;
  }

  state.refresh.delete(presented);
  state.issued.delete(access);

  const next = randomToken("fake_at");
  const nextRefresh = randomToken("fake_rt");

  state.issued.set(next, {
    ...current,
    expiresAt: Date.now() + 3_600_000,
    refreshToken: nextRefresh,
  });
  state.refresh.set(nextRefresh, next);

  return {
    access_token: next,
    expires_in: 3600,
    refresh_token: nextRefresh,
    scope: current.scope,
    token_type: "Bearer",
  };
};

const handleToken = async (
  state: FakeState,
  req: IncomingMessage,
  res: ServerResponse,
  record: (params: Record<string, string>) => void,
): Promise<void> => {
  const form = await readBody(req);
  const params = Object.fromEntries(form.entries());
  record(params);

  if (params["grant_type"] === "authorization_code") {
    const answer = issueForCode(state, form);

    if (answer === null) {
      json(res, 400, { error: "invalid_grant" });
    } else {
      json(res, 200, answer);
    }

    return;
  }

  if (params["grant_type"] === "refresh_token") {
    const answer = issueForRefresh(state, form);

    if (answer === null) {
      json(res, 400, { error: "invalid_grant" });
    } else {
      json(res, 200, answer);
    }

    return;
  }

  json(res, 400, { error: "unsupported_grant_type" });
};

const handleAccount = async (
  state: FakeState,
  switches: FakeOuterSwitches,
  req: IncomingMessage,
  res: ServerResponse,
  record: (authorization: string | null) => void,
): Promise<void> => {
  const authorization = req.headers.authorization ?? null;
  record(authorization);

  if (switches.accountError) {
    json(res, 500, { error: "server_error" });

    return;
  }

  if (!switches.accountAllowed) {
    res.writeHead(401, {
      "Content-Type": "application/json",
      "WWW-Authenticate": 'Bearer error="invalid_token", scope="studio"',
    });
    res.end(JSON.stringify({ error: "invalid_token" }));

    return;
  }

  if (switches.accountThrottleSec !== null) {
    res.writeHead(429, {
      "Content-Type": "application/json",
      "Retry-After": String(switches.accountThrottleSec),
    });
    res.end(JSON.stringify({ error: "rate_limited" }));

    return;
  }

  if (switches.accountDelayMs > 0) {
    const waited = Promise.withResolvers<null>();
    setTimeout(() => waited.resolve(null), switches.accountDelayMs);
    await waited.promise;
  }

  const presented = authorization?.startsWith("Bearer ") === true ? authorization.slice(7) : "";
  const issued = state.issued.get(presented);

  if (
    issued === undefined ||
    switches.revoked.has(presented) ||
    issued.expiresAt <= Date.now() ||
    !issued.scope.split(" ").includes("studio")
  ) {
    res.writeHead(401, {
      "Content-Type": "application/json",
      "WWW-Authenticate": 'Bearer error="invalid_token", scope="studio"',
    });
    res.end(JSON.stringify({ error: "invalid_token" }));

    return;
  }

  json(res, 200, {
    account_id: issued.accountId,
    display_name: issued.displayName,
    expires_at: issued.expiresAt,
    plan: "test",
  });
};

const handleRevoke = async (
  state: FakeState,
  switches: FakeOuterSwitches,
  req: IncomingMessage,
  res: ServerResponse,
): Promise<void> => {
  const form = await readBody(req);
  const token = form.get("token") ?? "";
  const access = state.refresh.get(token);

  if (access === undefined) {
    switches.revoked.add(token);
    state.issued.delete(token);
  } else {
    state.refresh.delete(token);
    state.issued.delete(access);
  }

  json(res, 200, {});
};

export const startFakeOuter = async (options?: {
  readonly accountId?: string;
  readonly displayName?: string | null;
}): Promise<FakeOuter> => {
  const authorizeRequests: Record<string, string>[] = [];
  const tokenRequests: Record<string, string>[] = [];
  const accountRequests: { authorization: string | null }[] = [];

  const switches: FakeOuterSwitches = {
    accountAllowed: true,
    accountDelayMs: 0,
    accountError: false,
    accountThrottleSec: null,
    revoked: new Set(),
  };

  // The listener only runs on requests, after `state` below exists.
  const server = createServer((req: IncomingMessage, res: ServerResponse) => {
    void (async () => {
      const url = new URL(req.url ?? "/", "http://outer.test");

      if (req.method === "GET" && url.pathname === "/oauth/authorize") {
        authorizeRequests.push(Object.fromEntries(url.searchParams.entries()));
        handleAuthorize(state, switches, url.searchParams, res);

        return;
      }

      if (req.method === "POST" && url.pathname === "/oauth/token") {
        await handleToken(state, req, res, (params) => tokenRequests.push(params));

        return;
      }

      if (req.method === "GET" && url.pathname === "/oauth/account") {
        await handleAccount(state, switches, req, res, (authorization) =>
          accountRequests.push({ authorization }),
        );

        return;
      }

      if (req.method === "POST" && url.pathname === "/oauth/revoke") {
        await handleRevoke(state, switches, req, res);

        return;
      }

      res.writeHead(404, { "Content-Type": "text/plain" });
      res.end("not found");
    })().catch(() => {
      try {
        res.writeHead(500).end();
      } catch {
        // The socket is already gone.
      }
    });
  });

  const state: FakeState = {
    accountId: options?.accountId ?? "acct-test-1",
    codes: new Map(),
    displayName: options?.displayName ?? "Test Person",
    issued: new Map(),
    lastGrant: null,
    refresh: new Map(),
    server,
  };

  const listening = Promise.withResolvers<null>();
  state.server.listen(0, "127.0.0.1", () => listening.resolve(null));
  await listening.promise;

  return {
    accountRequests,
    authorizeRequests,
    close: async () => {
      const closed = Promise.withResolvers<null>();
      state.server.close((error) => {
        if (error) {
          closed.reject(error);
        } else {
          closed.resolve(null);
        }
      });
      await closed.promise;
    },
    lastGrant: () => state.lastGrant,
    switches,
    tokenRequests,
    url: `http://127.0.0.1:${localPort(state.server)}`,
  };
};
