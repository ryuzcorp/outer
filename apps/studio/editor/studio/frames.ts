/**
 * The editor side of the artboard protocol.
 *
 * Each live artboard owns a `FrameHost`: a sandboxed iframe on an opaque
 * origin (`sandbox="allow-scripts"`, never `allow-same-origin`), a random
 * token minted per iframe, and a strict inbox. A message is acted on only
 * when it parses, carries our token and comes from our iframe's window:
 * anything else is cross-window noise and is ignored.
 *
 * The token is NOT a secret: project code runs in the same realm as the
 * frame runtime, so it can read every token the editor posts. It only stops
 * other windows and stray senders from driving the inbox. Same-realm forgery
 * (a fake answer to our own request) cannot be told apart here; snapshots
 * are decoded and dimension-checked, boxes are range-capped, and anything
 * the frame says beyond that is treated as the project's own words.
 *
 * A hung frame cannot be unhung from outside, so the host pings it five
 * times a second and reloads it after two missed pongs (about 0.4 s of
 * silence). A second hang within fifteen seconds retires the frame with an
 * error instead of looping forever: the first reload is the benefit of the
 * doubt (a transient stall recovers silently), the second is the verdict.
 * Pongs reset the count only after fifteen healthy seconds, so a bomb that
 * re-arms on every boot (a delayed loop spins again after its reload) still
 * counts as consecutive, while an isolated stall a minute ago is forgiven.
 * A frame that floods the inbox past its per-second budget is retired the
 * same way.
 *
 * Process note: every frame loads from its own hostname, so a spinning
 * frame gets its own process and wedges only itself: neighbours keep their
 * pongs and are never reloaded for another frame's loop. The guilty frame
 * reloads alone on a fresh boot nonce, retires with a message when the
 * silence repeats, and its document is destroyed on the spot so its process
 * can go away with it.
 */

import type { CompiledProject } from "areia/compiler";
import { dropKindOf, parseFrameMessage } from "areia/stage";
import type {
  Artboard,
  AudioTrack,
  EditorMessage,
  FrameBox,
  FrameMessage,
  FrameStyle,
} from "areia/stage";

import { AttemptError } from "./attempt.ts";
import { ArtboardShotError } from "./shot-error.ts";

const randomToken = (): string => {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);

  return [...bytes].map((byte) => byte.toString(16).padStart(2, "0")).join("");
};

/**
 * One boot of a URL-hosted frame (per-artboard subdomains): the same page
 * with a fresh nonce. The nonce carries no project data; it only stops a
 * previous boot's process from being reused for the next one.
 */
export const frameBootUrl = (src: string, boot: number): string => {
  const [base] = src.split("?");

  return `${base}?boot=${String(boot % 2_147_483_647)}`;
};

interface Pending {
  /** The answer kind this request waits for; anything else is ignored. */
  readonly kind: string;
  /**
   * Extra honesty check for pictures: a same-realm forgery arrives first
   * (a synchronous post beats the runtime's async capture), so the first
   * candidate is validated before it can resolve. A refusal keeps the
   * waiter for the runtime's real answer; the refused bitmap is closed by
   * the inbox rule below.
   */
  readonly accept?: (message: FrameMessage) => boolean;
  readonly resolve: (message: FrameMessage) => void;
  readonly reject: (error: Error) => void;
  timer: number;
}

/** One element the editor keeps hidden while its text is edited. */
export interface FrameConceal {
  /** `data-areia-source` value, `file:offset`. */
  readonly mark: string;
  readonly copy: number;
}

export interface FrameLoad {
  readonly compiled: CompiledProject;
  readonly assets: ReadonlyMap<string, string>;
  readonly artboard: Artboard;
  readonly time: number;
  /** Kept hidden once the build renders: an open text editor owns it. */
  readonly conceal: FrameConceal | null;
}

/** Default hang hook: the card surfaces hangs through its status line. */
const noopHang = (): undefined => undefined;

