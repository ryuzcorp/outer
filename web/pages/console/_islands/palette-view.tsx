// ⌘K palette view: a `Dialog` wrapping the coatx `command` surface.
// The searchable behavior (groups, recents, ranking, runnable actions)
// lives in `./palette.tsx`, which stays free of StyleX so `bun test`
// can import it without the babel plugin; this module owns only the
// rendering (recipes, dialog parts, file-local sizing).
import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import { Dialog, DialogBackdrop, DialogContent } from "@ilha/ui-sdk/dialog";
import {
  command,
  commandEmpty,
  commandGroupHeading,
  commandInput,
  commandInputWrapper,
  commandItem,
  commandList,
  commandShortcut,
} from "coatx/command";
import { alert } from "coatx/alert";
import { dialogBackdrop, dialogContent } from "coatx/dialog";
import { colors } from "coatx/tokens.stylex";
import { ui, x } from "./ui.stylex.ts";
import { ariaState } from "./popover.ts";
import {
  actionTarget,
  buildGroups,
  emptyQueryEntries,
  focusWhenReady,
  loadRecents,
  saveRecent,
  searchEntries,
  summarize,
  FOCUS,
  type PaletteItem,
  type PaletteProps,
} from "./palette.tsx";
import { executeAction } from "./webmcp.ts";

// Command surface sizing the shared dialog shell does not own: the
// palette is wider than a confirm and scrolls its list, not the page.
const shell = stylex.create({
  // dialogContent() carries the modal padding; the command surface wants
  // edge-to-edge rows, so the shell drops it and the parts re-add their
  // own. The app layer sits above the nested `coatx` layer, so this wins.
  content: {
    padding: 0,
    width: "min(36rem, calc(100vw - 2rem))",
    maxHeight: "70dvh",
    display: "flex",
    flexDirection: "column",
    overflow: "hidden",
  },
  list: { listStyle: "none", margin: 0, padding: 0 },
  banner: { margin: "0.5rem" },
  result: {
    backgroundColor: colors.background,
    color: colors.foreground,
    borderRadius: "0.5rem",
    fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    margin: "0.5rem",
    padding: "0.5rem",
    overflowX: "auto",
  },
});

