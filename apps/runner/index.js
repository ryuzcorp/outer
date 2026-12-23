import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";

// The studio_exec runner: each WebSocket is one run in its own Durable
// Object. Outer sends `{code, cpuMs}`; the program's `await studio.<name>`
// calls come back as `{id, name, args}` for Outer to perform against
// Studio, answered with `{id, value}` or `{id, error}`; the run ends with
// `{done: {value|error, logs}}` and a close. No network in the loaded
// worker (`globalOutbound: null`): the only way out is a studio call.

// What `await studio.<name>(...)` may name, in the order Outer documents.
// `then` is absent on purpose (see below); anything else answers with an
// error that lists these, so the agent can act on it.
const NAMES = [
  "projects",
  "createProject",
  "canvas",
  "files",
  "read",
  "write",
  "edit",
  "update",
  "screenshot",
];

// Caps inside the runner (Outer re-checks every byte: these only fail
// fast with a clear message). Logs and results share Outer's 256 KiB run
// budget, so the runner stops well below it.
const MAX_CODE_BYTES = 64 * 1024;
const MAX_LOG_ENTRIES = 200;
const MAX_LOG_CHARS = 2000;
const MAX_RESULT_BYTES = 200 * 1024;
const MAX_CPU_MS = 1000;
const MAX_IN_FLIGHT = 16;

// One printed log line: strings as-is, everything else as compact JSON,
// never throwing (a log argument must not break the run it logs). Runs
// inside the loaded worker (embedded below), so it takes no outer scope.
const printArg = (value) => {
  if (typeof value === "string") {
    return value;
  }
  try {
    const text = JSON.stringify(value);
    return text === undefined ? String(value) : text;
  } catch {
    try {
      return String(value);
    } catch {
      return "[unprintable]";
    }
  }
};

// The program's worker: built per run from the helpers above (same source,
// no drift) plus the studio object, which reaches back over the socket
// through the API binding. `program.js` holds the agent's code. The
// expression form wraps the agent's code in `((studio) => (...))` so a
// whole-program arrow sees `studio` as a free variable; `wrapped` tells
// the worker to call the wrapper's answer once (a one-arg arrow shadows
// the wrapper's binding and works either way).
const mainSource = (wrapped) => `import { WorkerEntrypoint } from "cloudflare:workers";
const shapeIsWrapped = ${wrapped ? "true" : "false"};
const NAMES = ${JSON.stringify(NAMES)};
const printArg = ${printArg.toString()};
const MAX_LOG_ENTRIES = ${MAX_LOG_ENTRIES};
const MAX_LOG_CHARS = ${MAX_LOG_CHARS};
const MAX_RESULT_BYTES = ${MAX_RESULT_BYTES};
export default class extends WorkerEntrypoint {
  async run() {
    const api = this.env.API;
    const logs = [];
    const print = (...args) => {
      if (logs.length >= MAX_LOG_ENTRIES) return;
      logs.push(args.map(printArg).join(" ").slice(0, MAX_LOG_CHARS));
    };
    // The agent's console, captured per run and returned with the result.
    for (const level of ["log", "info", "warn", "error", "debug"]) console[level] = print;
    const studio = new Proxy(Object.create(null), {
      get(_, name) {
        // Never thenable: awaiting the studio object itself must not
        // call into a program trap.
        if (typeof name !== "string" || name === "then") return undefined;
        if (!NAMES.includes(name)) {
          return async () => {
            throw new Error(\`unknown studio call \${JSON.stringify(name)}; known: \${NAMES.join(", ")}\`);
          };
        }
        const method = name;
        return async (...args) => {
          let text;
          try {
            text = JSON.stringify(args);
          } catch {
            throw new Error(\`studio call \${method} takes JSON arguments only\`);
          }
          if (text === undefined || text.length > MAX_RESULT_BYTES) {
            throw new Error(\`studio call \${method} takes JSON arguments only, within \${MAX_RESULT_BYTES} bytes\`);
          }
          let reply;
          try {
            reply = JSON.parse(await api.call(method, text));
          } catch (error) {
            throw new Error(\`studio call \${method} failed: \${error?.message ?? error}\`);
          }
          if (reply === null || typeof reply !== "object" || typeof reply.id !== "number") {
            throw new Error(\`studio call \${method} answered garbage; try again\`);
          }
          if (reply.error !== undefined) throw new Error(String(reply.error));
          return reply.value;
        };
      },
    });
    try {
      const user = (await import("./program.js")).default;
      let value = typeof user === "function" ? await user(studio) : await user;
      // The expression form wraps the program so studio is in scope (see
      // the wrapper below): a whole-program arrow arrives as a function
      // the wrapper returned, so call it once with the studio object.
      if (typeof value === "function" && shapeIsWrapped) value = await value(studio);
      // JSON semantics: a program that ends without a return answers null
      // (its studio calls already happened). A top-level function or
      // symbol has no JSON form; BigInts and cycles throw below. Anything
      // nested follows JSON.stringify silently.
      if (typeof value === "function" || typeof value === "symbol") {
        return JSON.stringify({
          error: "the result is a function or symbol, which has no JSON form; return a JSON value instead",
          logs,
        });
      }
      let text;
      try {
        text = JSON.stringify(value);
      } catch {
        return JSON.stringify({
          error: "the result cannot leave the sandbox; return JSON values only",
          logs,
        });
      }
      if (text === undefined) text = "null";
      if (text.length > MAX_RESULT_BYTES) {
        return JSON.stringify({
          error: \`the result is \${text.length} bytes, over the \${MAX_RESULT_BYTES} byte cap; return less\`,
          logs,
        });
      }
      return JSON.stringify({ value: JSON.parse(text), logs });
    } catch (error) {
      return JSON.stringify({ error: String(error?.stack ?? error), logs });
    }
  }
}`;