/**
 * Swallow a tracked promise: callers await `lastLoad`, never this branch.
 * Live cards also land their `want` promises here: failures surface
 * through `onFailed`, so the promise itself stays quiet.
 */
export const swallowRejection = (): undefined => undefined;

/**
 * Inbound messages a healthy frame never comes near: one snapshot answer,
 * the odd hit-test. Anything past this per second is a flood (or a bug),
 * and the excess is dropped before it is even parsed.
 */
const FLOOD_PER_SECOND = 120;

/** Abusive seconds in a row before a flooding frame is stopped for good. */
const FLOOD_STRIKES = 3;

/** Ping cadence: two missed pongs (~0.4 s of silence) trigger a reload. */
const PING_MS = 200;

/** Missed pongs in a row before the frame counts as hung. */
const MISSED_PONGS = 2;

/** Consecutive hangs before the frame is retired with an error. */
const MAX_HANGS = 2;

/**
 * Silence bound for one load: a frame that answers nothing for this long
 * is hanging. Pongs extend the attempt, so a slow boot reads as slow and
 * only silence trips the hang path. Two attempts fit inside the five
 * seconds a hung artboard may take to retire.
 */
const LOAD_DEADLINE_MS = 2000;

/** Outer bound for one load attempt, ponging or not: livelocks still end. */
const ABSOLUTE_LOAD_MS = 15_000;

/** A snapshot that never answers fails, not hangs. */
const SNAPSHOT_TIMEOUT_MS = 8000;

/** One export frame: the first may wait for fonts, images and video seeks. */
const RENDER_TIMEOUT_MS = 10_000;

/** What one export frame must look like. */
export interface RenderRequest {
  /** Exact time in ms; null draws once every entrance has played. */
  readonly ms: number | null;
  readonly scale: number;
  /** Grow to the height of the content. */
  readonly full: boolean;
  readonly transparent: boolean;
  /** The picture's size for an artboard at its own height. */
  readonly width: number;
  readonly height: number;
}

/**
 * Retire message: the card shows it with a Reload button. Exported for the
 * picture pool, which reads it as hang evidence (two close load hangs on
 * one frame) and never shows it on a card itself.
 */
export const HANG_RETIRED = "This artboard kept hanging and was stopped. Reload it to try again.";

export class FrameHost {
  private readonly iframe: HTMLIFrameElement;
  private readonly listeners = new Set<(message: FrameMessage) => void>();
  private readonly pending = new Map<number, Pending>();
  private readonly hangs = { count: 0 };
  /** Wall clock of the latest hang: pongs forgive only after long health. */
  private hangAt = 0;
  private readonly flood = { count: 0, start: 0, strikes: 0 };
  private token = randomToken();
  private requests = 0;
  private boots = 0;
  /** Wall clock of the latest pong: the load watchdog extends on answers. */
  private lastPongAt = 0;
  /**
   * The build the frame must show: the newest compiled state plus time.
   * A newer want replaces an older one mid-flight; the loop below loads
   * until the pixels match it.
   */
  private wanted: FrameLoad | null = null;
  /** The build on the pixels (or stopped on with an error card). */
  private loadedJob: FrameLoad | null = null;
  private looping = false;
  private readonly waiters = new Map<FrameLoad, PromiseWithResolvers<string>>();
  /** Load requests sent: tests bound reload storms with this. */
  loads = 0;
  private pings = 0;
  private pingTimer = 0;
  private stopped = false;
  private dead = false;
  private boot = Promise.withResolvers<undefined>();
  private booted = false;
  private ready = false;
  private loading = false;
  private generation = 0;

  /** Hang/reboot/retire/stale-shot breadcrumbs, oldest first (bounded). */
  readonly events: { at: number; kind: string }[] = [];

