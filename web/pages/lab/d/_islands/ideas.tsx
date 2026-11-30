// Lab D ideas island: six prompt-built app mockups in a masonry column
// layout, each led by the sentence that made it. Visitors filter by
// category or cycle through the prompts; the cycled card is marked with
// an ink border and its prompt reads out in the banner (aria-live).

import { atom, h } from "ilha";
import { Check, Copy, Star, type IconNode } from "lucide";

function Glyph({ node, size = 14 }: { node: IconNode; size?: number }) {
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
      aria-hidden="true"
    >
      {node.map(([tag, attrs], i) => h(tag, { ...attrs, key: i }))}
    </svg>
  );
}

type Category = "Home" | "Work" | "Community" | "Business";

interface Demo {
  id: string;
  name: string;
  slug: string;
  category: Category;
  prompt: string;
}

const FILTERS: Array<"All" | Category> = ["All", "Home", "Work", "Community", "Business"];

const DEMOS: Demo[] = [
  {
    id: "chores",
    name: "Family chore chart",
    slug: "sunnyvale-chores",
    category: "Home",
    prompt: "Make a chore chart for our family where the kids earn stars each week.",
  },
  {
    id: "standup",
    name: "Team standup board",
    slug: "acme-standup",
    category: "Work",
    prompt: "A standup board where our team posts an update every morning.",
  },
  {
    id: "signup",
    name: "Yoga class sign-up",
    slug: "saturday-yoga",
    category: "Community",
    prompt: "A sign-up sheet for my Saturday yoga class with 20 spots.",
  },
  {
    id: "bakery",
    name: "Bakery pre-orders",
    slug: "maple-street-bakery",
    category: "Business",
    prompt: "Take pre-orders for our bakery's Saturday sourdough run.",
  },
  {
    id: "bookclub",
    name: "Book-club tracker",
    slug: "chapter-and-verse",
    category: "Community",
    prompt: "Track what our book club is reading and who has finished.",
  },
  {
    id: "rsvp",
    name: "Wedding RSVP",
    slug: "elena-and-sam",
    category: "Home",
    prompt: "An RSVP page for our wedding with meal choices.",
  },
];

function Stars({ filled, total = 5 }: { filled: number; total?: number }) {
  return (
    <span class="inline-flex items-center gap-0.5" aria-label={`${filled} of ${total} stars`}>
      {Array.from({ length: total }, (_, i) => (
        <span key={i} class={i < filled ? "text-amber-500" : "text-base-300"} aria-hidden="true">
          <Glyph node={Star} size={12} />
        </span>
      ))}
    </span>
  );
}

function Frame({ demo, children }: { demo: Demo; children?: unknown }) {
  return (
    <div class="overflow-hidden rounded-lg border border-base-300 bg-base-100">
      <div class="flex items-baseline justify-between gap-2 border-b border-base-300 bg-base-200/60 px-3 py-2">
        <p class="truncate text-[13px] font-semibold">{demo.name}</p>
        <p class="shrink-0 font-mono text-[11px] opacity-60">{demo.slug}.outer.now</p>
      </div>
      <div class="p-3">{children}</div>
    </div>
  );
}

