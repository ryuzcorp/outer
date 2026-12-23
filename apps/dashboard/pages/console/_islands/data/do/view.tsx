// The Durable Object viewer: class picker, instance search, instance list,
// and a detail panel that renders the object's own `?read=1` response.
// Ported from Noite apps/noite/src/lib/storage/do/panel.tsx @ 58a977a.
// Outer differences: fetches go through the registered data-do actions,
// the probe runs on selection (not embedded per row — a class with many
// instances lists fast while the fleet still answers each probe
// best-effort), and the empty copy states that Cello has no generic DO
// storage API: apps opt in to previews by implementing `?read=1`.

import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import { alert } from "coatx/alert";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardTitle } from "coatx/card";
import { input, inputAddon, inputGroup } from "coatx/input";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { skeleton } from "coatx/skeleton";
import { table, tableBody, tableCell, tableHead, tableHeader, tableRow } from "coatx/table";
import { x, ui } from "../../ui.stylex.ts";
import { doActions, type DoBinding, type DoInstance } from "../../actions/data-do.ts";
import { CopyButton } from "../../common.tsx";
import { DatabaseIcon, RefreshIcon, SearchIcon } from "../../icons.tsx";
import {
  DataBreadcrumb,
  DataEmptyState,
  DetailPanel,
  errorMessage,
  prettyJson,
} from "../shared.tsx";

const s = stylex.create({
  skeletonTall: { height: "2rem", width: "100%" },
  skeletonRow: { height: "1.5rem", width: "100%" },
  searchInput: { width: "16rem", maxWidth: "100%" },
  tableName: { maxWidth: "13rem" },
  previewPre: {
    margin: 0,
    maxHeight: "32rem",
    overflow: "auto",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    whiteSpace: "pre-wrap",
  },
  previewFrame: {
    display: "flex",
    justifyContent: "flex-end",
  },
  headerBar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    columnGap: "0.75rem",
    rowGap: "0.25rem",
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    paddingInline: "0.75rem",
    paddingBlock: "0.5rem",
  },
  toolBar: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "center",
    gap: "0.5rem",
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    paddingInline: "0.75rem",
    paddingBlock: "0.5rem",
  },
  footerBar: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    paddingInline: "0.75rem",
    paddingBlock: "0.5rem",
    fontSize: "0.875rem",
    lineHeight: "1.25rem",
    opacity: 0.6,
  },
  docsNote: {
    margin: 0,
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    paddingInline: "0.75rem",
    paddingBlock: "0.5rem",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    opacity: 0.6,
  },
  splitRow: {
    display: "flex",
    minHeight: 0,
    flex: "1 1 auto",
    flexDirection: "column",
    "@media (min-width: 1024px)": { flexDirection: "row" },
  },
  iconCircle: {
    display: "flex",
    height: "2.75rem",
    width: "2.75rem",
    alignItems: "center",
    justifyContent: "center",
    borderRadius: "9999px",
    opacity: 0.7,
  },
});

/** One preview row per top-level JSON-object key; `null` when the response
 * is not a JSON object (a string, an array, a scalar or not JSON at all). */
function previewEntries(preview: string): { key: string; value: string }[] | null {
  let raw: unknown;
  try {
    raw = JSON.parse(preview);
  } catch {
    return null;
  }
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    return null;
  }
  return Object.entries(raw as Record<string, unknown>).map(([key, value]) => ({
    key,
    value: JSON.stringify(value, null, 2) ?? String(value),
  }));
}

/** The one-line state summary the list shows for a probed instance. */
function summarizePreview(preview: string | null): string {
  if (preview === null) {
    return "unavailable";
  }

  const entries = previewEntries(preview);

  if (entries === null) {
    return preview.replaceAll(/\s+/gu, " ").trim().slice(0, 80);
  }

  if (entries.length === 0) {
    return "{} (empty)";
  }

  return entries
    .map((entry) => `${entry.key}=${entry.value.replaceAll(/\s+/gu, " ")}`)
    .join(" · ")
    .slice(0, 80);
}
/** The selected instance's storage preview: a key/value table for a JSON
 * object, the pretty body for anything else, and an explanation when the
 * probe came back empty. */