  readonly onHung: () => void;
  readonly onDead: (message: string) => void;
  /** A load failed terminally (broken build, retiring hang): surface it on the card. */
  readonly onFailed: (message: string) => void;
  private pingsOn: boolean;
  private readonly floodsOver: "kill" | "recover";
  /** The latest boot, for tests and benches to wait on. Never rejects unseen. */
  lastLoad: Promise<unknown> = Promise.resolve();
  /**
   * First content paint of the latest load, for tests to wait on instead of
   * a timeout. Starts pending so a waiter that arrives before the load does
   * still waits for its paint; resolves when the frame's `painted` lands, or
   * when the load fails terminally (nothing will paint then). Production
   * code never awaits it: the card keeps the bitmap underneath instead.
   */
  lastPainted: Promise<unknown> = Promise.withResolvers<unknown>().promise;
  private paintGate = Promise.withResolvers<unknown>();

  constructor(
    iframe: HTMLIFrameElement,
    hooks: {
      onDead: (message: string) => void;
      onFailed: (message: string) => void;
      onHung?: () => undefined;
      /**
       * False for the picture pool's frames: a healthy frame goes quiet
       * for longer than two ping gaps while it photographs a large page,
       * and a reboot mid-shot loses that shot. The pool runs its own
       * per-shot deadline instead, and recycles a quiet frame itself.
       * Live artboard cards keep the pings.
       */
      watch?: boolean;
      /**
       * How a third abusive second ends: live cards stop the frame for
       * good, but the picture pool's own throughput legitimately bursts
       * past the per-second budget, so its frames reboot and carry on
       * instead. The pool attributes repeats to the artboard itself.
       */
      flood?: "kill" | "recover";
    },
  ) {
    this.iframe = iframe;
    this.onHung = hooks.onHung ?? noopHang;
    this.onDead = hooks.onDead;
    this.onFailed = hooks.onFailed;
    this.pingsOn = hooks.watch ?? true;
    this.floodsOver = hooks.flood ?? "kill";
    this.watch(this.pingsOn);
  }

  private watch(pings: boolean): void {
    this.unwatch();
    window.addEventListener("message", this.onMessage);
    this.pingsOn = pings;
    this.pingTimer = window.setInterval(this.ping, PING_MS);
  }

  private unwatch(): void {
    window.clearInterval(this.pingTimer);
    window.removeEventListener("message", this.onMessage);
  }

  private note(kind: string): void {
    this.events.push({ at: Date.now(), kind });

    if (this.events.length > 200) {
      this.events.splice(0, this.events.length - 200);
    }
  }

  /** Stop the frame for good: a flood, like two close hangs, ends in an error. */
  private kill(message: string): void {
    if (this.dead) {
      return;
    }

    this.note(`dead:${message.slice(0, 40)}`);

    this.dead = true;
    this.abandon(new Error(message));
    this.unwatch();

    // Destroy the document on the spot: a spinning renderer cannot be
    // unhung, and dropping its only document lets its process go away.
    // The card unmounts the iframe next, which releases the hostname.
    try {
      this.iframe.src = "about:blank";
    } catch {
      // A frame mid-navigation throws; the unmount still gets it.
    }

    this.onDead(message);
  }

  /** The iframe's window, or null before it boots. */
  private target(): Window | null {
    return this.iframe.contentWindow;
  }

  /** Messages that parsed but carried the wrong token, by kind. Never throws. */
  readonly dropped: Record<string, number> = {};

  private noteDrop(kind: string): void {
    this.dropped[kind] = (this.dropped[kind] ?? 0) + 1;
  }

  /**
   * True for the answer a request is waiting for. Those are as many as we
   * asked, so an export drawing hundreds of frames a second is no flood.
   */
  private solicited(message: FrameMessage): boolean {
    if (message.kind === "ready" || message.kind === "painted" || message.kind === "frame-error") {
      return false;
    }

    const waiting = this.pending.get(message.requestId);

    return (
      waiting !== undefined &&
      waiting.kind === message.kind &&
      (waiting.accept === undefined || waiting.accept(message))
    );
  }

