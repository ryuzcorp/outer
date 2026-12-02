// Landing ideas island: six apps, each led by the sentence that made it and
// drawn in its own colors (real apps don't share Outer's palette).
// Visitors filter by who the app is for. Also exports the MCP copy chip.

import { atom, h } from "ilha";
import { ArrowUpRight, Check, Copy, type IconNode } from "lucide";

function Glyph({ node, size = 14 }: { node: IconNode; size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.75"
      stroke-linecap="round"
      stroke-linejoin="round"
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
  tone: string;
  category: Category;
  prompt: string;
}

const FILTERS: Array<"All" | Category> = ["All", "Home", "Work", "Community", "Business"];

const DEMOS: Demo[] = [
  {
    id: "chores",
    name: "Chore chart",
    slug: "okafor-chores",
    tone: "t-sun",
    category: "Home",
    prompt: "Make a chore chart for our family where the kids earn stars each week.",
  },
  {
    id: "bakery",
    name: "Maple Street Bakery",
    slug: "maple-street-bakery",
    tone: "t-clay",
    category: "Business",
    prompt: "Take pre-orders for our bakery's Saturday sourdough run.",
  },
  {
    id: "signup",
    name: "Saturday yoga",
    slug: "saturday-yoga",
    tone: "t-sage",
    category: "Community",
    prompt: "A sign-up sheet for my Saturday yoga class with 20 spots and a waitlist.",
  },
  {
    id: "standup",
    name: "Standup",
    slug: "fieldnotes-standup",
    tone: "t-slate",
    category: "Work",
    prompt: "A board where our team posts what they did yesterday and what's next.",
  },
  {
    id: "rsvp",
    name: "Elena & Sam",
    slug: "elena-and-sam",
    tone: "t-rose",
    category: "Home",
    prompt: "An RSVP page for our wedding with meal choices.",
  },
  {
    id: "bookclub",
    name: "Chapter & Verse",
    slug: "chapter-and-verse",
    tone: "t-plum",
    category: "Community",
    prompt: "Track what our book club is reading and who has finished.",
  },
];

function Mock({ id }: { id: string }) {
  if (id === "chores") {
    const rows = [
      { name: "Maya", task: "Tidy room", stars: 4 },
      { name: "Leo", task: "Dishes", stars: 3 },
      { name: "Noah", task: "Walk Biscuit", stars: 5 },
    ];
    return (
      <div class="mock-body">
        <p class="mock-caption">Week of Nov 24</p>
        <ul class="mock-rows">
          {rows.map((r) => (
            <li key={r.name} class="mock-row">
              <span>
                <b>{r.name}</b> <span class="mock-dim">{r.task}</span>
              </span>
              <span class="mock-stars" aria-label={`${r.stars} of 5 stars`}>
                {"★".repeat(r.stars)}
                <span class="mock-dim">{"★".repeat(5 - r.stars)}</span>
              </span>
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "bakery") {
    const items = [
      { name: "Country sourdough", left: "12 left" },
      { name: "Seeded rye", left: "5 left" },
      { name: "Morning buns, 4", left: "Sold out" },
    ];
    return (
      <div class="mock-body">
        <p class="mock-caption">Pickup Saturday, 9 to 12 · 17 orders</p>
        <ul class="mock-rows">
          {items.map((t) => (
            <li key={t.name} class="mock-row">
              <b>{t.name}</b>
              <span class={t.left === "Sold out" ? "mock-dim" : "mock-accent"}>{t.left}</span>
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "signup") {
    return (
      <div class="mock-body">
        <p class="mock-caption">Saturday 9:00 · Hall B</p>
        <p class="mock-big">
          14<span class="mock-dim">/20</span>
        </p>
        <div class="mock-meter" role="img" aria-label="14 of 20 spots taken">
          <span class="mock-meter-fill w-[70%]" />
        </div>
        <p class="mock-foot">Priya, Tom, Ana, Jo and 10 more</p>
      </div>
    );
  }
  if (id === "standup") {
    const posts = [
      { who: "Ines", text: "Shipped the invoice export. Today: reminders." },
      { who: "Dev", text: "Blocked on the logo file from Ana." },
    ];
    return (
      <div class="mock-body">
        <p class="mock-caption">Monday · 6 of 7 posted</p>
        <ul class="mock-posts">
          {posts.map((p) => (
            <li key={p.who}>
              <b>{p.who}</b> {p.text}
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "rsvp") {
    return (
      <div class="mock-body">
        <p class="mock-caption">June 13 · 64 of 80 replied</p>
        <div class="mock-choice">
          <span class="is-on">Joyfully accepts</span>
          <span>Regretfully declines</span>
        </div>
        <div class="mock-choice">
          <span class="is-on">Chicken</span>
          <span>Fish</span>
          <span>Vegetarian</span>
        </div>
      </div>
    );
  }
  const books = [
    { title: "The Berry Pickers", note: "all 8 finished", fill: "w-full" },
    { title: "James", note: "5 of 8", fill: "w-[62%]" },
  ];
  return (
    <div class="mock-body">
      <p class="mock-caption">Next meeting Dec 12</p>
      {books.map((b) => (
        <div key={b.title} class="mock-book">
          <p class="mock-row">
            <b>{b.title}</b>
            <span class="mock-dim">{b.note}</span>
          </p>
          <div class="mock-meter" role="img" aria-label={`${b.title}: ${b.note}`}>
            <span class={`mock-meter-fill ${b.fill}`} />
          </div>
        </div>
      ))}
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
      <div class="filters" role="group" aria-label="Filter ideas by who they're for">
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

      <div class="ideas-grid">
        {visible().map((d) => (
          <a key={d.id} class={`idea ${d.tone}`} href={`https://${d.slug}.outer.now`}>
            <p class="idea-prompt">
              <span class="idea-q" aria-hidden="true">
                “
              </span>
              {d.prompt}”
            </p>
            <div class="mock">
              <div class="mock-head">
                <span class="mock-name">{d.name}</span>
                <span class="mock-link">
                  <span class="mock-slug">{d.slug}.outer.now</span>
                  <Glyph node={ArrowUpRight} size={12} />
                  <span class="sr-only">, open the live app</span>
                </span>
              </div>
              <Mock id={d.id} />
            </div>
          </a>
        ))}
      </div>
    </div>
  );
}

export function CopyMcp({ id, tone = "light" }: { id?: string; tone?: "light" | "dark" }) {
  const MCP_URL = "https://outer.now/mcp";
  const copied = atom(false);
  const inputId = id ?? "landing-mcp";
  const copy = () => {
    const done = () => {
      copied.set(true);
      window.setTimeout(() => copied.set(false), 1600);
    };
    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(MCP_URL).then(done, () => {});
    }
  };
  return (
    <div class={`mcp-chip ${tone === "dark" ? "is-dark" : ""}`}>
      <label class="sr-only" for={inputId}>
        The address your agent connects to
      </label>
      <input
        id={inputId}
        type="text"
        readonly
        value={MCP_URL}
        class="mcp-input"
        onclick={(e: Event) => (e.target as HTMLInputElement).select()}
      />
      <button type="button" class="mcp-copy" onclick={copy}>
        <Glyph node={copied() ? Check : Copy} />
        <span>{copied() ? "Copied" : "Copy"}</span>
      </button>
    </div>
  );
}

const STARTER_PROMPT = `Let's build an app on Outer. First, read Outer's quickstart (docs tool, topic "quickstart").

If I haven't told you what I want, help me find it. Ask me short questions, one at a time: who it's for, what they need to get done, and whether people sign in or get emails. Then suggest two or three small apps that fit and let me pick.

Keep the first version small. Confirm the app's address with me, build it, and send me the live link. Then ask what to change next.`;

export function CopyPrompt() {
  const copied = atom(false);
  const copy = () => {
    const done = () => {
      copied.set(true);
      window.setTimeout(() => copied.set(false), 1600);
    };
    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(STARTER_PROMPT).then(done, () => {});
    }
  };
  return (
    <figure class="starter-card">
      <p id="starter-prompt" class="starter-text">
        {STARTER_PROMPT}
      </p>
      <figcaption class="starter-foot">
        <span class="starter-note">Works in Claude, ChatGPT, Codex and any connected agent</span>
        <button type="button" class="starter-copy" onclick={copy} aria-describedby="starter-prompt">
          <Glyph node={copied() ? Check : Copy} />
          <span>{copied() ? "Copied" : "Copy prompt"}</span>
        </button>
      </figcaption>
    </figure>
  );
}