// The host side of a run: `Bridge` hands the worker's `call` export to
// the loaded worker's env so the program can reach back over the socket.
export class Bridge extends WorkerEntrypoint {
  call(name, args) {
    const { run } = this.ctx.props;
    return this.env.RUN.get(this.env.RUN.idFromString(run)).call(name, args);
  }
}

export class Run extends DurableObject {
  pending = new Map();
  nextId = 1;
  started = false;
  closed = false;
  ws = null;

  fetch(_req) {
    const { 0: client, 1: server } = new WebSocketPair();
    server.accept();
    this.ws = server;
    server.addEventListener("message", (event) => this.onMessage(event));
    // A closed socket ends the run: outstanding studio calls fail into
    // the program (which usually ends it), and the loaded worker is
    // dropped with this object. The CPU limit stays the backstop for a
    // program that catches the failure and spins.
    server.addEventListener("close", () => {
      this.closed = true;
      for (const [, reply] of this.pending) {
        reply(new Error("the run ended: the connection closed"));
      }
      this.pending.clear();
      this.ws = null;
    });
    return new Response(null, { status: 101, webSocket: client });
  }

  onMessage(event) {
    let message;
    try {
      message = JSON.parse(event.data);
    } catch {
      return;
    }
    if (message === null || typeof message !== "object") {
      return;
    }
    if (message.code !== undefined) {
      this.start(message);
      return;
    }
    // A studio answer: the raw text goes back to the program, which
    // validates it. Unknown ids are late answers to a closed run.
    if (typeof message.id !== "number") {
      return;
    }
    const reply = this.pending.get(message.id);
    if (reply === undefined) {
      return;
    }
    this.pending.delete(message.id);
    reply(event.data);
  }

