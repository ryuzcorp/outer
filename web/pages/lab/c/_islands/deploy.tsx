// Lab C deploy-timeline island: a live-looking deploy console card that
// auto-plays commit → checks → content review → screenshot → deploy →
// live, and that the visitor can also step through, pause and replay.
// Reduced motion: no autoplay — the card loads in its final (live) state
// and only moves when the visitor presses the step buttons.

import { atom } from "ilha";
import {
  Camera,
  Check,
  ChevronLeft,
  ChevronRight,
  CircleCheck,
  FileCheck,
  GitCommitHorizontal,
  LoaderCircle,
  Pause,
  Play,
  Rocket,
  RotateCcw,
  type IconNode,
} from "lucide";
import { Lucide } from "./ui";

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
    id: "commit",
    title: "Commit received",
    detail: "Your agent pushed 12 files to booking.",
    log: "commit 9f3a2c1 · 12 files · main",
    time: "0:00",
    icon: GitCommitHorizontal,
  },
  {
    id: "checks",
    title: "Checks",
    detail: "Tests pass; every deploy is checked before it goes live.",
    log: "14 checks passed · 0 failed",
    time: "0:18",
    icon: FileCheck,
  },
  {
    id: "screenshot",
    title: "Agent screenshot",
    detail: "The agent opens the live app and screenshots its own work.",
    log: "look: signup flow OK · no console errors",
    time: "0:41",
    icon: Camera,
  },
  {
    id: "deploy",
    title: "Deploy",
    detail: "Database, files, cron and realtime cut over together.",
    log: "deploy d-214 · 0 downtime",
    time: "0:52",
    icon: Rocket,
  },
  {
    id: "live",
    title: "Live",
    detail: "Serving at the app's outer.now address.",
    log: "https://booking.outer.now · 200 OK",
    time: "1:04",
    icon: CircleCheck,
  },
];
const STEP_MS = 1600;

function reducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}
export function DeployTimeline() {
  // Index of the step currently in progress; every earlier step is done.
  // -1 (queued) only exists pre-hydration; STEPS.length means finished.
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

  // Kick off once, on hydration. Server render shows the queued frame;
  // reduced-motion visitors get the finished card with manual stepping.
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
          return (
            <li class="flex gap-3">
              <div class="flex flex-col items-center">
                <span
                  class={
                    "tl-node" +
                    (isComplete ? " is-done" : isActive ? " is-active" : "")
                  }
                  aria-hidden="true"
                >
                  {isComplete ? (
                    <Lucide node={Check} size={15} />
                  ) : isActive ? (
                    <Lucide node={LoaderCircle} size={15} cls="spin" />
                  ) : (
                    <Lucide node={step.icon} size={15} />
                  )}
                </span>
                {i < STEPS.length - 1 ? (
                  <span
                    class={"tl-rail" + (isComplete ? " is-done" : "")}
                    aria-hidden="true"
                  />
                ) : null}
              </div>
              <div class="min-w-0 flex-1 pb-5">
                <div class="flex items-baseline justify-between gap-2">
                  <p class="text-sm font-semibold">{step.title}</p>
                  <span class="font-mono text-xs opacity-60">{step.time}</span>
                </div>
                {(isComplete || isActive) && (
                  <p class="text-sm opacity-75">{step.detail}</p>
                )}
                {(isComplete || isActive) && (
                  <p class="mt-1 truncate font-mono text-xs opacity-60">
                    {isActive ? "working…" : step.log}
                  </p>
                )}
              </div>
            </li>
          );
        })}
      </ol>

      {finished ? (
        <div class="alert alert-success mt-1 gap-2 py-2.5" role="status">
          <span class="live-dot" aria-hidden="true" />
          <span class="font-mono text-sm">booking.outer.now is live</span>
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

      <div class="mt-3 flex flex-wrap items-center gap-2">
        {playing() ? (
          <button type="button" class="btn btn-sm btn-outline gap-1.5" onclick={pause}>
            <Lucide node={Pause} size={14} />
            Pause
          </button>
        ) : (
          <button
            type="button"
            class="btn btn-sm btn-outline gap-1.5"
            disabled={finished}
            onclick={play}
          >
            <Lucide node={Play} size={14} />
            {active() <= 0 ? "Play" : "Resume"}
          </button>
        )}
        <button
          type="button"
          class="btn btn-sm btn-ghost gap-1"
          aria-label="Previous stage"
          disabled={finished || active() <= 0}
          onclick={() => {
            pause();
            active.set(Math.max(0, active() - 1));
          }}
        >
          <Lucide node={ChevronLeft} size={14} />
          Back
        </button>
        <button
          type="button"
          class="btn btn-sm btn-ghost gap-1"
          aria-label="Next stage"
          disabled={finished}
          onclick={() => {
            pause();
            active.set(Math.min(STEPS.length, active() + 1));
          }}
        >
          Next
          <Lucide node={ChevronRight} size={14} />
        </button>
        <button
          type="button"
          class="btn btn-sm btn-ghost ml-auto gap-1.5"
          onclick={replay}
        >
          <Lucide node={RotateCcw} size={14} />
          Replay
        </button>
      </div>
    </div>
  );
}
