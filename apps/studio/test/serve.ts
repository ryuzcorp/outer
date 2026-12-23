import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { promisify, stripVTControlCharacters } from "node:util";

const execute = promisify(execFile);

// Vitest's variables would turn a child's production build into a test one.
const { NODE_ENV: _, VITEST: __, ...baseEnv } = process.env;

/** Run a command to its end; a failure throws with its output. */
export const run = async (
  command: string,
  args: string[],
  cwd?: string,
  env: NodeJS.ProcessEnv = baseEnv,
): Promise<string> => {
  const { stdout } = await execute(command, args, {
    cwd,
    env,
    maxBuffer: 16 * 1024 * 1024,
  });

  return stdout;
};

export interface Served {
  /** Ends the server and its children at once, like a crash. */
  readonly kill: () => void;
  readonly stop: () => void;
  readonly url: string;
}

/**
 * Two `vp build` runs in one directory corrupt dist, and test files build
 * in parallel: serialize builders per directory across processes, so a
 * second builder waits instead of failing the first one's test. A lock
 * older than ten minutes (or whose holder died) is stale and stolen.
 */
const withBuildLock = async <T>(cwd: string, build: () => Promise<T>): Promise<T> => {
  const lock = path.join(
    tmpdir(),
    `areia-build-${createHash("sha1").update(cwd).digest("hex")}.lock`,
  );

  // Retries recurse: each round must see the last round's steal or wait.
  const acquire = async (deadline: number): Promise<void> => {
    try {
      await mkdir(lock);
    } catch {
      const holder = await readHolder(lock);

      if (holder === null || holder < Date.now() - 10 * 60_000) {
        await rm(lock, { force: true, recursive: true });
      } else if (Date.now() > deadline) {
        throw new Error(`the build of ${cwd} stayed locked past ten minutes`);
      } else {
        await sleep(500);
      }

      await acquire(deadline);
    }
  };

  await acquire(Date.now() + 10 * 60_000);
  await writeFile(path.join(lock, "pid"), String(process.pid));

  try {
    return await build();
  } finally {
    await rm(lock, { force: true, recursive: true });
  }
};

/** When the lock's holder started it, or null when unreadable or stale. */
const readHolder = async (lock: string): Promise<number | null> => {
  try {
    const { mtimeMs } = await stat(lock);
    const pid = Number(await readFile(path.join(lock, "pid"), "utf-8"));

    if (!Number.isInteger(pid)) {
      return null;
    }

    try {
      process.kill(pid, 0);
    } catch {
      return null;
    }

    return mtimeMs;
  } catch {
    return null;
  }
};

/** Serve the last build of the Vite+ app in `cwd`. */
export const serve = async (
  cwd: string,
  port: number,
  env: NodeJS.ProcessEnv = baseEnv,
): Promise<Served> => {
  const vp = path.join(cwd, "node_modules/.bin/vp");

  // `vp` starts a child of its own; a process group lets us stop both.
  const server = spawn(vp, ["preview", "--port", String(port)], {
    cwd,
    detached: true,
    env,
  });

  for await (const line of createInterface(server.stdout)) {
    const url = /http:\/\/localhost:\d+\//u.exec(stripVTControlCharacters(line))?.[0];

    if (url) {
      // No trailing slash: callers append paths, and a double slash
      // misses every route.
      return {
        kill: () => process.kill(-(server.pid ?? 0), "SIGKILL"),
        stop: () => process.kill(-(server.pid ?? 0)),
        url: url.replace(/\/$/u, ""),
      };
    }
  }

  throw new Error(`the preview of ${cwd} stopped before it was ready`);
};

/** The environment a test build runs in, minus dropped keys. */
const buildEnv = (extraEnv: Record<string, string | undefined>): NodeJS.ProcessEnv => {
  const dropped = new Set(
    Object.entries(extraEnv)
      .filter(([, value]) => value === undefined)
      .map(([key]) => key),
  );

  const env: NodeJS.ProcessEnv = {};

  for (const [key, value] of Object.entries({ ...baseEnv, ...extraEnv })) {
    if (value !== undefined && !dropped.has(key)) {
      env[key] = value;
    }
  }

  return env;
};

/** Build the app's production worker under the cross-process build lock. */
export const buildApp = async (
  cwd: string,
  extraEnv: Record<string, string | undefined> = {},
): Promise<void> => {
  await withBuildLock(cwd, () =>
    run(path.join(cwd, "node_modules/.bin/vp"), ["build"], cwd, buildEnv(extraEnv)),
  );
};

/**
 * Build the Vite+ app in `cwd` and serve the result, like production.
 * `extraEnv` tweaks the build environment: a key set to undefined drops
 * it, so a test can build without a token the ambient shell carries.
 */
export const buildAndServe = async (
  cwd: string,
  port: number,
  extraEnv: Record<string, string | undefined> = {},
): Promise<Served> => {
  const env = buildEnv(extraEnv);

  await buildApp(cwd, extraEnv);

  return await serve(cwd, port, env);
};