export function Palette(props: PaletteProps) {
  const query = atom("");
  const active = atom(0);
  const busy = atom(false);
  const result = atom<string | null>(null);
  const failure = atom<string | null>(null);

  const flat = (): { group: string; item: PaletteItem }[] => {
    const groups = buildGroups(props);
    const q = query().trim();
    if (q === "") {
      return emptyQueryEntries(groups, loadRecents());
    }
    return searchEntries(groups, q);
  };
  const entries = (): { group: string; item: PaletteItem }[] => {
    const list = flat();
    const index = active();
    if (index >= list.length) {
      active.set(Math.max(0, list.length - 1));
    }
    return list;
  };

  function scrollActiveIntoView(): void {
    window.requestAnimationFrame(() => {
      document
        .getElementById(`palette-item-${active()}`)
        ?.scrollIntoView({ block: "nearest" });
    });
  }

  async function run(item: PaletteItem): Promise<void> {
    failure.set(null);
    if (item.kind === "app") {
      const slug = item.key.slice("app:".length);
      saveRecent({ kind: "app", key: item.key });
      props.onNavigate({ app: slug });
      props.onClose();
      return;
    }
    if (item.kind === "view") {
      saveRecent({ kind: "view", key: item.key });
      props.onNavigate(
        item.acctab === undefined ? { view: item.view } : { view: item.view, acctab: item.acctab },
      );
      props.onClose();
      return;
    }
    if (!item.runnable) {
      const target = actionTarget(item.action);
      props.onNavigate(
        target.acctab === undefined ? { view: target.view } : { view: target.view, acctab: target.acctab },
      );
      props.onClose();
      const focus = FOCUS[item.action.name];
      if (focus) {
        focusWhenReady(focus.selectors, focus.clickText);
      }
      return;
    }
    if (busy()) {
      return;
    }
    busy.set(true);
    try {
      const out = await executeAction(item.action, {}, props.execCtx);
      // Read-only runs change nothing, so no refresh: the result stays
      // on screen. Anything else that isn't consequential (triage, key
      // creation) also shows its result — the views reload on visit.
      // Consequential runs refresh the console behind the palette, then
      // close it so the change is what the user sees.
      result.set(summarize(out));
      if (item.action.consequential) {
        props.onMutated();
        props.onClose();
      }
    } catch (err: unknown) {
      failure.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  const list = entries();
  const inputId = "palette-input";

  // The dialog traps focus and autofocuses the search field on open
  // (`initialFocus: auto` picks the first focusable element); Escape and
  // the backdrop dismiss through `onOpenChange`, like the shell's own
  // Escape path, so both stay idempotent through `onClose`.
  let lastGroup = "";
  return (
    <Dialog defaultOpen onOpenChange={(open) => { if (!open) props.onClose(); }}>
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={`${dialogContent()} ${x(shell.content)}`} aria-label="Command palette">
        <div class={command()}>
          <div class={commandInputWrapper()}>
            <input
              id={inputId}
              type="text"
              class={commandInput()}
              placeholder="Search apps, views, actions…"
              role="combobox"
              aria-expanded="true"
              aria-controls="palette-list"
              aria-activedescendant={`palette-item-${active()}`}
              aria-label="Search apps, views and actions"
              value={query()}
              disabled={busy()}
              oninput={(e: Event) => {
                query.set((e.target as HTMLInputElement).value);
                active.set(0);
                result.set(null);
              }}
              onkeydown={(e: KeyboardEvent) => {
                const current = entries();
                if (e.key === "ArrowDown") {
                  e.preventDefault();
                  active.set(
                    current.length === 0
                      ? 0
                      : (active() + 1) % current.length,
                  );
                  scrollActiveIntoView();
                } else if (e.key === "ArrowUp") {
                  e.preventDefault();
                  active.set(
                    current.length === 0
                      ? 0
                      : (active() - 1 + current.length) % current.length,
                  );
                  scrollActiveIntoView();
                } else if (e.key === "Enter") {
                  e.preventDefault();
                  const item = current[active()]?.item;
                  if (item) {
                    void run(item);
                  }
                } else if (e.key === "Escape") {
                  e.preventDefault();
                  props.onClose();
                }
              }}
            />
          </div>
          <div class={`${commandList()} ${x(ui.minW0)}`}>
            {list.length === 0 && (
              <p class={commandEmpty()} role="status">
                {query().trim() === ""
                  ? "Apps, views and runnable actions show up here."
                  : `No match for "${query().trim()}".`}
              </p>
            )}
            <ul class={`${x(ui.wFull, ui.minW0)} ${x(shell.list)}`} id="palette-list" role="listbox" aria-label="Results">
              {list.map((entry, i) => {
                const header =
                  entry.group !== lastGroup ? entry.group : null;
                lastGroup = entry.group;
                const selected = i === active();
                return (
                  <li
                    key={entry.item.key}
                    role="option"
                    id={`palette-item-${i}`}
                    aria-selected={ariaState(selected)}
                    class={x(ui.minW0)}
                  >
                    {header && (
                      <h2 class={commandGroupHeading()}>
                        {header}
                      </h2>
                    )}
                    <button
                      type="button"
                      tabindex={-1}
                      class={`${commandItem({ highlighted: selected })} ${x(ui.minW0)}`}
                      onclick={() => void run(entry.item)}
                      onmousemove={() => {
                        if (active() !== i) {
                          active.set(i);
                        }
                      }}
                    >
                      <span class={x(ui.minW0, ui.flex1, ui.truncate)} title={entry.item.title}>
                        {entry.item.title}
                      </span>
                      <span class={commandShortcut()} title={entry.item.sub}>
                        {entry.item.kind === "action" && !entry.item.runnable
                          ? `→ ${entry.item.sub}`
                          : entry.item.sub}
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
            {failure() && (
              <div class={`${alert({ variant: "destructive" })} ${x(shell.banner, ui.minW0)}`} role="alert">
                <span class={x(ui.minW0, ui.breakWords)}>{failure()}</span>
              </div>
            )}
            {result() && (
              <pre class={`${x(shell.result)} ${x(ui.minW0)}`} role="status">
                {result()}
              </pre>
            )}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
