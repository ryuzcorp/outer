import {
  PROJECT_TOKENS_PER_SECOND,
  PROJECT_TOKEN_BURST,
  PROJECT_TOKEN_BYTES,
  RateLimiter,
} from "./limits.ts";

/** Tokens one update costs: one per update plus one per token-bytes. */
export const updateCost = (messageBytes: number): number =>
  1 + Math.floor(messageBytes / PROJECT_TOKEN_BYTES);

/**
 * The per-project token budget, shared by every transport of one server.
 * Per-connection rates stop one socket's flood; this budget stops many
 * sockets aimed at one room from taking more than a small share of its
 * thread. Idle projects sweep away so dead rooms do not grow the map.
 *
 * The connection cap lives in the route instead, counted from the live
 * sockets: a member set here is module memory, and an evicted object
 * would forget it while hibernated sockets stay open, letting every
 * eviction admit another roomful past the cap.
 *
 * What an eviction resets: the budgets (an attacker gains one fresh 512
 * burst per eviction, then the rate bites again) and the per-connection
 * rate buckets in `ConnectionRates` (one fresh 100 burst per socket).
 * Neither compounds: both refill from the same rates, and the room's own
 * share stays capped throughout.
 */
export class ProjectGates {
  private readonly budgets = new Map<string, RateLimiter>();
  private lastSweep = Date.now();

  /** Projects holding a bucket: idle ones sweep away. */
  get size(): number {
    return this.budgets.size;
  }

  /** Spend `tokens` for `project`: false means over the budget. Refuse. */
  take(project: string, tokens: number, now = Date.now()): boolean {
    let bucket = this.budgets.get(project);

    if (bucket === undefined) {
      bucket = new RateLimiter(PROJECT_TOKENS_PER_SECOND, PROJECT_TOKEN_BURST);
      this.budgets.set(project, bucket);
    }

    this.sweep(now);

    return bucket.takeTokens(tokens, now);
  }

  private sweep(now: number): void {
    if (now - this.lastSweep < 60_000) {
      return;
    }

    this.lastSweep = now;

    for (const [project, bucket] of this.budgets) {
      if (bucket.idleSince(now) > 600_000) {
        this.budgets.delete(project);
      }
    }
  }
}