  /**
   * True when this message pushes the frame over its per-second budget. A
   * window that ends over budget earns a strike; three in a row stop a
   * live card's frame, or reboot a picture pool frame (whose own
   * throughput legitimately bursts past the budget) so it carries on.
   */
  private overFlood(now: number): boolean {
    if (now - this.flood.start > 1000) {
      if (this.flood.count > FLOOD_PER_SECOND) {
        this.flood.strikes += 1;

        if (this.flood.strikes >= FLOOD_STRIKES) {
          if (this.floodsOver === "recover") {
            this.note("flood-recover");
            this.token = randomToken();
            this.failAll(new Error("frame flooded, rebooted"));
            this.reboot();
            this.flood.strikes = 0;
          } else {
            this.kill(
              "This artboard kept flooding the editor and was stopped. Reload it to try again.",
            );
          }

          return true;
        }
      } else {
        this.flood.strikes = 0;
      }

      this.flood.start = now;
      this.flood.count = 0;
    }

    this.flood.count += 1;

    return this.flood.count > FLOOD_PER_SECOND;
  }

  /**
   * A valid pong is the heartbeat: it resets the silence count even when
   * the frame is over its message budget, so a flooder that also answers
   * pings is stopped for flooding, not misdiagnosed as hung. It also
   * extends the load watchdog below: a ponging frame is slow, not wedged.
   */
  private notePong(): void {
    this.lastPongAt = Date.now();
    this.pings = 0;

    // Forgive an old hang only after long health: a bomb that re-arms on
    // every boot pongs between its spins and must still count twice.
    if (Date.now() - this.hangAt > 15_000) {
      this.hangs.count = 0;
    }
  }

  /**
   * Route one answer to its waiter. Returns true when a picture reached
   * its waiter; anything else is closed by the caller, never leaked.
   */
  private deliver(message: FrameMessage): boolean {
    if (message.kind === "ready") {
      return false;
    }

    if (message.kind === "painted") {
      this.paintGate.resolve(undefined);

      return false;
    }

    if (message.kind === "frame-error") {
      return false;
    }

    // `ready`, `painted` and `frame-error` carry no request id: only
    // answers to our requests are looked up below.
    const waiting = this.pending.get(message.requestId);

    if (!waiting) {
      return false;
    }

    if (
      waiting.kind === message.kind &&
      (waiting.accept === undefined || waiting.accept(message))
    ) {
      window.clearTimeout(waiting.timer);
      this.pending.delete(message.requestId);
      waiting.resolve(message);

      return true;
    }

    this.noteDrop(message.kind);

    return false;
  }

  private onMessage = (event: MessageEvent): void => {
    if (this.dead) {
      return;
    }

    // Every frame's inbox hears this same event with the same bitmap object:
    // closing it here would destroy the picture before its owner sees it.
    if (event.source !== this.target()) {
      this.noteDrop("window");

      return;
    }

    // A picture from our own frame that no request takes is closed here:
    // late, forged or superseded bitmaps never reach a card and never leak.
    // SAFETY: message data is a structured clone, so reading one field runs
    // no project code; instanceof only identifies the bitmap to close.
    const stray = (event.data as { bitmap?: unknown } | null)?.bitmap;
    const strayBitmap = stray instanceof ImageBitmap ? stray : null;

    const message = parseFrameMessage(event.data);

    if (!message || (message.kind !== "ready" && message.token !== this.token)) {
      this.noteDrop(dropKindOf(event.data));

      if (message?.kind === "shot") {
        this.note("stale-shot");
      }

      strayBitmap?.close();

      return;
    }

    if (message.kind === "ready") {
      this.ready = true;
      this.boot.resolve(undefined);

      return;
    }

    if (message.kind === "pong") {
      this.notePong();
    }

    if (!this.solicited(message) && this.overFlood(Date.now())) {
      this.noteDrop("flood");
      strayBitmap?.close();

      return;
    }

    const consumed = this.deliver(message);

    for (const listener of this.listeners) {
      listener(message);
    }

    if (!consumed) {
      if (message.kind === "shot") {
        message.bitmap.close();
        this.note("stale-shot");
      } else {
        strayBitmap?.close();
      }
    }
  };

