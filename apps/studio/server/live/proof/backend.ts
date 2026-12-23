import { execFileSync, execSync, spawn } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { stripVTControlCharacters } from "node:util";

/**
 * Where the proof runs: either a `vp preview` child on a local port, or an
 * external server (Cello, Noite, workerd) named by `--target <url>`.
 * Killing and restarting the external server is a shell hook, for example
 * `docker kill -s KILL <container>` then `docker start <container>`.
 *
 * Run flags, shared by run.ts, adversarial.ts and agent-job.ts:
 * `--target <url> [--setup-token <tok>] [--kill-cmd <sh>] [--start-cmd <sh>]
 * [--rss-cmd <sh>]`. Without `--target` the harness spawns `vp preview`
 * exactly as before. With `--target`, `--setup-token` must name the token
 * the server's proof build baked in, and the kill checks need `--kill-cmd`
 * (and `--start-cmd` when the harness must bring the server back).
 */

export interface BackendFlags {
  readonly killCmd?: string;
  readonly port: number;
  readonly rssCmd?: string;
  readonly setupToken?: string;
  readonly startCmd?: string;
  readonly target?: string;
}

/** Read the shared flags out of `process.argv`. Local preview port stays. */
export const backendFlags = (port: number): BackendFlags => {
  const args = process.argv.slice(2);

  const valueOf = (flag: string): string | undefined => {
    const at = args.indexOf(flag);

    return at === -1 ? undefined : args[at + 1];
  };

  return {
    killCmd: valueOf("--kill-cmd"),
    port,
    rssCmd: valueOf("--rss-cmd"),
    setupToken: valueOf("--setup-token") ?? process.env.VITE_STUDIO_SETUP_TOKEN,
    startCmd: valueOf("--start-cmd"),
    target: valueOf("--target"),
  };
};

export interface Backend {
  /** HTTP origin, no trailing slash. */
  readonly base: string;
  /** `host:port` for `ws://` URLs and raw TCP. */
  readonly wsHost: string;
  readonly tcpHost: string;
  readonly tcpPort: number;
  readonly remote: boolean;
  readonly setupToken: string;
  /** SIGKILL-equivalent: the process is dead when this resolves. */
  kill: () => Promise<void>;
  /** Start (again) and wait until the server answers. */
  boot: () => Promise<void>;
  /** Kill, boot, and report the downtime in milliseconds. */
  restart: () => Promise<number>;
  /** Whole-server RSS in KiB, or null when it cannot be measured. */
  rssKb: () => number | null;
  /** Final cleanup: kills the spawned preview, nothing for a target. */
  done: () => void;
}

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

/** RSS of a process and every descendant: the `vp` CLI alone is not the server. */
const treeRssKb = (pid: number | undefined): number | null => {
  if (pid === undefined) {
    return null;
  }

  try {
    const out = execFileSync("ps", ["-o", "pid=,ppid=,rss=", "-e"], {
      encoding: "utf-8",
    });

    const rows = out
      .split("\n")
      .map((line) => line.trim().split(/\s+/u).map(Number))
      .filter(
        (row): row is [number, number, number] => row.length === 3 && row.every(Number.isFinite),
      );

    const children = new Map<number, number[]>();

    for (const [child, parent] of rows) {
      children.set(parent, [...(children.get(parent) ?? []), child]);
    }

    let total = 0;
    const queue = [pid];
    const seen = new Set(queue);

    for (const current of queue) {
      const row = rows.find(([id]) => id === current);

      if (row !== undefined) {
        total += row[2];
      }

      for (const child of children.get(current) ?? []) {
        if (!seen.has(child)) {
          seen.add(child);
          queue.push(child);
        }
      }
    }

    return total;
  } catch {
    return null;
  }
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

class LocalBackend implements Backend {
  readonly base: string;
  readonly remote = false;
  readonly setupToken: string;
  readonly tcpHost = "localhost";
  readonly wsHost: string;

  private child: ChildProcess | null = null;
  private readonly port: number;

  constructor(port: number, setupToken: string | undefined, fallbackToken: string) {
    this.port = port;
    this.base = `http://localhost:${port}`;
    this.wsHost = `localhost:${port}`;
    this.setupToken = setupToken ?? fallbackToken;
  }

  get tcpPort(): number {
    return this.port;
  }

  async kill(): Promise<void> {
    const { child } = this;

    if (child?.pid === undefined) {
      return;
    }

    try {
      process.kill(-child.pid, "SIGKILL");
    } catch {
      // Already gone.
    }

    const exited = Promise.withResolvers<undefined>();
    child.on("exit", () => exited.resolve(undefined));
    setTimeout(() => exited.resolve(undefined), 5000).unref();
    await exited.promise;
    this.child = null;
  }

  async boot(): Promise<void> {
    const editorDir = path.join(import.meta.dirname, "..", "..", "..");
    const gate = Promise.withResolvers<{ child: ChildProcess; url: string }>();

    const child = spawn("node_modules/.bin/vp", ["preview", "--port", String(this.port)], {
      cwd: editorDir,
      detached: true,
      stdio: ["ignore", "pipe", "pipe"],
    });

    child.stdout?.on("data", (chunk: Buffer) => {
      for (const part of stripVTControlCharacters(chunk.toString()).split("\n")) {
        const url = /http:\/\/localhost:\d+\//u.exec(part)?.[0];

        if (url !== undefined) {
          gate.resolve({ child, url });

          return;
        }
      }
    });
    child.stderr?.resume();
    child.on("error", (error) => gate.reject(error));
    setTimeout(() => gate.reject(new Error("preview never came up")), 60_000).unref();

    const started = await gate.promise;
    this.child = started.child;
  }

  async restart(): Promise<number> {
    const down = Date.now();
    await this.kill();
    await this.boot();

    return Date.now() - down;
  }

  rssKb(): number | null {
    return treeRssKb(this.child?.pid);
  }

  done(): void {
    if (this.child?.pid !== undefined) {
      try {
        process.kill(-this.child.pid, "SIGKILL");
      } catch {
        // Already gone.
      }
    }

    this.child = null;
  }
}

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
  setupToken: string,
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
    base,
    boot,
    done: (): void => undefined,
    kill,
    remote: true,
    restart,
    rssKb,
    setupToken,
    tcpHost: parsed.hostname,
    tcpPort,
    wsHost: `${parsed.hostname}:${tcpPort}`,
  };
};

/** Build the backend from the shared flags. Local spawns `vp preview`. */
export const resolveBackend = (flags: BackendFlags, fallbackToken: string): Backend => {
  if (flags.target === undefined) {
    return new LocalBackend(flags.port, flags.setupToken, fallbackToken);
  }

  if (flags.setupToken === undefined || flags.setupToken === "") {
    throw new Error("--target needs --setup-token (or VITE_STUDIO_SETUP_TOKEN)");
  }

  return remoteBackend(flags.target, flags.setupToken, flags.killCmd, flags.startCmd, flags.rssCmd);
};
