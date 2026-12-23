import { execFileSync, execSync, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { createTestApp } from "void/testing";
import Ws from "ws";

import { startFakeOuter } from "../../../test/fake-outer.ts";

import type { JsonValue } from "areia/live";

/**
 * Where the proof runs: a Void test app with a fake Outer, or an
 * external server (Cello, Noite, workerd) named by `--target <url>`.
 * Restarting the test app recreates its storage, like a fleet reschedule
 * onto an empty disk: the worker is back at once, but projects and
 * documents are gone, so the proofs sign in again and reseed.
 *
 * Run flags, shared by run.ts, adversarial.ts, keystroke.ts and
 * agent-job.ts: `--target <url>` with the session cookie, the agent
 * secret and the account id to run as (`--session-cookie`,
 * `--agent-secret`, `--account-id`), or nothing for the local
 * fake-Outer run. `--kill-cmd`, `--start-cmd` and `--rss-cmd` shape the
 * external restarts; `--deploy-cmd` redeploys mid-run.
 */

export interface BackendFlags {
  readonly accountId?: string;
  readonly agentSecret?: string;
  readonly deployCmd?: string;
  readonly killCmd?: string;
  readonly port: number;
  readonly rssCmd?: string;
  readonly sessionCookie?: string;
  readonly startCmd?: string;
  readonly target?: string;
}

/** Read the shared flags out of `process.argv`. */
export const backendFlags = (port: number): BackendFlags => {
  const args = process.argv.slice(2);

  const valueOf = (flag: string): string | undefined => {
    const at = args.indexOf(flag);

    return at === -1 ? undefined : args[at + 1];
  };

  return {
    accountId: valueOf("--account-id"),
    agentSecret: valueOf("--agent-secret"),
    deployCmd: valueOf("--deploy-cmd"),
    killCmd: valueOf("--kill-cmd"),
    port,
    rssCmd: valueOf("--rss-cmd"),
    sessionCookie: valueOf("--session-cookie"),
    startCmd: valueOf("--start-cmd"),
    target: valueOf("--target"),
  };
};

export interface Backend {
  /** HTTP origin, no trailing slash: re-read after a restart, it moves. */
  readonly base: string;
  /** `host:port` for `ws://` URLs and raw TCP. */
  readonly wsHost: string;
  /** The account the agent calls run as. */
  readonly accountId: string;
  readonly tcpHost: string;
  readonly tcpPort: number;
  readonly remote: boolean;
  /** A session cookie header value for HTTP and socket upgrades. */
  cookie: () => Promise<string>;
  /** The agent secret for POST /agent. */
  agentSecret: () => Promise<string>;
  /** SIGKILL-equivalent: the process is dead when this resolves. */
  kill: () => Promise<void>;
  /** Start (again) and wait until the server answers. */
  boot: () => Promise<void>;
  /** Kill, boot, and report the downtime in milliseconds. */
  restart: () => Promise<number>;
  /** Whole-server RSS in KiB, or null when it cannot be measured. */
  rssKb: () => number | null;
  /** Final cleanup. */
  done: () => Promise<void>;
}

/** One agent call's answer: the value, or the refusing error. */
export type AgentAnswer = { value: JsonValue } | { error: string };

/** One agent call against a backend: POST /agent with the secret. */
export type AgentCall = (
  name: string,
  args: JsonValue,
  key?: string,
) => Promise<{ status: number; answer: AgentAnswer }>;

/** The agent endpoint as a proof sees it: secret auth, structured answers. */
export const makeAgentCall =
  (base: string, secret: string, accountId: string): AgentCall =>
  async (name: string, args: JsonValue, key?: string) => {
    const response = await fetch(`${base}/agent`, {
      body: JSON.stringify({
        account_id: accountId,
        args,
        key: key ?? `proof-${randomBytes(8).toString("hex")}`,
        name,
      }),
      headers: {
        authorization: `Bearer ${secret}`,
        "content-type": "application/json",
      },
      method: "POST",
    });

    // SAFETY: POST /agent answers `{ value }` or `{ error }` JSON on every
    // status; the shape is asserted where each check reads it.
    const answer = (await response.json()) as AgentAnswer;

    return { answer, status: response.status };
  };

/** Wait until `GET base/` answers, so a restarted server is really back. */
const waitReady = async (base: string, deadline: number = Date.now() + 60_000): Promise<void> => {
  try {
    const response = await fetch(`${base}/`);

    if (response.status < 500) {
      await response.arrayBuffer().catch(() => null);

      return;
    }
  } catch {
    // Not up yet.
  }

  if (Date.now() >= deadline) {
    throw new Error(`target never came back: ${base}`);
  }

  await sleep(500);
  await waitReady(base, deadline);
};

const sh = (cmd: string): void => {
  execSync(cmd, { shell: "/bin/sh", stdio: "ignore", timeout: 120_000 });
};

const parseRssKb = (text: string): number | null => {
  const match = /(?<value>[\d.]+)\s*(?<unit>[KMGT]?i?B)?/iu.exec(text.trim());

  if (match?.groups?.value === undefined) {
    return null;
  }

  const value = Number(match.groups.value);

  if (!Number.isFinite(value)) {
    return null;
  }

  switch ((match.groups.unit ?? "").toUpperCase()) {
    case "":
    case "B": {
      return Math.round(value / 1024);
    }

    case "K":
    case "KB":
    case "KIB": {
      return Math.round(value);
    }

    case "M":
    case "MB":
    case "MIB": {
      return Math.round(value * 1024);
    }

    case "G":
    case "GB":
    case "GIB": {
      return Math.round(value * 1024 * 1024);
    }

    default: {
      return null;
    }
  }
};

/**
 * A browser-tab socket for Node: the `ws` client with the session cookie
 * and Origin a browser would send, for the StudioClient seam. Events are
 * real DOM events carrying what the server sent, so the client cannot
 * tell the facade from a tab.
 */
export const authedSocket =
  (cookie: string, origin: string): ((url: string) => WebSocket) =>
  (url): WebSocket => {
    const raw = new Ws(url, { headers: { cookie, origin } });
    const wrapped = new Map<EventListenerOrEventListenerObject, (...args: unknown[]) => void>();

    const socket: WebSocket = {
      // Server-side hibernation hooks from the workers runtime: a proof
      // client never serves a socket, so these stay inert.
      accept: (): void => undefined,
      serializeAttachment: (): void => undefined,
      deserializeAttachment: (): null => null,
      addEventListener: (
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | AddEventListenerOptions,
      ): void => {
        const forward = (...args: unknown[]): void => {
          let event: Event;

          if (type === "message") {
            const [data] = args;

            event = new MessageEvent(type, { data: String(data) });
          } else if (type === "close") {
            const [code, reason] = args;

            event = new CloseEvent(type, {
              // eslint-disable-next-line anti-slop/no-runtime-typeof -- this IS the boundary parse: the ws emitter hands untyped args, and the CloseEvent below is the validated domain value.
              code: typeof code === "number" ? code : 1005,
              // eslint-disable-next-line anti-slop/no-runtime-typeof -- this IS the boundary parse: the ws emitter hands untyped args, and the CloseEvent below is the validated domain value.
              reason: typeof reason === "string" ? reason : "",
            });
          } else {
            event = new Event(type);
          }

          if ("handleEvent" in listener) {
            listener.handleEvent(event);
          } else {
            listener.call(socket, event);
          }
        };

        wrapped.set(listener, forward);
        void options;

        if (type === "open" || type === "message" || type === "close" || type === "error") {
          raw.on(type, forward);
        }
      },
      binaryType: "arraybuffer",
      bufferedAmount: 0,
      close: (code?: number, reason?: string): void => {
        raw.close(code, reason);
      },
      CLOSED: 3,
      CLOSING: 2,
      CONNECTING: 0,
      dispatchEvent: (): boolean => true,
      extensions: "",
      OPEN: 1,
      onclose: null,
      onerror: null,
      onmessage: null,
      onopen: null,
      protocol: "",
      get readyState(): 0 | 1 | 2 | 3 {
        if (raw.readyState === Ws.OPEN) {
          return 1;
        }

        if (raw.readyState === Ws.CLOSING) {
          return 2;
        }

        if (raw.readyState === Ws.CLOSED) {
          return 3;
        }

        return 0;
      },
      removeEventListener: (
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | EventListenerOptions,
      ): void => {
        const forward = wrapped.get(listener);

        if (forward !== undefined) {
          wrapped.delete(listener);
          void options;
          raw.off(type, forward);
        }
      },
      send: (data: string): void => {
        raw.send(data);
      },
      url,
    };

    return socket;
  };

/** Merge the cookies a response sets into the jar, browser-style. */
const jarOf = (response: Response, jar: string[]): string[] => {
  const names = new Map(jar.map((cookie) => [cookie.split("=")[0], cookie] as const));

  for (const set of response.headers.getSetCookie()) {
    names.set(set.split(";")[0]?.split("=")[0] ?? "", set.split(";")[0] ?? "");
  }

  return [...names.values()].filter((cookie) => cookie !== "");
};

/** The agent secret the local backend and the proofs share. */
const LOCAL_SECRET = "test-agent-secret-32-chars-minimum-ok";

/** The signed-in session a backend reuses until the worker restarts. */
interface SessionJar {
  cookie: string;
  url: string;
}

/** The local backend: a Void test app with a fake Outer. */
const testingBackend = async (): Promise<Backend> => {
  const outer = await startFakeOuter();
  const editorDir = path.join(import.meta.dirname, "..", "..", "..");

  // A plain production build: the proofs sign in like everyone else.
  const built = spawnSync("node_modules/.bin/vp", ["build"], {
    cwd: editorDir,
    encoding: "utf-8",
  });

  if (built.status !== 0) {
    await outer.close();
    throw new Error(`vp build failed: ${built.stderr.slice(0, 500)}`);
  }

  const app = await createTestApp({
    root: editorDir,
    vars: { OUTER_URL: outer.url, STUDIO_SECRET: LOCAL_SECRET },
  });

  let jar: SessionJar = { cookie: "", url: "" };

  /** Sign the fake account in through the worker: the token cookie. */
  const cookie = async (): Promise<string> => {
    if (jar.url === app.url.href && jar.cookie !== "") {
      return jar.cookie;
    }

    let cookies: string[] = [];
    const start = await app.fetch("/auth/sign-in?next=/", { redirect: "manual" });
    cookies = jarOf(start, cookies);

    const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

    const callback = await app.fetch(approval.headers.get("location") ?? "", {
      headers: { cookie: cookies.join("; ") },
      redirect: "manual",
    });

    if (callback.status !== 302) {
      throw new Error(`sign-in through the fake Outer answered ${callback.status}`);
    }

    const session = jarOf(callback, cookies).join("; ");
    jar = { cookie: session, url: app.url.href };

    return session;
  };

  const urlOf = (): URL => new URL(app.url.href);

  return {
    accountId: "acct-test-1",
    agentSecret: () => Promise.resolve(LOCAL_SECRET),
    get base(): string {
      return app.url.href.replace(/\/+$/u, "");
    },
    boot: () => waitReady(app.url.href),
    cookie,
    done: async (): Promise<void> => {
      await app[Symbol.asyncDispose]();
      await outer.close();
    },
    kill: async (): Promise<void> => {
      // A restart recreates storage, like a fleet reschedule onto an
      // empty disk: projects and documents die with the old worker.
      jar = { cookie: "", url: "" };
      await app.reset();
    },
    get tcpHost(): string {
      return urlOf().hostname;
    },
    get tcpPort(): number {
      return Number(urlOf().port);
    },
    remote: false,
    restart: async (): Promise<number> => {
      const down = Date.now();
      await app.reset();
      jar = { cookie: "", url: "" };
      await waitReady(app.url.href);

      return Date.now() - down;
    },
    rssKb: () => null,
    get wsHost(): string {
      const url = urlOf();

      return `${url.hostname}:${url.port}`;
    },
  };
};

/** Default port for a target URL without one. */
const defaultPortOf = (parsed: URL): number => {
  if (parsed.port !== "") {
    return Number(parsed.port);
  }

  if (parsed.protocol === "https:") {
    return 443;
  }

  return 80;
};

/** The --target backend: kill/boot/rss are shell commands or absent. */
const remoteBackend = (
  target: string,
  sessionCookie: string,
  secret: string,
  accountId: string,
  killCmd: string | undefined,
  startCmd: string | undefined,
  rssCmd: string | undefined,
): Backend => {
  const base = target.endsWith("/") ? target.slice(0, -1) : target;
  const parsed = new URL(base);
  const tcpPort = defaultPortOf(parsed);

  const kill = (): Promise<void> => {
    if (killCmd === undefined) {
      throw new Error("this check needs --kill-cmd on a --target run");
    }

    sh(killCmd);

    return Promise.resolve();
  };

  const boot = async (): Promise<void> => {
    if (startCmd !== undefined) {
      sh(startCmd);
    }

    await waitReady(base);
  };

  const restart = async (): Promise<number> => {
    if (killCmd === undefined) {
      throw new Error("the kill run needs --kill-cmd on a --target run");
    }

    const down = Date.now();
    sh(killCmd);

    if (startCmd !== undefined) {
      sh(startCmd);
    }

    await waitReady(base);

    return Date.now() - down;
  };

  const rssKb = (): number | null => {
    if (rssCmd === undefined) {
      return null;
    }

    try {
      const out = execFileSync("/bin/sh", ["-c", rssCmd], {
        encoding: "utf-8",
        timeout: 30_000,
      });

      return parseRssKb(out);
    } catch {
      return null;
    }
  };

  return {
    accountId,
    agentSecret: () => Promise.resolve(secret),
    base,
    boot,
    cookie: () => Promise.resolve(sessionCookie),
    done: (): Promise<void> => Promise.resolve(),
    kill,
    remote: true,
    restart,
    rssKb,
    tcpHost: parsed.hostname,
    tcpPort,
    wsHost: `${parsed.hostname}:${tcpPort}`,
  };
};

/**
 * Build the backend from the shared flags. Local runs the Void test app
 * with a fake Outer (no flags needed); --target drives a deployed worker
 * with the session cookie, agent secret and account id to run as.
 */
export const resolveBackend = async (flags: BackendFlags): Promise<Backend> => {
  if (flags.target === undefined) {
    return await testingBackend();
  }

  if (
    flags.sessionCookie === undefined ||
    flags.agentSecret === undefined ||
    flags.accountId === undefined
  ) {
    throw new Error("--target needs --session-cookie, --agent-secret and --account-id to run as");
  }

  return remoteBackend(
    flags.target,
    flags.sessionCookie,
    flags.agentSecret,
    flags.accountId,
    flags.killCmd,
    flags.startCmd,
    flags.rssCmd,
  );
};