function DoInstancePanel({ instance, preview }: { instance: DoInstance; preview: string | null }) {
  const entries = preview === null ? null : previewEntries(preview);

  let body: View;

  if (preview === null) {
    body = (
      <p class={x(ui.textSm, ui.opacity60)}>
        Preview unavailable — the instance is not running, or the object has no <code>?read=1</code>{" "}
        handler. Durable Object storage has no generic read API: the app opts in to previews by
        answering that route.
      </p>
    );
  } else if (entries === null) {
    body = (
      <>
        <div class={x(s.previewFrame)}>
          <CopyButton label="Copy the instance preview" value={preview} />
        </div>
        <pre class={`${x(s.previewPre, ui.sunken, ui.fontMono)}`}>{prettyJson(preview)}</pre>
      </>
    );
  } else {
    body = (
      <div class={x(ui.minW0, ui.overflowXAuto)}>
        <table class={`${table()} ${x(ui.textSm)}`}>
          <thead class={tableHeader()}>
            <tr class={tableRow()}>
              <th class={tableHead()}>Key</th>
              <th class={tableHead()}>Value</th>
              <th class={`${tableHead()} ${x(ui.textRight)}`} />
            </tr>
          </thead>
          <tbody class={tableBody()}>
            {entries.map((entry) => (
              <tr key={entry.key} class={tableRow()}>
                <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs, ui.whitespaceNowrap)}`}>
                  {entry.key}
                </td>
                <td class={tableCell()}>
                  <pre class={`${x(s.previewPre, ui.fontMono)}`}>{entry.value}</pre>
                </td>
                <td class={`${tableCell()} ${x(ui.textRight)}`}>
                  <CopyButton label={`Copy ${entry.key}`} value={entry.value} />
                </td>
              </tr>
            ))}
            {entries.length === 0 ? (
              <tr class={tableRow()}>
                <td class={`${tableCell()} ${x(ui.opacity60)}`} colspan={3}>
                  The object reports an empty state.
                </td>
              </tr>
            ) : null}
          </tbody>
        </table>
      </div>
    );
  }

  return (
    <DetailPanel title={instance.id}>
      <p class={x(ui.minW0, ui.flex, ui.itemsCenter, ui.gap2, ui.textXs, ui.opacity60)}>
        <span class={`${badge({ variant: "secondary" })} ${x(ui.shrink0)}`}>Scope</span>
        <span class={x(ui.truncate, ui.fontMono)} title={instance.scope}>
          {instance.scope}
        </span>
      </p>
      {body}
      <p class={x(ui.mtAuto, ui.textXs, ui.opacity60)}>
        Read-only. Cello keeps an instance's storage in its cell; this preview is the app's own{" "}
        <code>?read=1</code> response.
      </p>
    </DetailPanel>
  );
}

/** One Durable Object class: instance search, the list, and the preview
 * panel for the selected instance. */
function DoBrowser({ slug, binding }: { slug: string; binding: DoBinding }) {
  const instances = atom<DoInstance[] | null>(null);
  const loadError = atom("");
  const query = atom("");
  const selected = atom<string | null>(null);
  const preview = atom<string | null>(null);
  const probing = atom(false);
  // Fetch once on mount (watch.once, never from render: island bodies
  // re-run on every atom update, so a render-driven fetch loops forever).

  const load = async (): Promise<void> => {
    loadError.set("");
    try {
      const res = await doActions.listInstances.run({
        slug,
        class: binding.class,
      });
      instances.set(res.instances);
    } catch (error) {
      loadError.set(errorMessage(error));
    }
  };

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  const select = (id: string | null) => {
    selected.set(id);
    preview.set(null);
    if (id === null) {
      return;
    }
    const found = (instances() ?? []).find((instance) => instance.id === id);
    if (!found) {
      return;
    }
    probing.set(true);
    void (async () => {
      try {
        const res = await doActions.probe.run({ slug, scope: found.scope });
        if (selected() === id) {
          preview.set(res.preview);
        }
      } catch {
        // Best-effort: a failed probe is a blank preview, like a null one.
        if (selected() === id) {
          preview.set(null);
        }
      } finally {
        probing.set(false);
      }
    })();
  };

  if (loadError() && instances() === null) {
    return (
      <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
        <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
          <span class={x(ui.minW0)}>Couldn't load this view: {loadError()}</span>
        </div>
        <div class={x(ui.minW0)}>
          <button type="button" class={button({ size: "sm" })} onclick={() => void load()}>
            Retry
          </button>
        </div>
      </div>
    );
  }

  if (instances() === null) {
    return (
      <div class={x(ui.flexCol, ui.gap2)}>
        <span class={`${skeleton()} ${x(s.skeletonTall)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
      </div>
    );
  }

  const needle = query().trim().toLowerCase();
  const all = instances()!;
  const matches =
    needle === ""
      ? all
      : all.filter(
          (instance) =>
            instance.id.toLowerCase().includes(needle) ||
            instance.scope.toLowerCase().includes(needle),
        );

  const selectedInstance = all.find((instance) => instance.id === selected()) ?? null;

  let body: View;

  if (all.length === 0) {
    body = (
      <DataEmptyState
        hint="An instance is created the first time the object is called. There is no generic storage API to browse — previews come from the app's own ?read=1 handler."
        title="No instances yet"
      />
    );
  } else if (matches.length === 0) {
    body = (
      <DataEmptyState hint="No instance id or scope matches this search." title="No matches" />
    );
  } else {
    body = (
      <div class={x(ui.minH0, ui.flex1, ui.overflowAuto)}>
        <table class={`${table()} ${x(ui.wFull)}`}>
          <thead class={`${tableHeader()} ${x(ui.whitespaceNowrap)}`}>
            <tr class={tableRow()}>
              <th class={tableHead()}>Instance ID</th>
              <th class={tableHead()}>Scope</th>
              <th class={tableHead()}>State</th>
            </tr>
          </thead>
          <tbody class={tableBody()}>
            {matches.map((instance) => (
              <tr
                key={instance.id}
                class={tableRow({ selected: selected() === instance.id })}
                onclick={() => {
                  select(instance.id);
                }}
              >
                <td
                  class={`${tableCell()} ${x(s.tableName, ui.truncate, ui.fontMono, ui.textXs)}`}
                  title={instance.id}
                >
                  {instance.id}
                </td>
                <td
                  class={`${tableCell()} ${x(s.tableName, ui.truncate, ui.fontMono, ui.textXs, ui.opacity80)}`}
                  title={instance.scope}
                >
                  {instance.scope}
                </td>
                <td
                  class={`${tableCell()} ${x(s.tableName, ui.truncate, ui.textXs, ui.opacity60)}`}
                >
                  {selected() === instance.id && probing()
                    ? "probing…"
                    : summarizePreview(selected() === instance.id ? preview() : null)}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    );
  }

  return (
    <div class={x(ui.flex, ui.flexCol, ui.hFull, ui.minH0, ui.wFull, ui.overflowHidden)}>
      <div class={x(s.headerBar, ui.hairline)}>
        <DataBreadcrumb crumbs={[{ label: "Durable Objects" }, { label: binding.name }]} />
        <span class={`${badge()} ${x(ui.mlAuto, ui.shrink0)}`} title={`Class ${binding.class}`}>
          DO
        </span>
      </div>
      <div class={x(s.toolBar, ui.hairline)}>
        <span class={`${inputGroup()} ${x(s.searchInput)}`}>
          <span class={inputAddon()} aria-hidden="true">
            <SearchIcon />
          </span>
          <input
            type="search"
            class={input({ size: "sm" })}
            aria-label="Search instances"
            placeholder="Search instances…"
            value={query()}
            oninput={(event) => {
              query.set(event.currentTarget.value);
            }}
          />
        </span>
        <button
          type="button"
          class={button({ variant: "ghost", size: "iconSm" })}
          aria-label="Refresh instances"
          title="Refresh"
          onclick={() => {
            void load();
          }}
        >
          <RefreshIcon />
        </button>
        <span class={`${badge({ variant: "outline" })} ${x(ui.mlAuto)}`}>Read-only</span>
      </div>
      <div class={x(s.splitRow)}>
        <div class={x(ui.flex, ui.flexCol, ui.minH0, ui.minW0, ui.flex1)}>
          {body}
          <div class={x(s.footerBar)}>
            {all.length} instance{all.length === 1 ? "" : "s"}
          </div>
        </div>
        {selectedInstance === null ? (
          <DetailPanel title="Details">
            <DataEmptyState
              hint="Select an instance to read the state its handler reports."
              title="Nothing selected"
            />
          </DetailPanel>
        ) : (
          <DoInstancePanel
            key={selectedInstance.id}
            instance={selectedInstance}
            preview={preview()}
          />
        )}
      </div>
      <p class={x(s.docsNote, ui.hairline)}>
        Durable Object storage has no generic read API in Cello. This viewer lists instances and
        shows each app's own <code>?read=1</code> response — implement that read-only branch to
        preview state.
      </p>
    </div>
  );
}

/** The DO entry: class picker, then the browser. Apps that declare no
 * bindings get the empty state with the docs link. */
export function DoView({ slug }: { slug: string }) {
  const classes = atom<DoBinding[] | null>(null);
  const loadError = atom("");
  const picked = atom<string | null>(null);
  // Fetch once on mount (watch.once, never from render: island bodies
  // re-run on every atom update, so a render-driven fetch loops forever).

  const load = async (): Promise<void> => {
    loadError.set("");
    try {
      const res = await doActions.listClasses.run({ slug });
      classes.set(res.classes);
    } catch (error) {
      loadError.set(errorMessage(error));
    }
  };

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void load();
  });

  if (loadError() && classes() === null) {
    return (
      <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
        <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
          <span class={x(ui.minW0)}>Couldn't load this view: {loadError()}</span>
        </div>
        <div class={x(ui.minW0)}>
          <button type="button" class={button({ size: "sm" })} onclick={() => void load()}>
            Retry
          </button>
        </div>
      </div>
    );
  }

  if (classes() === null) {
    return (
      <div class={x(ui.flexCol, ui.gap2)}>
        <span class={`${skeleton()} ${x(s.skeletonTall)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
      </div>
    );
  }

  if (classes()!.length === 0) {
    return (
      <section class={`${card()} ${x(ui.minW0)}`}>
        <div
          class={`${cardContent()} ${x(ui.minW0, ui.itemsCenter, ui.gap2, ui.textCenter, ui.py8)}`}
        >
          <span class={x(s.iconCircle, ui.sunken)} aria-hidden="true">
            <DatabaseIcon />
          </span>
          <h3 class={x(ui.textBase, ui.fontSemibold)}>No Durable Objects yet</h3>
          <p class={x(ui.textSm, ui.opacity60)}>
            Declare a <code>durable_objects</code> binding in <code>void.config.ts</code> and
            deploy. This view lists each class's instances and previews whatever the app's{" "}
            <code>?read=1</code> handler returns.
          </p>
          <a
            class={button({ variant: "secondary", size: "sm" })}
            href="/agents/backend/files"
            target="_blank"
            rel="noopener noreferrer"
          >
            Read the storage guide
          </a>
        </div>
      </section>
    );
  }

  const current = classes()!.find((b) => b.class === picked()) ?? classes()![0];

  return (
    <div class={x(ui.flex, ui.flexCol, ui.hFull, ui.minH0)}>
      {classes()!.length > 1 ? (
        <SegmentedControl
          value={current.class}
          onValueChange={(value) => {
            if (value !== null) {
              picked.set(value);
            }
          }}
          aria-label="Class"
          class={`${segmentedControl()} ${x(ui.shrink0)}`}
        >
          {classes()!.map((b) => (
            <SegmentedControlItem
              key={b.class}
              value={b.class}
              title={`Binding ${b.name}`}
              class={(state) => segmentedControlItem({ checked: state.checked })}
            >
              {b.class}
            </SegmentedControlItem>
          ))}
        </SegmentedControl>
      ) : null}
      <div class={x(ui.flex, ui.flexCol, ui.minH0, ui.flex1)} key={current.class}>
        <DoBrowser slug={slug} binding={current} />
      </div>
    </div>
  );
}