  // One `await studio.<name>(...)` from the program: `args` is already a
  // JSON string (cloneable across the isolate boundary), and the promise
  // resolves with the raw reply text for the program to validate.
  call(name, args) {
    if (this.closed) {
      return Promise.reject(new Error("the run ended: the connection closed"));
    }
    if (this.pending.size >= MAX_IN_FLIGHT) {
      return Promise.reject(
        new Error("too many studio calls in flight; await them before starting more"),
      );
    }
    if (typeof args !== "string" || args.length > MAX_RESULT_BYTES) {
      return Promise.reject(new Error(`studio call ${name} takes JSON arguments only`));
    }
    const id = this.nextId;
    this.nextId += 1;
    return new Promise((resolve, reject) => {
      this.pending.set(id, (reply) => {
        if (reply instanceof Error) {
          reject(reply);
        } else {
          resolve(reply);
        }
      });
      try {
        this.ws.send(JSON.stringify({ id, name, args: JSON.parse(args) }));
      } catch (error) {
        this.pending.delete(id);
        reject(error instanceof Error ? error : new Error(String(error)));
      }
    });
  }

  async start({ code, cpuMs, form }) {
    // One run per object: a second opener is a bug, not a second run.
    if (this.started) {
      return;
    }
    this.started = true;
    const done = await this.run(code, cpuMs, form);
    try {
      this.ws?.send(JSON.stringify({ done }));
    } catch {
      // The socket is gone; the run is over either way.
    }
    try {
      this.ws?.close(1000);
    } catch {
      // Already closed.
    }
  }

  // Load the worker with `program` as the agent's module and run it.
  // Outer validated the program with a real parser and named its form
  // before dialing, so a loader refusal here is unexpected: one plain
  // sentence, never a hang.
  async attempt(cpu, program, wrapped) {
    let out;
    try {
      const worker = this.env.LOADER.load({
        compatibilityDate: "2026-09-01",
        mainModule: "main.js",
        modules: { "main.js": mainSource(wrapped), "program.js": program },
        globalOutbound: null,
        limits: { cpuMs: cpu },
        env: {
          API: this.ctx.exports.Bridge({ props: { run: this.ctx.id.toString() } }),
        },
      });
      out = JSON.parse(await worker.getEntrypoint().run());
    } catch (error) {
      return { error: String(error?.stack ?? error) };
    }
    if (
      out !== null &&
      typeof out === "object" &&
      typeof out.error === "string" &&
      out.error.includes('No such module "program.js"')
    ) {
      return { error: "the program failed to load in the runner; try again" };
    }
    return out;
  }

  async run(code, cpuMs, form) {
    if (typeof code !== "string" || code.length === 0 || code.length > MAX_CODE_BYTES) {
      return { error: "the program must be 1 to 65536 characters of plain JavaScript" };
    }
    if (form !== "expression" && form !== "statements") {
      return { error: "the run needs a form of expression or statements" };
    }
    const cpu = Math.min(MAX_CPU_MS, Math.max(1, Number.isFinite(cpuMs) ? Math.floor(cpuMs) : 200));
    // Outer parses the program before dialing and sends its form: a
    // single expression goes in as the module's default export (called
    // with the studio object when it is a function, so a whole-program
    // arrow works); statements go in as the body of an async function.
    // The statements wrapper sits on the agent's first line, so
    // program.js line numbers are the agent's own, with no rewriting.
    const program =
      form === "expression"
        ? `export default (async (studio) => (${code}\n))`
        : `export default async (studio) => {${code}\n}`;
    const out = await this.attempt(cpu, program, form === "expression");
    if (typeof out !== "object" || out === null) {
      return { error: "the run produced no answer; try again" };
    }
    const logs = Array.isArray(out.logs) ? out.logs.filter((line) => typeof line === "string") : [];
    if (out.error !== undefined) {
      return { error: String(out.error), logs };
    }
    return { value: out.value ?? null, logs };
  }
}

export default {
  fetch(req, env) {
    if (req.headers.get("upgrade") !== "websocket") {
      return new Response("runner", { status: 200 });
    }
    // A fresh object per connection: one run each, never shared.
    return env.RUN.get(env.RUN.newUniqueId()).fetch(req);
  },
};