  private ping = (): void => {
    if (this.stopped || this.dead) {
      return;
    }

    // Elicit a pong even mid-load: the watchdog extends a slow boot on
    // every answer, and only silence trips it. Missed counting stays for
    // booted idle frames, where two quiet gaps mean a hang.
    this.send({ kind: "ping", requestId: this.nextId(), token: this.token });

    if (!this.pingsOn || !this.booted || this.loading) {
      return;
    }

    this.pings += 1;

    if (this.pings >= MISSED_PONGS) {
      this.pings = 0;

      if (this.countHang()) {
        return;
      }

      this.loadedJob = null;
      void this.loop();

      return;
    }

    this.send({ kind: "ping", requestId: this.nextId(), token: this.token });
  };

  private send(message: EditorMessage): void {
    this.target()?.postMessage(message, "*");
  }

  /** Send a request and wait for the answer of `kind` with the same id. */
  private request(
    message: EditorMessage & { readonly requestId: number },
    kind: string,
    timeoutMs: number,
    accept?: (message: FrameMessage) => boolean,
  ): Promise<FrameMessage> {
    if (this.dead || this.stopped) {
      return Promise.reject(new Error("frame closed"));
    }

    const { requestId } = message;
    const { promise, reject, resolve } = Promise.withResolvers<FrameMessage>();

    const timer = window.setTimeout(() => {
      this.pending.delete(requestId);
      reject(new Error(`frame did not answer ${kind}`));
    }, timeoutMs);

    this.pending.set(requestId, { accept, kind, reject, resolve, timer });
    this.send(message);

    return promise;
  }

  private nextId(): number {
    this.requests = (this.requests + 1) % 2_147_483_647;

    return this.requests;
  }

  /** Fail every answer and build still waited for: none will come. */
  private abandon(error: Error): void {
    this.failAll(error);

    for (const job of this.waiters.keys()) {
      this.settle(job, { error });
    }

    this.paintGate.resolve(undefined);
  }

  private failAll(error: Error): void {
    for (const [id, waiting] of this.pending) {
      window.clearTimeout(waiting.timer);
      this.pending.delete(id);
      waiting.reject(error);
    }
  }

  /**
   * Drop the current document so the next set boots fresh. Detach first:
   * navigating a spinning renderer stalls (its main thread never yields),
   * but dropping its document always works — the embedder owns the tree.
   * Re-attaching with a fresh nonce boots a new document, never the spare
   * of a previous boot.
   */
  private reboot(): void {
    this.note("reboot");
    this.ready = false;
    this.boot = Promise.withResolvers<undefined>();
    this.boots += 1;
    const src = frameBootUrl(this.iframe.src, this.boots);
    const parent = this.iframe.parentNode;

    if (parent) {
      this.iframe.remove();
      this.iframe.src = src;
      parent.append(this.iframe);
    } else {
      this.iframe.src = src;
    }
  }

  /**
   * Count one hang: reload on the first close silence, retire on the
   * second. Pongs reset the count only after fifteen healthy seconds, so
   * only well-separated stalls get the benefit of the doubt twice.
   * Returns true when the frame was retired.
   */
  private countHang(): boolean {
    if (this.dead || this.stopped) {
      return true;
    }

    this.hangAt = Date.now();
    this.hangs.count += 1;
    this.note(`hang-${String(this.hangs.count)}`);

    if (this.hangs.count >= MAX_HANGS) {
      this.kill(HANG_RETIRED);

      return true;
    }

    this.onHung();
    this.token = randomToken();
    this.failAll(new Error("frame hung, reloaded"));
    // A fresh document boots a fresh project: the old one is gone with it.
    this.reboot();

    return false;
  }

