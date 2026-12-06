// Landing hero panel: one request, five build steps, one result pane.
// Every region has a fixed size, so the panel never changes height while
// it plays: steps are single lines, and the result pane swaps the build
// log for the finished app in place. Plays once on load; reduced motion
// renders the finished state.
// All user-visible copy comes in through props (per-locale dictionaries in
// ./copy/); this file holds no English of its own.

import { atom, h } from "ilha";
import { Check, type IconNode } from "lucide";
import type { LandingCopy } from "./copy/en";

type PanelCopy = LandingCopy["panel"];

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
      {node.map(([tag, attrs], i) =>
        h(tag as "path" | "circle" | "rect" | "line" | "polyline" | "polygon" | "ellipse", {
          ...attrs,
          key: i,
        }),
      )}
    </svg>
  );
}

const STEP_MS = 1100;

function reducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

function BakeryApp({ t }: { t: PanelCopy }) {
  return (
    <div class="bakery" aria-label={t.finishedApp}>
      <div class="bakery-head">
        <p class="bakery-name">{t.bakeryName}</p>
        <p class="bakery-sub">{t.bakerySub}</p>
      </div>
      <ul class="bakery-list">
        {t.loaves.map((l) => (
          <li key={l.name} class="bakery-row">
            <span class="bakery-loaf">{l.name}</span>
            <span class="bakery-price">{l.price}</span>
            {l.left ? (
              <span class="bakery-order">{t.order}</span>
            ) : (
              <span class="bakery-sold">{t.soldOut}</span>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

export function DeployTimeline({ t }: { t: PanelCopy }) {
  // -1 before hydration; 0..STEPS.length-1 while building; STEPS.length when live.
  const steps = t.steps;
  const at = atom(steps.length);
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
      if (next < steps.length) {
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

  const live = at() >= steps.length;
  const done = steps.filter((_, i) => i < at());

  return (
    <div class="panel">
      <div class="panel-bar">
        <span class="panel-label">{t.session}</span>
        <span class={live ? "panel-status is-live" : "panel-status"}>
          <span class="panel-dot" aria-hidden="true" />
          {live ? t.live : t.building}
        </span>
      </div>

      <p class="panel-ask">{t.ask}</p>

      <ol class="panel-steps" aria-label={t.whatDid}>
        {steps.map((s, i) => {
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
            <BakeryApp t={t} />
          </div>
        ) : (
          <ul class="panel-log" aria-label={t.buildLog}>
            {done.slice(-4).map((s) => (
              <li key={s.log}>
                <span class="panel-log-time">{s.time}</span> {s.log}
              </li>
            ))}
            <li class="panel-log-now">
              {steps[Math.max(0, Math.min(at(), steps.length - 1))].title}…
            </li>
          </ul>
        )}
      </div>

      <div class="panel-foot">
        <span>{t.sampleRun}</span>
        <button type="button" class="panel-replay" onclick={run}>
          {t.replay}
        </button>
      </div>
    </div>
  );
}
