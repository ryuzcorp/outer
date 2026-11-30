// Lab A chat-replay island: a short ask → build → live-link story that
// replays on load. SSR renders the finished state (every row visible), so
// no-JS and reduced-motion visitors see the whole story; on hydration the
// island rewinds to the start and steps through it unless the OS prefers
// reduced motion. A Replay button restarts the sequence.

import { atom, watch } from "ilha";

const MCP_URL = "https://outer.now/mcp";

interface BuildStep {
  label: string;
  detail: string;
}

const STEPS: BuildStep[] = [
  { label: "Created the app", detail: "lunch-orders · database tables for teams, orders, votes" },
  { label: "Added team sign-in", detail: "people join with an email link — no passwords to manage" },
  { label: "Set up the 11am reminder", detail: "a scheduled job emails everyone the daily order" },
  { label: "Checked the deploy", detail: "every change is verified before it goes live" },
  { label: "Deployed", detail: "live link ready to share" },
];
// Step cadence: user bubble, then one build row at a time, then the card.
const STEP_MS = 850;

export function ChatReplay() {
  // SSR-first: start finished so the static HTML is the whole story.
  const shown = atom(STEPS.length + 2);
  const total = STEPS.length + 2;

  watch.once(() => {
    // SSR renders the finished state above; only rewind-and-replay in the
    // browser, where `window` exists.
    if (typeof window === "undefined") return;
    let timers: number[] = [];
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    const play = () => {
      for (const t of timers) window.clearTimeout(t);
      timers = [];
      if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
        shown.set(total);
        return;
      }
      shown.set(0);
      for (let i = 1; i <= total; i++) {
        timers.push(window.setTimeout(() => shown.set(i), i * STEP_MS));
      }
    };
    if (!reduced) play();
    const root = document.querySelector("[data-chat-replay]");
    root?.querySelector("button[data-replay]")?.addEventListener("click", play);
  });

  const n = shown();
  return (
    <div data-chat-replay class="flex flex-col gap-3" aria-live="polite" aria-label="Example: asking an AI agent to build a lunch-order app">
      {n >= 1 && (
        <div class="chat-step flex justify-end" key="q">
          <div class="chat chat-end w-full">
            <div class="chat-bubble bg-neutral text-neutral-content">
              Can you make an app where our team orders lunch together? People should sign in, and remind us every day at 11.
            </div>
          </div>
        </div>
      )}
      {n >= 2 && (
        <div class="chat-step flex justify-start" key="a">
          <div class="chat chat-start w-full">
            <div class="chat-bubble bg-base-100 border border-base-300">On it — building lunch-orders now. I’ll check it and put it live.</div>
          </div>
        </div>
      )}
      {STEPS.map((s, i) => {
        const idx = i + 3;
        if (n < idx) return null;
        const last = idx === total;
        return (
          <div class="chat-step flex items-start gap-2.5 rounded-2xl border border-base-300 bg-base-100 px-3 py-2.5" key={s.label}>
            <span class="inline-flex size-5 shrink-0 items-center justify-center rounded-full bg-success text-success-content" aria-hidden="true">
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round">
                <path d="M20 6 9 17l-5-5" />
              </svg>
            </span>
            <div class="min-w-0">
              <p class="text-sm font-medium leading-tight">{s.label}</p>
              <p class="truncate text-xs opacity-60">{s.detail}</p>
            </div>
            {last && (
              <span class="badge badge-success badge-sm ml-auto shrink-0 self-center">live</span>
            )}
          </div>
        );
      })}
      {n >= total && (
        <div class="chat-step overflow-hidden rounded-2xl border border-base-300 bg-base-100" key="card">
          <div class="flex items-center gap-2 border-b border-base-200 px-4 py-2.5">
            <span class="live-dot inline-block size-2 rounded-full bg-success" aria-hidden="true" />
            <p class="font-mono text-sm font-medium">lunch-orders.outer.now</p>
            <span class="badge badge-success badge-sm ml-auto">live</span>
          </div>
          <div class="space-y-2 px-4 py-3" aria-label="Preview of the lunch-orders app">
            <p class="text-sm font-semibold">Friday lunch — 3 votes so far</p>
            {[
              { name: "Ramen", votes: "4 votes", width: "w-4/5" },
              { name: "Tacos", votes: "3 votes", width: "w-3/5" },
              { name: "Salad", votes: "1 vote", width: "w-1/5" },
            ].map((o) => (
              <div key={o.name}>
                <div class="flex items-baseline justify-between text-xs">
                  <span class="font-medium">{o.name}</span>
                  <span class="opacity-60">{o.votes}</span>
                </div>
                <div class="mt-0.5 h-2 overflow-hidden rounded-full bg-base-200">
                  <div class={`vote-bar h-full rounded-full bg-gradient-to-r from-[#4634FF] to-[#34A5FF] ${o.width}`} />
                </div>
              </div>
            ))}
            <div class="flex items-center gap-2 pt-1">
              <span class="btn btn-brand btn-sm">Vote for tacos</span>
              <span class="text-xs opacity-60">Signed in as priya@studio.co</span>
            </div>
          </div>
          <div class="flex items-center justify-between gap-2 border-t border-base-200 bg-base-200/60 px-4 py-2.5">
            <p class="font-mono text-xs opacity-70">{MCP_URL}</p>
            <button type="button" data-replay class="btn btn-ghost btn-sm">
              Replay
            </button>
          </div>
        </div>
      )}
      {n < total && (
        <div class="flex items-center gap-2 px-1 text-sm opacity-60" key="typing" aria-hidden="true">
          <span class="flex gap-1">
            <span class="typing-dot inline-block size-1.5 rounded-full bg-current" />
            <span class="typing-dot inline-block size-1.5 rounded-full bg-current" />
            <span class="typing-dot inline-block size-1.5 rounded-full bg-current" />
          </span>
          your agent is building…
        </div>
      )}
    </div>
  );
}