  /**
   * True when the frame's thread answers within `timeoutMs`. The picture
   * pool asks this before blaming an artboard for a quiet shot: a living
   * frame means the picture is only slow, so the artboard retries later;
   * a frame that answers nothing, not even a ping, is evidence it hangs.
   * The frame answers pings from its first load on, even mid-boot, so a
   * slow boot reads as slow, never as silent.
   */
  async alive(timeoutMs: number): Promise<boolean> {
    if (this.dead || this.stopped) {
      return false;
    }

    try {
      const message = await this.request(
        { kind: "ping", requestId: this.nextId(), token: this.token },
        "pong",
        timeoutMs,
      );

      return message.kind === "pong";
    } catch {
      return false;
    }
  }

  /** True once a load answered on this boot: the frame runs project code. */
  isBooted(): boolean {
    return this.booted;
  }

  /** True once the host stopped the frame for good (flood or two hangs). */
  isDead(): boolean {
    return this.dead;
  }

  /**
   * True once the frame's document booted, even before any load answers.
   * A spinning artboard blocks its thread during the first load, so the
   * document is ready while no load ever resolves: ready without booted
   * and without a pong is hang evidence, while neither is only a slow boot.
   */
  isReady(): boolean {
    return this.ready;
  }

  /** Outside code calls this to retry a dead frame. */
  retry(): void {
    // A newer generation stales every attempt in flight: the loop below
    // converges on the wanted build from the fresh document.
    this.generation += 1;
    this.hangs.count = 0;
    this.flood.count = 0;
    this.flood.strikes = 0;
    this.pings = 0;
    this.token = randomToken();
    this.failAll(new Error("frame reloaded"));

    if (this.dead) {
      this.dead = false;
      this.watch(this.pingsOn);
    }

    this.reboot();
    this.loadedJob = null;
    void this.loop();
  }

  /**
   * Show `job`: the newest compiled state plus time. The only way to start
   * a load: the loop below runs until the pixels match the newest want, so
   * a newer edit arriving mid-load only replaces `wanted` and a later loop
   * turn carries it. Resolves with the entry name once the build (or one
   * that superseded it) is on the pixels; rejects when the build itself
   * fails. Live cards ignore the promise and hear failures through
   * `onFailed`; the picture pool awaits its own shot's build.
   */
  want(job: FrameLoad): Promise<string> {
    const previous = this.wanted;

    if (previous !== null && previous !== job) {
      this.settle(previous, { name: previous.artboard.file });
    }

    // Kept even when nothing can load it now: `retry` loads the newest want.
    this.wanted = job;

    if (this.dead || this.stopped) {
      return Promise.reject(new Error("frame closed"));
    }

    let waiter = this.waiters.get(job);

    if (!waiter) {
      const deferred = Promise.withResolvers<string>();

      waiter = deferred;
      this.waiters.set(job, waiter);
    }

    void this.loop();

    return waiter.promise;
  }

  private settle(job: FrameLoad, outcome: { name: string } | { error: unknown }): void {
    const waiter = this.waiters.get(job);

    if (!waiter) {
      return;
    }

    this.waiters.delete(job);

    if ("error" in outcome) {
      waiter.reject(outcome.error);
    } else {
      waiter.resolve(outcome.name);
    }
  }

  /**
   * One loop per frame: load `wanted` until it is the loaded build. Newer
   * wants only replace the target; the current load runs to its end, then
   * the loop carries the newest want. Hangs reboot and retry the current
   * want; terminal failures surface once through `onFailed` and stop on
   * that build until a newer want arrives.
   */
  private async loop(): Promise<void> {
    if (this.looping) {
      return;
    }

    this.looping = true;

    try {
      /* oxlint-disable eslint/no-await-in-loop -- turns run serially on purpose: each answer decides the next one. */
      for (;;) {
        if (this.dead || this.stopped) {
          return;
        }

        const job = this.wanted;

        if (job === null || job === this.loadedJob) {
          return;
        }

        const run = this.runLoad(job, this.generation);
        this.lastLoad = run.catch(swallowRejection);

        try {
          const name = await run;

          this.settle(job, { name });

          if (this.wanted === job) {
            this.loadedJob = job;
          }
        } catch (error) {
          if (this.dead || this.stopped) {
            return;
          }

          if (error instanceof AttemptError && error.kind === "stale") {
            continue;
          }

          if (error instanceof AttemptError && error.kind === "hang") {
            if (this.countHang()) {
              this.settle(job, { error: new Error(HANG_RETIRED, { cause: error }) });

              return;
            }

            continue;
          }

          this.reboot();
          // What the artboard's own code threw is worth reading; the rest is ours.
          this.onFailed(
            error instanceof ArtboardShotError
              ? error.message
              : "This artboard did not load. Reload it to try again.",
          );
          this.settle(job, { error });

          if (this.wanted === job) {
            this.loadedJob = job;
          }
        }
      }
      /* oxlint-enable eslint/no-await-in-loop */
    } finally {
      this.looping = false;
    }
  }

