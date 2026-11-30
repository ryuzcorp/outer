// Landing hero panel: one request, five build steps, one result pane.
// Every region has a fixed size, so the panel never changes height while
// it plays: steps are single lines, and the result pane swaps the build
// log for the finished app in place. Plays once on load; reduced motion
// renders the finished state.

import { atom, h } from "ilha";
import { Check, type IconNode } from "lucide";

function Icon({ node, size = 13 }: { node: IconNode; size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2.25"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      {node.map(([tag, attrs], i) => h(tag, { ...attrs, key: i }))}
    </svg>
  );
}

interface Step {
  title: string;
  log: string;
  time: string;
}

const STEPS: Step[] = [
  { title: "Read the request", log: "pre-order page · pickup slots · order email", time: "0:03" },
  { title: "Created the app", log: "maple-street-bakery · 14 files", time: "0:12" },
  { title: "Added a database and sign-in", log: "tables: loaves, slots, orders", time: "0:27" },
  { title: "Checked the build", log: "check passed · screenshot looks right", time: "0:45" },
  { title: "Deployed", log: "maple-street-bakery.outer.now · 200", time: "0:58" },
];

const STEP_MS = 1100;

const LOAVES = [
  { name: "Country sourdough", price: "$9", left: "12 left" },
  { name: "Seeded rye", price: "$10", left: "5 left" },
  { name: "Morning buns, 4", price: "$12", left: null },
];

function reducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

function BakeryApp() {
  return (
    <div class="bakery" aria-label="The finished app: Maple Street Bakery pre-orders">
      <div class="bakery-head">
        <p class="bakery-name">Maple Street Bakery</p>
        <p class="bakery-sub">Saturday pickup, 9 to 12</p>
      </div>
      <ul class="bakery-list">
        {LOAVES.map((l) => (
          <li key={l.name} class="bakery-row">
            <span class="bakery-loaf">{l.name}</span>
            <span class="bakery-price">{l.price}</span>
            {l.left ? (
              <span class="bakery-order">Order</span>
            ) : (
              <span class="bakery-sold">Sold out</span>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

export function DeployTimeline() {
  // -1 before hydration; 0..STEPS.length-1 while building; STEPS.length when live.
  const at = atom(STEPS.length);
  const started = atom(false);
  const token = atom(0);

  function run(): void {
    const mine = token() + 1;
    token.set(mine);
    at.set(0);
    const tick = () => {
      if (token() !== mine) {
        return;
      }
      const next = at() + 1;
      at.set(next);
      if (next < STEPS.length) {
        window.setTimeout(tick, STEP_MS);
      }
    };
    window.setTimeout(tick, STEP_MS);
  }

  if (typeof window !== "undefined" && !started()) {
    started.set(true);
    if (!reducedMotion()) {
      run();
    }
  }

  const live = at() >= STEPS.length;
  const done = STEPS.filter((_, i) => i < at());

  return (
    <div class="panel">
      <div class="panel-bar">
        <span class="panel-label">Agent session</span>
        <span class={live ? "panel-status is-live" : "panel-status"}>
          <span class="panel-dot" aria-hidden="true" />
          {live ? "Live" : "Building"}
        </span>
      </div>

      <p class="panel-ask">
        Make a pre-order page for Maple Street Bakery. Saturday pickup, 9 to 12.
        Email me each order.
      </p>

      <ol class="panel-steps" aria-label="What the agent did">
        {STEPS.map((s, i) => {
          const state = i < at() ? "is-done" : i === at() ? "is-active" : "is-todo";
          return (
            <li key={s.title} class={`panel-step ${state}`}>
              <span class="panel-mark" aria-hidden="true">
                {state === "is-done" ? <Icon node={Check} /> : null}
              </span>
              <span class="panel-step-title">{s.title}</span>
              <span class="panel-step-time">{state === "is-todo" ? "" : s.time}</span>
            </li>
          );
        })}
      </ol>

      <div class="panel-result" aria-live="polite">
        {live ? (
          <div class="panel-app">
            <p class="panel-url">
              <span class="panel-dot is-on" aria-hidden="true" />
              maple-street-bakery.outer.now
            </p>
            <BakeryApp />
          </div>
        ) : (
          <ul class="panel-log" aria-label="Build log">
            {done.slice(-4).map((s) => (
              <li key={s.log}>
                <span class="panel-log-time">{s.time}</span> {s.log}
              </li>
            ))}
            <li class="panel-log-now">{STEPS[Math.max(0, Math.min(at(), STEPS.length - 1))].title}…</li>
          </ul>
        )}
      </div>

      <div class="panel-foot">
        <span>Sample run, about a minute</span>
        <button type="button" class="panel-replay" onclick={run}>
          Replay
        </button>
      </div>
    </div>
  );
}