function Mock({ id }: { id: string }) {
  if (id === "chores") {
    const rows = [
      { name: "Maya", note: "tidy room ×3", stars: 4 },
      { name: "Leo", note: "dishes ×2", stars: 3 },
      { name: "Noah", note: "bins + dog walk", stars: 5 },
    ];
    return (
      <div>
        <p class="mb-2 text-[11px] font-semibold">Week of Nov 24 · 12 stars so far</p>
        <ul class="flex flex-col gap-1.5">
          {rows.map((r) => (
            <li
              key={r.name}
              class="flex items-center justify-between gap-2 rounded-lg bg-base-200/70 px-2 py-1.5 text-[11px]"
            >
              <span>
                <span class="font-medium">{r.name}</span>
                <span class="opacity-60"> · {r.note}</span>
              </span>
              <Stars filled={r.stars} />
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "standup") {
    const cols = [
      { title: "Yesterday", items: ["Shipped signup flow", "Fixed login redirect"] },
      { title: "Today", items: ["RSVP page review", "Bakery slots copy"] },
      { title: "Blocked", items: ["Waiting on logo file"] },
    ];
    return (
      <div>
        <p class="mb-2 text-[11px] font-semibold">Monday, Nov 30 · 6 people posted</p>
        <div class="grid grid-cols-3 gap-1.5">
          {cols.map((c) => (
            <div key={c.title} class="rounded-lg bg-base-200/70 p-1.5">
              <p class="mb-1 text-[9px] font-semibold uppercase tracking-wide opacity-60">{c.title}</p>
              {c.items.map((t) => (
                <p key={t} class="mb-1 rounded bg-base-100 px-1 py-0.5 text-[10px] leading-tight last:mb-0">
                  {t}
                </p>
              ))}
            </div>
          ))}
        </div>
      </div>
    );
  }
  if (id === "signup") {
    const names = ["Priya S.", "Tom H.", "Ana R.", "Jo K.", "Mara L.", "+ 9 more"];
    return (
      <div>
        <div class="mb-2 flex items-center justify-between text-[11px]">
          <span class="font-semibold">14 of 20 spots taken</span>
          <span class="rounded-full bg-success/15 px-2 py-0.5 text-[10px] font-semibold text-success">6 left</span>
        </div>
        <progress class="progress progress-primary mb-2 h-1.5 w-full" value="14" max="20" aria-label="14 of 20 spots taken" />
        <p class="mb-1.5 text-[11px] opacity-60">Next class: Saturday 9:00 AM, waitlist opens at 14</p>
        <ul class="flex flex-wrap gap-1">
          {names.map((n) => (
            <li key={n} class="rounded-full bg-base-200 px-2 py-0.5 text-[10px] font-medium">
              {n}
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "bakery") {
    const items = [
      { name: "Country sourdough", note: "baked 6 AM", left: 12 },
      { name: "Seeded rye", note: "baked 6 AM", left: 5 },
      { name: "Morning buns ×4", note: "tomorrow", left: 0 },
    ];
    return (
      <div>
        <p class="mb-2 text-[11px] font-semibold">Saturday run · pickup 9:00–12:00</p>
        <ul class="flex flex-col gap-1.5">
          {items.map((t) => (
            <li
              key={t.name}
              class="flex items-center justify-between gap-2 rounded-lg bg-base-200/70 px-2 py-1.5 text-[11px]"
            >
              <span>
                <span class="font-medium">{t.name}</span>
                <span class="opacity-60"> · {t.note}</span>
              </span>
              {t.left > 0 ? (
                <span class="rounded-full bg-success/15 px-2 py-0.5 text-[10px] font-semibold text-success">{t.left} left</span>
              ) : (
                <span class="rounded-full bg-base-200 px-2 py-0.5 text-[10px] font-medium opacity-60">sold out</span>
              )}
            </li>
          ))}
        </ul>
        <p class="mt-2 text-[11px] opacity-60">17 orders in · pay at pickup</p>
      </div>
    );
  }
  if (id === "bookclub") {
    const books = [
      { title: "The Berry Pickers", note: "8 of 8 finished", bar: "w-full bg-success" },
      { title: "Martyr!", note: "5 of 8 finished", bar: "w-[62%] bg-primary" },
      { title: "James", note: "up next · Dec 12", bar: "w-[12%] bg-primary" },
    ];
    return (
      <div>
        <p class="mb-2 text-[11px] font-semibold">Chapter &amp; Verse · meets Dec 12</p>
        <div class="flex flex-col gap-2">
          {books.map((b) => (
            <div key={b.title}>
              <div class="mb-0.5 flex items-baseline justify-between gap-2 text-[11px]">
                <span class="font-medium">{b.title}</span>
                <span class="shrink-0 opacity-60">{b.note}</span>
              </div>
              <div class="h-1.5 overflow-hidden rounded-full bg-base-200" role="img" aria-label={`${b.title}: ${b.note}`}>
                <div class={`h-full rounded-full ${b.bar}`} />
              </div>
            </div>
          ))}
        </div>
      </div>
    );
  }
  // rsvp
  return (
    <div>
      <p class="mb-1 text-[11px] font-semibold">Elena &amp; Sam · June 13, 4 PM</p>
      <p class="mb-2 text-[11px] opacity-60">64 of 80 replied · deadline May 1</p>
      <div class="mb-2 flex gap-1.5" aria-hidden="true">
        <span class="rounded-full bg-neutral px-2.5 py-1 text-[10px] font-semibold text-neutral-content">
          Joyfully accepts
        </span>
        <span class="rounded-full bg-base-200 px-2.5 py-1 text-[10px] font-medium opacity-70">
          Regretfully declines
        </span>
      </div>
      <div class="flex gap-1.5 text-[10px]" aria-hidden="true">
        {["Chicken", "Fish", "Veg"].map((m, i) => (
          <span
            key={m}
            class={`rounded-lg border px-2 py-1 ${i === 0 ? "border-neutral font-semibold" : "border-base-300 opacity-70"}`}
          >
            {m}
          </span>
        ))}
      </div>
    </div>
  );
}

export function Ideas() {
  const filter = atom<"All" | Category>("All");

  const visible = () => {
    const f = filter();
    return f === "All" ? DEMOS : DEMOS.filter((d) => d.category === f);
  };

  return (
    <div>
      <div class="mb-8 flex flex-wrap items-center gap-x-5 gap-y-2" role="group" aria-label="Filter ideas by category">
        {FILTERS.map((f) => (
          <button
            key={f}
            type="button"
            class="filter-btn"
            aria-pressed={filter() === f ? "true" : "false"}
            onclick={() => filter.set(f)}
          >
            {f}
          </button>
        ))}
      </div>

      <div class="masonry">
        {visible().map((demo) => {
          return (
            <article
              key={demo.id}
              class="rounded-xl border border-base-300 bg-base-100 p-3"
            >
              <p class="prompt-quote mb-3 text-[15px] font-medium leading-snug">“{demo.prompt}”</p>
              <Frame demo={demo}>
                <Mock id={demo.id} />
              </Frame>
              <p class="mt-2 px-1 font-mono text-[11px] opacity-60">{demo.category}</p>
            </article>
          );
        })}
      </div>
    </div>
  );
}

export function CopyMcp({ id }: { id?: string }) {
  const MCP_URL = "https://outer.now/mcp";
  const copied = atom(false);
  const inputId = id ?? "lab-d-mcp-url";
  return (
    <div class="mcp-row flex w-full max-w-xl flex-row items-center gap-2">
      <label class="sr-only" for={inputId}>
        The address your agent connects to
      </label>
      <input
        id={inputId}
        type="text"
        readonly
        value={MCP_URL}
        class="input input-bordered min-w-0 flex-1 bg-base-100 font-mono text-sm"
        onclick={(e: Event) => (e.target as HTMLInputElement).select()}
      />
      <button
        type="button"
        class={copied() ? "btn btn-success shrink-0 px-4" : "btn btn-neutral shrink-0 px-4"}
        onclick={() => {
          const done = () => {
            copied.set(true);
            window.setTimeout(() => copied.set(false), 1600);
          };
          if (navigator.clipboard?.writeText) {
            navigator.clipboard.writeText(MCP_URL).then(done, () => {});
          } else {
            const area = document.createElement("textarea");
            area.value = MCP_URL;
            document.body.appendChild(area);
            area.select();
            document.execCommand("copy");
            document.body.removeChild(area);
            done();
          }
        }}
      >
        <Glyph node={copied() ? Check : Copy} />
        {copied() ? "Copied" : "Copy"}
      </button>
    </div>
  );
}