  private async runLoad(job: FrameLoad, generation: number): Promise<string> {
    this.pings = 0;
    this.booted = false;
    this.loading = true;
    // A newer load owns the paint gate from here on; the previous gate is
    // settled so its waiters stop waiting on superseded paint.
    this.paintGate.resolve(undefined);
    this.paintGate = Promise.withResolvers<unknown>();
    this.lastPainted = this.paintGate.promise;
    const gate = this.paintGate;

    const stale = (): void => {
      if (generation !== this.generation || this.dead || this.stopped) {
        throw new AttemptError("stale", "superseded");
      }
    };

    // Boot plus the loaded answer, bounded two ways: silence trips the
    // hang path (a wedged frame answers nothing), while pongs extend the
    // attempt so a slow boot reads as slow. The outer bound ends livelocks
    // that answer but never load.
    const deadline = Promise.withResolvers<never>();

    this.lastPongAt = Date.now();

    const watchdog = window.setInterval(() => {
      if (Date.now() - this.lastPongAt > LOAD_DEADLINE_MS) {
        deadline.reject(new AttemptError("hang", "frame did not answer in time"));
      }
    }, 250);

    const absolute = window.setTimeout(
      () => deadline.reject(new AttemptError("hang", "frame did not answer in time")),
      ABSOLUTE_LOAD_MS,
    );

    try {
      await Promise.race([this.boot.promise, deadline.promise]);
      stale();

      const { token } = this;

      this.loads += 1;

      const message = await Promise.race([
        this.request(
          {
            assets: Object.fromEntries(job.assets),
            conceal: job.conceal,
            css: job.compiled.css,
            entry: job.artboard.file,
            height: job.artboard.height,
            kind: "load",
            modules: Object.fromEntries(job.compiled.modules),
            requestId: this.nextId(),
            time: job.time,
            token,
            width: job.artboard.width,
          },
          "loaded",
          ABSOLUTE_LOAD_MS,
        ),
        deadline.promise,
      ]);

      stale();

      if (message.kind !== "loaded") {
        throw new Error("frame did not load");
      }

      if (!message.ok) {
        throw new ArtboardShotError(message.error);
      }

      this.booted = true;

      return message.name;
    } catch (error) {
      // Terminal exits settle their own paint gate (nothing will paint
      // for them), but only when no newer load has taken the gate over.
      if (this.paintGate === gate) {
        gate.resolve(undefined);
      }

      throw error;
    } finally {
      window.clearInterval(watchdog);
      window.clearTimeout(absolute);
      this.loading = false;
    }
  }

  seek(ms: number): void {
    this.send({ kind: "seek", ms, token: this.token });
  }

  play(from: number, end: number, loop: boolean): void {
    this.send({ end, from, kind: "play", loop, token: this.token });
  }

  freeze(): void {
    this.send({ kind: "freeze", token: this.token });
  }

  thaw(): void {
    this.send({ kind: "thaw", token: this.token });
  }

  async hitTest(
    x: number,
    y: number,
  ): Promise<{ mark: string | null; copy: number; box: FrameBox | null }> {
    const message = await this.request(
      {
        kind: "hit-test",
        requestId: this.nextId(),
        token: this.token,
        x,
        y,
      },
      "hit",
      5000,
    );

    if (message.kind !== "hit") {
      throw new Error("frame did not answer");
    }

    return { box: message.box, copy: message.copy, mark: message.mark };
  }

