// Concept B hero mosaic: six hand-built mini app mockups, each tagged
// with the one-sentence prompt that made it. Visitors filter by category
// or cycle through the prompts; the cycled card gets a spotlight ring
// and its prompt reads out in the banner (aria-live).
import { atom } from "ilha";
import { ShuffleIcon, StarIcon } from "./icons.tsx";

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
    <span class="inline-flex items-center gap-0.5 text-amber-500" aria-hidden="true">
      {Array.from({ length: total }, (_, i) => (
        <span key={i} class={i < filled ? "" : "opacity-25"}>
          <StarIcon size={11} />
        </span>
      ))}
    </span>
  );
}

function Frame({ demo, children }: { demo: Demo; children?: unknown }) {
  return (
    <div class="overflow-hidden rounded-xl border border-base-300 bg-base-100">
      <div class="flex items-center gap-1.5 border-b border-base-200 bg-base-200/60 px-3 py-2" aria-hidden="true">
        <span class="size-2 rounded-full bg-base-300" />
        <span class="size-2 rounded-full bg-base-300" />
        <span class="size-2 rounded-full bg-base-300" />
        <span class="ml-1 min-w-0 flex-1 truncate rounded-md bg-base-100 px-2 py-0.5 font-mono text-[10px] text-base-content/70">
          {demo.slug}.outer.now
        </span>
      </div>
      <div class="min-h-36 p-3">{children}</div>
    </div>
  );
}

function Mock({ id }: { id: string }) {
  if (id === "chores") {
    const rows = [
      { name: "Maya", stars: 4 },
      { name: "Leo", stars: 3 },
      { name: "Noah", stars: 5 },
    ];
    return (
      <div>
        <p class="mb-2 text-[11px] font-semibold">This week</p>
        <ul class="flex flex-col gap-1.5">
          {rows.map((r) => (
            <li
              key={r.name}
              class="flex items-center justify-between rounded-lg bg-base-200/70 px-2 py-1.5 text-[11px]"
            >
              <span class="font-medium">{r.name}</span>
              <Stars filled={r.stars} />
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "standup") {
    const cols = [
      { title: "Yesterday", items: ["Shipped signup", "Fixed login"] },
      { title: "Today", items: ["RSVP page"] },
      { title: "Blocked", items: ["Logo file"] },
    ];
    return (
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
    );
  }
  if (id === "signup") {
    const names = ["Priya S.", "Tom H.", "Ana R.", "Jo K.", "+ 10 more"];
    return (
      <div>
        <div class="mb-2 flex items-center justify-between text-[11px]">
          <span class="font-semibold">14 of 20 spots taken</span>
          <span class="badge badge-primary badge-xs">6 left</span>
        </div>
        <progress class="progress progress-primary mb-2 h-1.5 w-full" value="14" max="20" aria-label="14 of 20 spots taken" />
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
      { name: "Country sourdough", left: 12 },
      { name: "Seeded rye", left: 5 },
      { name: "Morning buns ×4", left: 0 },
    ];
    return (
      <div>
        <p class="mb-2 text-[11px] font-semibold">Saturday run · pickup 9–12</p>
        <ul class="flex flex-col gap-1.5">
          {items.map((t) => (
            <li
              key={t.name}
              class="flex items-center justify-between rounded-lg bg-base-200/70 px-2 py-1.5 text-[11px]"
            >
              <span class="font-medium">{t.name}</span>
              {t.left > 0 ? (
                <span class="badge badge-success badge-xs">{t.left} left</span>
              ) : (
                <span class="badge badge-ghost badge-xs">sold out</span>
              )}
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "bookclub") {
    const books = [
      { title: "The Berry Pickers", note: "8/8 finished", bar: "w-full bg-success" },
      { title: "Martyr!", note: "5/8 finished", bar: "w-[62%] bg-primary" },
      { title: "James", note: "up next", bar: "w-[12%] bg-primary" },
    ];
    return (
      <div class="flex flex-col gap-2">
        {books.map((b) => (
          <div key={b.title}>
            <div class="mb-0.5 flex items-baseline justify-between text-[11px]">
              <span class="font-medium">{b.title}</span>
              <span class="opacity-60">{b.note}</span>
            </div>
            <div class="h-1.5 overflow-hidden rounded-full bg-base-200" role="img" aria-label={`${b.title}: ${b.note}`}>
              <div class={`h-full rounded-full ${b.bar}`} />
            </div>
          </div>
        ))}
      </div>
    );
  }
  // rsvp
  return (
    <div>
      <p class="mb-2 text-[11px] font-semibold">Elena &amp; Sam · June 13</p>
      <div class="mb-2 flex gap-1.5" aria-hidden="true">
        <span class="rounded-full bg-primary px-2.5 py-1 text-[10px] font-semibold text-primary-content">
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
            class={`rounded-lg border px-2 py-1 ${i === 0 ? "border-primary font-semibold" : "border-base-300 opacity-70"}`}
          >
            {m}
          </span>
        ))}
      </div>
    </div>
  );
}

export function Mosaic() {
  const filter = atom<"All" | Category>("All");
  const cursor = atom(0);

  const visible = () => {
    const f = filter();
    return f === "All" ? DEMOS : DEMOS.filter((d) => d.category === f);
  };
  const featured = () => {
    const list = visible();
    return list[list.length === 0 ? 0 : cursor() % list.length];
  };

  return (
    <div>
      <div class="mb-4 flex flex-wrap items-center justify-center gap-2" role="group" aria-label="Filter ideas by category">
        {FILTERS.map((f) => (
          <button
            key={f}
            type="button"
            class={filter() === f ? "btn btn-primary btn-sm" : "btn btn-outline btn-sm"}
            aria-pressed={filter() === f ? "true" : "false"}
            onclick={() => {
              filter.set(f);
              cursor.set(0);
            }}
          >
            {f}
          </button>
        ))}
      </div>

      <div
        class="mx-auto mb-8 flex max-w-2xl flex-col items-center gap-3 rounded-box border border-base-300 bg-base-100 px-5 py-4 text-center lift sm:flex-row sm:text-left"
        aria-live="polite"
      >
        <div class="min-w-0 flex-1">
          <p class="text-xs font-semibold uppercase tracking-widest text-primary">Try asking for this</p>
          <p class="mt-1 text-base font-medium leading-snug">“{featured().prompt}”</p>
          <p class="mt-1 font-mono text-xs opacity-60">
            → {featured().slug}.outer.now
          </p>
        </div>
        <button
          type="button"
          class="btn btn-neutral btn-sm shrink-0"
          onclick={() => cursor.set(cursor() + 1)}
          aria-label="Show the next idea"
        >
          <ShuffleIcon size={15} /> Next idea
        </button>
      </div>

      <div class="grid gap-5 sm:grid-cols-2 xl:grid-cols-3">
        {visible().map((demo) => {
          const isFeatured = demo.id === featured().id;
          return (
            <article
              key={demo.id}
              class={`flex flex-col gap-2.5 rounded-box border bg-base-200/50 p-3 lift-hover ${isFeatured ? "spotlight border-primary" : "border-base-300"}`}
            >
              <Frame demo={demo}>
                <Mock id={demo.id} />
              </Frame>
              <div class="px-1 pb-1">
                <div class="mb-1 flex items-center justify-between gap-2">
                  <h3 class="text-sm font-semibold">{demo.name}</h3>
                  <span class="badge badge-accent badge-soft badge-sm shrink-0">{demo.category}</span>
                </div>
                <p class="text-[13px] leading-snug opacity-75">“{demo.prompt}”</p>
              </div>
            </article>
          );
        })}
      </div>
    </div>
  );
}
