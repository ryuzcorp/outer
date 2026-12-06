// Landing ideas island: six apps, each led by the sentence that made it and
// drawn in its own colors (real apps don't share Outer's palette).
// Visitors filter by who the app is for. Also exports the MCP copy chip.
// All user-visible copy comes in through props (per-locale dictionaries in
// ./copy/); this file holds no English of its own.

import { atom, h } from "ilha";
import { ArrowUpRight, Check, Copy, type IconNode } from "lucide";
import type { LandingCopy } from "./copy/en";

type IdeasCopy = LandingCopy["ideas"];
type McpCopy = LandingCopy["mcp"];
type StarterCopy = LandingCopy["starter"];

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
      {node.map(([tag, attrs], i) =>
        h(tag as "path" | "circle" | "rect" | "line" | "polyline" | "polygon" | "ellipse", {
          ...attrs,
          key: i,
        }),
      )}
    </svg>
  );
}

function Mock({ id, t }: { id: string; t: IdeasCopy }) {
  if (id === "chores") {
    return (
      <div class="mock-body">
        <p class="mock-caption">{t.choresCaption}</p>
        <ul class="mock-rows">
          {t.choresRows.map((r) => (
            <li key={r.name} class="mock-row">
              <span>
                <b>{r.name}</b> <span class="mock-dim">{r.task}</span>
              </span>
              <span class="mock-stars" aria-label={t.starsOf5.replace("{n}", String(r.stars))}>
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
    return (
      <div class="mock-body">
        <p class="mock-caption">{t.bakeryCaption}</p>
        <ul class="mock-rows">
          {t.bakeryItems.map((item) => (
            <li key={item.name} class="mock-row">
              <b>{item.name}</b>
              <span class={item.left === t.soldOut ? "mock-dim" : "mock-accent"}>{item.left}</span>
            </li>
          ))}
        </ul>
      </div>
    );
  }
  if (id === "signup") {
    return (
      <div class="mock-body">
        <p class="mock-caption">{t.signupCaption}</p>
        <p class="mock-big">
          {t.signupBig}
          <span class="mock-dim">{t.signupTotal}</span>
        </p>
        <div class="mock-meter" role="img" aria-label={t.signupMeter}>
          <span class="mock-meter-fill is-70" />
        </div>
        <p class="mock-foot">{t.signupFoot}</p>
      </div>
    );
  }
  if (id === "standup") {
    return (
      <div class="mock-body">
        <p class="mock-caption">{t.standupCaption}</p>
        <ul class="mock-posts">
          {t.standupPosts.map((p) => (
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
        <p class="mock-caption">{t.rsvpCaption}</p>
        <div class="mock-choice">
          <span class="is-on">{t.rsvpYes}</span>
          <span>{t.rsvpNo}</span>
        </div>
        <div class="mock-choice">
          <span class="is-on">{t.rsvpMeals[0]}</span>
          <span>{t.rsvpMeals[1]}</span>
          <span>{t.rsvpMeals[2]}</span>
        </div>
      </div>
    );
  }
  return (
    <div class="mock-body">
      <p class="mock-caption">{t.bookCaption}</p>
      {t.bookBooks.map((b) => (
        <div key={b.title} class="mock-book">
          <p class="mock-row">
            <b>{b.title}</b>
            <span class="mock-dim">{b.note}</span>
          </p>
          <div class="mock-meter" role="img" aria-label={`${b.title}: ${b.note}`}>
            <span
              class={`mock-meter-fill ${b.note === t.bookBooks[0].note ? "is-full" : "is-62"}`}
            />
          </div>
        </div>
      ))}
    </div>
  );
}

export function Ideas({ t }: { t: IdeasCopy }) {
  const filter = atom<string>(t.all);
  const visible = () => {
    const f = filter();
    return f === t.all ? t.demos : t.demos.filter((d) => d.category === f);
  };

  return (
    <div>
      <div class="filters" role="group" aria-label={t.filterLabel}>
        {t.filters.map((f) => (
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
                  <span class="sr-only">{t.openLiveApp}</span>
                </span>
              </div>
              <Mock id={d.id} t={t} />
            </div>
          </a>
        ))}
      </div>
    </div>
  );
}

export function CopyMcp({
  id,
  tone = "light",
  t,
}: {
  id?: string;
  tone?: "light" | "dark";
  t: McpCopy;
}) {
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
        {t.label}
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
        <span>{copied() ? t.copied : t.copy}</span>
      </button>
    </div>
  );
}

export function CopyPrompt({ t }: { t: StarterCopy }) {
  const copied = atom(false);
  const copy = () => {
    const done = () => {
      copied.set(true);
      window.setTimeout(() => copied.set(false), 1600);
    };
    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(t.prompt).then(done, () => {});
    }
  };
  return (
    <figure class="starter-card">
      <p class="starter-text">{t.prompt}</p>
      <figcaption class="starter-foot">
        <span class="starter-note">{t.note}</span>
        <button type="button" class="starter-copy" onclick={copy}>
          <Glyph node={copied() ? Check : Copy} />
          <span>{copied() ? t.copied : t.copy}</span>
        </button>
      </figcaption>
    </figure>
  );
}