  /**
   * Hide the element under the open text editor. Resolves once the frame
   * hid it, so the overlay never paints over a visible original.
   */
  async conceal(mark: string, copy: number): Promise<void> {
    const message = await this.request(
      {
        copy,
        kind: "conceal",
        mark,
        requestId: this.nextId(),
        token: this.token,
      },
      "concealed",
      5000,
    );

    if (message.kind !== "concealed") {
      throw new Error("frame did not answer conceal");
    }
  }

  /** Show the hidden element again. Fire-and-forget: no load depends on it. */
  reveal(): void {
    this.send({ kind: "reveal", token: this.token });
  }

  /** The element's box and computed style, for overlays and the panel. */
  async measure(
    mark: string,
    copy: number,
  ): Promise<{ box: FrameBox | null; style: FrameStyle | null }> {
    const message = await this.request(
      {
        copy,
        kind: "measure",
        mark,
        requestId: this.nextId(),
        token: this.token,
      },
      "measured",
      5000,
    );

    if (message.kind !== "measured") {
      throw new Error("frame did not answer");
    }

    return { box: message.box, style: message.style };
  }

  /**
   * Photograph the loaded artboard at `scale`. Resolves with the picture,
   * transferred, never copied: the caller owns it and must close it, or
   * hand it to exactly one card. A same-realm forgery arrives first (a
   * synchronous post beats the runtime's async capture), so a picture of
   * the wrong size is refused and the waiter stays open for the real one;
   * anything refused is closed on arrival, never leaked.
   */
  async snapshot(
    scale: number,
    width: number,
    height: number,
  ): Promise<{ bitmap: ImageBitmap; height: number; width: number }> {
    const message = await this.request(
      { kind: "snapshot", requestId: this.nextId(), scale, token: this.token },
      "shot",
      SNAPSHOT_TIMEOUT_MS,
      (candidate) =>
        candidate.kind === "shot" && candidate.width === width && candidate.height === height,
    );

    if (message.kind !== "shot") {
      throw new Error("frame did not answer snapshot");
    }

    return {
      bitmap: message.bitmap,
      height: message.height,
      width: message.width,
    };
  }

  /**
   * Draw the loaded artboard at one exact time for export. The picture is
   * the caller's to close. A picture of another size than asked for never
   * resolves this, so a forged answer cannot stand in for the real one.
   */
  async render({ height, width, ...request }: RenderRequest): Promise<ImageBitmap> {
    const message = await this.request(
      { ...request, kind: "render", requestId: this.nextId(), token: this.token },
      "rendered",
      RENDER_TIMEOUT_MS,
      (candidate) =>
        candidate.kind === "rendered" &&
        (!candidate.ok ||
          (candidate.width === width &&
            (request.full ? candidate.height >= height : candidate.height === height))),
    );

    if (message.kind !== "rendered") {
      throw new Error("frame did not answer render");
    }

    if (!message.ok) {
      throw new ArtboardShotError(message.error);
    }

    return message.bitmap;
  }

  /** The sounds the loaded artboard plays. */
  async sounds(): Promise<readonly AudioTrack[]> {
    const message = await this.request(
      { kind: "tracks", requestId: this.nextId(), token: this.token },
      "tracks",
      RENDER_TIMEOUT_MS,
    );

    if (message.kind !== "tracks") {
      throw new Error("frame did not answer tracks");
    }

    if (!message.ok) {
      throw new ArtboardShotError(message.error);
    }

    return message.tracks;
  }

  /** Extra inbox for card-level events like frame errors. */
  subscribe(listener: (message: FrameMessage) => void): () => void {
    this.listeners.add(listener);

    return () => {
      this.listeners.delete(listener);
    };
  }

  dispose(): void {
    this.stopped = true;
    this.unwatch();
    this.abandon(new Error("frame closed"));
  }
}
