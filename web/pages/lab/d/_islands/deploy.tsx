// Lab D deploy-timeline island: a restyled take on concept C's timeline.
// Six steps from request to live, auto-played once on hydration with an
// unobtrusive Replay control. Reduced motion: renders the finished card
// with no autoplay.

import { atom, h } from "ilha";
import {
  Check,
  Database,
  FileCheck,
  GitCommitHorizontal,
  LoaderCircle,
  Rocket,
  type IconNode,
} from "lucide";

export function Lucide({
  node,
  size = 15,
  cls,
}: {
  node: IconNode;
  size?: number;
  cls?: string;
}) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.5"
      stroke-linecap="round"
      stroke-linejoin="round"
      role="presentation"
      class={cls}
      aria-hidden="true"
    >
      {node.map(([tag, attrs], i) => h(tag, { ...attrs, key: i }))}
    </svg>
  );
}

interface DeployStep {
  id: string;
  title: string;
  detail: string;
  log: string;
  time: string;
  icon: IconNode;
}

const STEPS: DeployStep[] = [
  {
    id: "request",
    title: "Request received",
    detail: "The agent sent the spec for a bakery booking app.",
    log: "spec 14 fields · 2 roles",
    time: "0:00",
    icon: GitCommitHorizontal,
  },
  {
    id: "created",
    title: "App created",
    detail: "Pages, the booking form and the pickup flow exist.",
    log: "commit 9f3a2c1 · 12 files",
    time: "0:09",
    icon: Rocket,
  },
  {
    id: "data",
    title: "Database and sign-in added",
    detail: "Tables for slots, bookings and accounts, with sign-in.",
    log: "3 tables · magic-link sign-in",
    time: "0:24",
    icon: Database,
  },
  {
    id: "checked",
    title: "Checked",
    detail: "Build and type check pass, and the agent screenshots its own work.",
    log: "check passed · screenshot OK",
    time: "0:41",
    icon: FileCheck,
  },
  {
    id: "deployed",
    title: "Deployed",
    detail: "Data, files and the nightly reminder job cut over together.",
    log: "deploy d-214 · 0 downtime",
    time: "0:52",
    icon: Rocket,
  },
  {
    id: "live",
    title: "Live",
    detail: "Serving at the app address.",
    log: "https://booking.outer.now · 200",
    time: "1:04",
    icon: Check,
  },
];

const STEP_MS = 1500;

function reducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

function Preview() {
  const slots = [
    { time: "Sat 9:00", left: "4 slots left", open: true },
    { time: "Sat 9:30", left: "2 slots left", open: true },
    { time: "Sat 10:00", left: "sold out", open: false },
  ];
  return (
    <div
      class="mt-1 overflow-hidden rounded-lg border border-base-300"
      aria-label="Preview of the deployed booking app"
    >
      <div class="flex items-baseline justify-between gap-2 border-b border-base-300 bg-base-200 px-3 py-2">
        <p class="truncate text-[13px] font-semibold">Maple Street Bakery</p>
        <p class="shrink-0 font-mono text-[11px] opacity-60">booking.outer.now</p>
      </div>
      <ul class="flex flex-col px-3 py-2">
        {slots.map((s) => (
          <li
            key={s.time}
            class="flex items-center justify-between gap-2 border-b border-base-300 py-1.5 text-[13px] last:border-b-0"
          >
            <span class="font-medium">{s.time}</span>
            <span class="flex items-center gap-2">
              <span class="text-xs opacity-60">{s.left}</span>
              {s.open ? (
                <span class="rounded-md bg-neutral px-2 py-0.5 text-[11px] font-semibold text-neutral-content">
                  Book
                </span>
              ) : null}
            </span>
          </li>
        ))}
      </ul>
    </div>
  );
}

export function DeployTimeline() {
  const active = atom(-1);
  const playing = atom(false);
  const kicked = atom(false);

  function schedule(): void {
    window.setTimeout(() => {
      if (!playing()) {
        return;
      }
      const next = active() + 1;
      active.set(next);
      if (next >= STEPS.length) {
        playing.set(false);
        return;
      }
      schedule();
    }, STEP_MS);
  }

  function play(): void {
    if (playing() || active() >= STEPS.length) {
      return;
    }
    playing.set(true);
    schedule();
  }

  function pause(): void {
    playing.set(false);
  }

  function replay(): void {
    pause();
    active.set(0);
    if (!reducedMotion()) {
      play();
    }
  }

  if (typeof window !== "undefined" && !kicked()) {
    kicked.set(true);
    if (reducedMotion()) {
      active.set(STEPS.length);
    } else {
      active.set(0);
      play();
    }
  }

  const finished = active() >= STEPS.length;
  const shown = finished
    ? STEPS.length - 1
    : Math.min(Math.max(active(), 0), STEPS.length - 1);

  return (
    <div>
      <ol class="flex flex-col" aria-label="Sample deploy timeline">
        {STEPS.map((step, i) => {
          const isActive = !finished && i === active();
          const isComplete = finished || i < active();
          const state = isComplete ? "is-done" : isActive ? "is-active" : "is-todo";
          return (
            <li class={`tl-row flex gap-3 ${state}`}>
              <div class="flex flex-col items-center">
                <span class={`tl-node ${state}`} aria-hidden="true">
                  {isComplete ? (
                    <Lucide node={Check} />
                  ) : isActive ? (
                    <Lucide node={LoaderCircle} cls="spin" />
                  ) : (
                    <Lucide node={step.icon} />
                  )}
                </span>
                {i < STEPS.length - 1 ? (
                  <span
                    class={"tl-rail" + (isComplete ? " is-done" : "")}
                    aria-hidden="true"
                  />
                ) : null}
              </div>
              <div class="tl-body min-w-0 flex-1 pb-4">
                <div class="flex items-baseline justify-between gap-2">
                  <p class="text-sm font-semibold">{step.title}</p>
                  <span class="font-mono text-xs opacity-60">{step.time}</span>
                </div>
                {(isComplete || isActive) && (
                  <p class="text-sm opacity-75">{step.detail}</p>
                )}
                {(isComplete || isActive) && (
                  <p class="mt-0.5 truncate font-mono text-xs opacity-60">
                    {isActive ? "working…" : step.log}
                  </p>
                )}
              </div>
            </li>
          );
        })}
      </ol>

      {finished ? (
        <div>
          <p
            class="flex items-center gap-2 rounded-lg border border-success/40 bg-success/10 px-3 py-2"
            role="status"
          >
            <span class="live-dot" aria-hidden="true" />
            <span class="font-mono text-[13px] font-medium">
              booking.outer.now is live
            </span>
          </p>
          <Preview />
        </div>
      ) : (
        <progress
          class="progress progress-primary mt-1 w-full"
          value={shown + 1}
          max={STEPS.length + 1}
          aria-label="Deploy progress"
        />
      )}
      <p class="sr-only" aria-live="polite">
        {finished
          ? `Deploy finished: ${STEPS[STEPS.length - 1].title}.`
          : `Deploy stage ${shown + 1} of ${STEPS.length}: ${STEPS[shown].title}.`}
      </p>

      <div class="mt-3">
        <button
          type="button"
          class="btn btn-sm btn-ghost gap-1.5"
          onclick={replay}
        >
          Replay
        </button>
      </div>
    </div>
  );
}
