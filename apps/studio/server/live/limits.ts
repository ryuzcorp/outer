/**
 * Every bound the live server enforces. A slow or silent client must not
 * block others, and one wild project must not eat the server.
 */

/** A project holds at most this many files: room for 1,000 artboard files and more shared ones. */
export const MAX_FILES = 2000;

/** One file holds at most this many bytes of UTF-8. */
export const MAX_FILE_SIZE = 256 * 1024;

/** A project holds at most this many bytes across its files: 1,000 artboard files fit with room to spare. */
export const MAX_PROJECT_SIZE = 16 * 1024 * 1024;

/**
 * A project's whole coded document holds at most this many bytes: visible
 * content is already capped above, so what remains past this is tombstones
 * and refused-update residue. Past it the room snapshots, and while still
 * past it refuses updates that grow the document but always allows
 * deletions that shrink it, so a normal project can never lock itself.
 */
export const MAX_ENCODED_BYTES = 32 * 1024 * 1024;

/** One incoming WebSocket message or MCP call holds at most this many bytes. */
export const MAX_MESSAGE_BYTES = 512 * 1024;

/** One update carries at most this many bytes once decoded. */
export const MAX_UPDATE_BYTES = 512 * 1024;

/** An agent call carries at most this many canvas ops. */
export const MAX_CANVAS_OPS = 200;

/** A connection sends at most this many updates per second, sustained. */
export const RATE_PER_SECOND = 30;

/** ...with bursts up to this many. */
export const RATE_BURST = 100;

/** A slow connection buffers at most this many events before it is dropped. */
export const MAX_PENDING_EVENTS = 500;

/**
 * One MCP or setup request body holds at most this many bytes: an old/new
 * pair at the file bound plus envelope fits, a dump does not. The route
 * refuses past it before parsing.
 */
export const MAX_MCP_BODY_BYTES = 1_048_576;

/** One project setup or rotation body holds at most this many bytes. */
export const MAX_PROJECT_BODY_BYTES = 4096;

/** MCP calls per minute and account. */
export const MAX_MCP_CALLS_PER_MINUTE = 600;

/** Bad bearer tokens per minute per client address, before the address is refused without asking Outer. */
export const MAX_MCP_BAD_PER_MINUTE = 30;

/**
 * One WebSocket frame holds at most this many characters: base64 inflates a
 * 512 KB update past 700 KB, so this bounds JSON parsing without refusing
 * honest sync traffic.
 */
export const MAX_WIRE_BYTES = 1_048_576;

/** A screenshot waits at most this long for an open editor tab. */
export const SHOT_TIMEOUT_MS = 15_000;

/**
 * One screenshot draws this many tokens from the project budget: a PNG
 * encode burns the room's thread like a bulk edit, and without a cost a
 * token holder could hold every provider tab at full encode load.
 */
export const SHOT_TOKENS = 16;

/** A screenshot answer holds at most this many base64 characters. */
export const MAX_PNG_BYTES = 1_048_576;

/** A screenshot is at most this many pixels on a side. */
export const MAX_SHOT_DIMENSION = 4096;

/**
 * How often the file store snapshots a busy project's document.
 */
export const SNAPSHOT_EVERY = 50;

/** Idempotent agent answers one project keeps, everywhere: enough for a retry storm, too small to hold files. */
export const MAX_IDEMPOTENT_ANSWERS = 200;

/** One storage value holds at most this many characters: Cello and workerd cap a value near 2 MB. */
export const MAX_STORE_VALUE_CHARS = 2_000_000;

/** Presence older than this without a heartbeat counts as gone. */
export const PRESENCE_TTL_MS = 60_000;

/**
 * One project spends tokens for every update: one per update plus one per
 * 4 KB, so a hostile collaborator's biggest messages cost the most. A
 * worst-case message (512 KB of hostile inserts, ~0.2 s to adopt) costs
 * 129 tokens, so 64 tokens a second sustains half of one a second: about
 * a tenth of the room's thread. Typical updates cost under a millisecond,
 * where the same budget is thousands a second.
 */
export const PROJECT_TOKENS_PER_SECOND = 64;

/** Burst tokens per project: absorbs reconnect storms and bulk imports. */
export const PROJECT_TOKEN_BURST = 512;

/** Update bytes per project token. */
export const PROJECT_TOKEN_BYTES = 4096;

/** Most authenticated connections on one project at once. */
export const MAX_PROJECT_CONNECTIONS = 300;

/** Most connections one account holds on one project at once. */
export const MAX_ACCOUNT_CONNECTIONS = 30;

/** A live connection reproves its session this often while it is used. */
export const SESSION_RECHECK_MS = 60_000;

/**
 * D1 may be briefly unreachable: while it is, a live connection keeps
 * hearing and telling, and every message retries the check. Past this
 * long without a successful recheck, the connection stops hearing and
 * telling instead of riding a stale session forever.
 */
export const SESSION_DOWN_GRACE_MS = 5 * 60_000;

/**
 * A token bucket: bursts pass, a steady flood does not. One per connection,
 * or one per project with a custom rate.
 */
export class RateLimiter {
  private tokens: number;
  private at: number | null = null;
  private readonly rate: number;
  private readonly burst: number;

  constructor(rate = RATE_PER_SECOND, burst = RATE_BURST) {
    this.rate = rate;
    this.burst = burst;
    this.tokens = burst;
  }

  /** Spend one token. False means the caller is over the rate. */
  take(now = Date.now()): boolean {
    return this.takeTokens(1, now);
  }

  /** Spend `tokens` at once. False means the caller is over the rate. */
  takeTokens(tokens: number, now = Date.now()): boolean {
    // The clock starts on first spend, so a bucket born ahead of a fake
    // clock does not refill from a time it never saw.
    const last = this.at ?? now;
    this.tokens = Math.min(this.burst, this.tokens + ((now - last) / 1000) * this.rate);
    this.at = now;

    if (this.tokens < tokens) {
      return false;
    }

    this.tokens -= tokens;

    return true;
  }

  /** Milliseconds since this bucket last spent, or zero when never spent. */
  idleSince(now: number): number {
    return this.at === null ? 0 : now - this.at;
  }
}
