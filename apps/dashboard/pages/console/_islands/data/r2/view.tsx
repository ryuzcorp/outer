// The R2 object browser: folder pages and detail panel for the app's single
// bucket. Ported from Noite apps/noite/src/lib/storage/r2/{panel,browser}.tsx @
// 58a977a. Outer differences: fetches go through the registered data-r2
// actions (components never fetch directly), folder state lives in the
// island instead of the URL (one view per app, not per bucket route), and
// both deletes confirm in the shared daisyUI modal.

import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";
import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import { alert } from "coatx/alert";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardTitle } from "coatx/card";
import { input, inputAddon, inputGroup } from "coatx/input";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { skeleton } from "coatx/skeleton";
import { x, ui } from "../../ui.stylex.ts";

import { r2Actions, type R2Bucket, type R2Preview } from "../../actions/data-r2.ts";
import { DatabaseIcon } from "../../icons.tsx";
import {
  ConfirmModal,
  DataBreadcrumb,
  DataEmptyState,
  errorMessage,
  Toaster,
  useToasts,
} from "../shared.tsx";
import { DetailsPlaceholder, R2DetailPanel } from "./detail.tsx";
import { R2ColumnRows, R2ListRows } from "./rows.tsx";
import { r2Crumbs, R2_VIEW_LABELS, R2_VIEWS, toggledKey } from "./state.ts";
import type { R2View } from "./state.ts";
import { NewFolderButton, UploadButton } from "./upload.tsx";
import { ChevronLeftIcon, ChevronRightIcon, RefreshIcon, SearchIcon } from "../../icons.tsx";

/** Largest object the browser sends (the server enforces the same cap). */
const R2_UPLOAD_LIMIT = 67_108_864;

const s = stylex.create({
  searchInput: { width: "14rem", maxWidth: "100%" },
  gapY1: { rowGap: "0.25rem" },
  entryCard: { margin: "1rem" },
  emptyCopy: { maxWidth: "28rem" },
  skeletonTall: { height: "2rem", width: "100%" },
  skeletonRow: { height: "1.5rem", width: "100%" },
  barBorder: {
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    paddingInline: "0.75rem",
    paddingBlock: "0.5rem",
  },
  footBorder: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    paddingInline: "0.75rem",
    paddingBlock: "0.5rem",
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
function ViewSwitch({ onPick, view }: { onPick: (view: R2View) => void; view: R2View }) {
  return (
    <SegmentedControl
      value={view}
      onValueChange={(value) => {
        if (value === "list" || value === "columns") {
          onPick(value);
        }
      }}
      aria-label="View"
      class={segmentedControl()}
    >
      {R2_VIEWS.map((option) => (
        <SegmentedControlItem
          key={option}
          value={option}
          class={(state) => segmentedControlItem({ checked: state.checked })}
        >
          {R2_VIEW_LABELS[option]}
        </SegmentedControlItem>
      ))}
    </SegmentedControl>
  );
}

/** One page of a folder: toolbar, listing, pager and the detail panel. The
 * parent keys this by page, so each page fetches once for the cursor it was
 * keyed with. */
function R2Page({
  slug,
  bucket,
  cursor,
  hasPrev,
  notify,
  onNext,
  onPrev,
  onOpenFolder,
  prefix,
  setView,
  view,
}: {
  slug: string;
  bucket: string;
  cursor: string;
  hasPrev: boolean;
  notify: (text: string) => void;
  onNext: (next: string) => void;
  onPrev: () => void;
  onOpenFolder: (prefix: string) => void;
  prefix: string;
  setView: (view: R2View) => void;
  view: R2View;
}) {
  const data = atom<R2Preview | null>(null);
  const loadError = atom("");
  const search = atom("");
  const selected = atom<string | null>(null);
  const checked = atom<Set<string>>(new Set<string>(), { snapshot: false });
  const confirming = atom(false);
  const busy = atom(false);
  const failure = atom("");
  // Fetch once on mount (watch.once, never from render: island bodies
  // re-run on every atom update, so a render-driven fetch loops forever).

  const load = async (): Promise<void> => {
    loadError.set("");
    try {
      const page = await r2Actions.list.run({
        slug,
        bucket,
        prefix,
        cursor: cursor || undefined,
      });
      data.set(page);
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

  if (loadError() && data() === null) {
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

  if (data() === null) {
    return (
      <div class={x(ui.flexCol, ui.gap2)}>
        <span class={`${skeleton()} ${x(s.skeletonTall)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
      </div>
    );
  }

  /** Run a write; `run` returns a problem message (null when it worked),
   * and the listing refreshes either way so a partial result is visible. */
  const write = async (run: () => Promise<string | null>, done: string): Promise<void> => {
    if (busy()) {
      return;
    }

    busy.set(true);
    failure.set("");

    try {
      const problem = await run();
      await load();

      if (problem === null) {
        notify(done);
      } else {
        failure.set(problem);
      }
    } catch (error) {
      failure.set(errorMessage(error));
    } finally {
      busy.set(false);
    }
  };

  const upload = (files: File[]) => {
    const uploadable = files.filter((file) => file.size <= R2_UPLOAD_LIMIT);
    const oversized = files.length - uploadable.length;
    void write(
      async () => {
        // One request per object (progress and failures stay per file), in
        // parallel so a multi-file selection is one round trip long.
        const attempts = await Promise.all(
          uploadable.map(async (file) => {
            try {
              await r2Actions.upload.run({
                slug,
                bucket,
                key: `${prefix}${file.name}`,
                file,
                contentType: file.type || "application/octet-stream",
              });
              return null;
            } catch (error) {
              return `${file.name}: ${errorMessage(error)}`;
            }
          }),
        );

        const failures = attempts.filter((message) => message !== null);
        const notes = [...failures];

        if (oversized > 0) {
          notes.unshift(`1 file exceeds the upload cap and was skipped.`);
        }

        return notes.length > 0 ? notes.join("\n") : null;
      },
      `${uploadable.length} file${uploadable.length === 1 ? "" : "s"} uploaded`,
    );
  };

  const createFolder = (name: string) => {
    void write(async () => {
      await r2Actions.upload.run({
        slug,
        bucket,
        key: `${prefix}${name}/`,
        file: new Blob([]),
        contentType: "application/octet-stream",
      });
      return null;
    }, `Folder “${name}” created`);
  };

  const runDelete = (keys: string[]) => {
    void write(
      async () => {
        await r2Actions.deleteObjects.run({ slug, bucket, keys });
        checked.set(new Set());
        confirming.set(false);

        if (keys.includes(selected() ?? "")) {
          selected.set(null);
        }

        return null;
      },
      `${keys.length} object${keys.length === 1 ? "" : "s"} deleted`,
    );
  };

  const needle = search().trim().toLowerCase();
  const page = data()!;

  const folders =
    needle === ""
      ? page.folders
      : page.folders.filter((folder) => folder.name.toLowerCase().includes(needle));

  const files =
    needle === ""
      ? page.objects
      : page.objects.filter((object) => object.name.toLowerCase().includes(needle));

  const checkedKeys = [...checked()];
  const selectedObject = page.objects.find((o) => o.key === selected()) ?? null;

  let browser = (
    <DataEmptyState
      action={<UploadButton busy={busy()} disabled={false} onUpload={upload} />}
      hint={
        prefix === ""
          ? "Upload a file to this bucket to get started."
          : "This folder is empty — upload a file into it."
      }
      title="Nothing here yet"
    />
  );

  if (page.folders.length > 0 || page.objects.length > 0) {
    const rows =
      view === "list" ? (
        <R2ListRows
          canWrite
          checked={checked()}
          files={files}
          folders={folders}
          onOpen={(key) => {
            selected.set(key);
          }}
          onOpenFolder={onOpenFolder}
          onToggle={(key, on) => {
            checked.set(toggledKey(checked(), key, on));
          }}
          onToggleAll={(on) => {
            checked.set(on ? new Set(files.map((object) => object.key)) : new Set());
          }}
          selected={selected()}
        />
      ) : (
        <R2ColumnRows
          canWrite
          checked={checked()}
          files={files}
          folders={folders}
          onOpen={(key) => {
            selected.set(key);
          }}
          onOpenFolder={onOpenFolder}
          onToggle={(key, on) => {
            checked.set(toggledKey(checked(), key, on));
          }}
          selected={selected()}
        />
      );
    browser = rows;
  }

  return (
    <div class={x(ui.flex, ui.flexCol, ui.minH0, ui.flex1)}>
      <div
        class={x(s.barBorder, ui.hairline, ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.minW0)}
      >
        <span class={`${inputGroup()} ${x(s.searchInput)}`}>
          <span class={inputAddon()} aria-hidden="true">
            <SearchIcon />
          </span>
          <input
            type="search"
            class={input({ size: "sm" })}
            aria-label="Search in this folder"
            placeholder="Search in this folder…"
            value={search()}
            oninput={(event) => {
              search.set(event.currentTarget.value);
            }}
          />
        </span>
        <button
          type="button"
          class={button({ variant: "ghost", size: "iconSm" })}
          aria-label="Refresh"
          title="Refresh"
          onclick={() => {
            void load();
          }}
        >
          <RefreshIcon />
        </button>
        <ViewSwitch onPick={setView} view={view} />
        <div class={x(ui.mlAuto, ui.flex, ui.itemsCenter, ui.gap2)}>
          <NewFolderButton busy={busy()} disabled={false} onCreate={createFolder} />
          <UploadButton busy={busy()} disabled={false} onUpload={upload} />
        </div>
      </div>
      {failure() ? (
        <p class={x(ui.textSm, ui.dangerText, ui.breakWords, ui.px3, ui.py1)}>{failure()}</p>
      ) : null}
      {checkedKeys.length > 0 ? (
        <div
          class={x(
            ui.sunken,
            ui.flex,
            ui.flexWrap,
            ui.itemsCenter,
            ui.gap2,
            ui.minW0,
            ui.px3,
            ui.py15,
            ui.textSm,
          )}
        >
          <span class={x(ui.fontMedium)}>{checkedKeys.length} selected</span>
          <button
            type="button"
            class={button({ variant: "ghost", size: "sm" })}
            onclick={() => {
              confirming.set(true);
            }}
          >
            Delete
          </button>
          <button
            type="button"
            class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.mlAuto)}`}
            onclick={() => {
              checked.set(new Set());
              confirming.set(false);
            }}
          >
            Clear
          </button>
        </div>
      ) : null}
      <div class={x(s.splitRow)}>
        <div class={x(ui.flex, ui.flexCol, ui.minH0, ui.minW0, ui.flex1)}>
          {browser}
          <div
            class={x(
              s.footBorder,
              ui.hairline,
              ui.flex,
              ui.flexWrap,
              ui.itemsCenter,
              ui.justifyBetween,
              ui.gap2,
              ui.minW0,
              ui.textSm,
            )}
          >
            <span class={x(ui.opacity60)}>
              {page.folders.length} folder{page.folders.length === 1 ? "" : "s"} ·{" "}
              {page.objects.length} file{page.objects.length === 1 ? "" : "s"}
            </span>
            <div class={x(ui.flex, ui.itemsCenter, ui.gap1)}>
              <button
                type="button"
                class={button({ variant: "ghost", size: "iconSm" })}
                aria-label="Previous page"
                disabled={!hasPrev}
                onclick={onPrev}
              >
                <ChevronLeftIcon />
              </button>
              <button
                type="button"
                class={button({ variant: "ghost", size: "iconSm" })}
                aria-label="Next page"
                disabled={page.nextCursor === null}
                onclick={() => {
                  if (page.nextCursor !== null) {
                    onNext(page.nextCursor);
                  }
                }}
              >
                <ChevronRightIcon />
              </button>
            </div>
          </div>
        </div>
        {selectedObject === null ? (
          <DetailsPlaceholder />
        ) : (
          <R2DetailPanel
            key={selectedObject.key}
            slug={slug}
            bucket={bucket}
            busy={busy()}
            canWrite
            object={selectedObject}
            onDelete={(key) => {
              runDelete([key]);
            }}
          />
        )}
      </div>
      {confirming() ? (
        <ConfirmModal
          busy={busy()}
          consequence={`${checkedKeys.length} object${checkedKeys.length === 1 ? " is" : "s are"} deleted from R2. This cannot be undone.`}
          onCancel={() => {
            confirming.set(false);
          }}
          onConfirm={() => {
            confirming.set(false);
            runDelete(checkedKeys);
          }}
          title={`Delete ${checkedKeys.length} object${checkedKeys.length === 1 ? "" : "s"}?`}
        />
      ) : null}
    </div>
  );
}

/** One bucket folder: the page plus the cursor stack that walks the store
 * (the server returns a continuation token per page). Keyed by prefix in
 * R2Browser, so entering a folder starts at its first page. */
function R2Folder({
  slug,
  bucket,
  notify,
  onOpenFolder,
  prefix,
  setView,
  view,
}: {
  slug: string;
  bucket: string;
  notify: (text: string) => void;
  onOpenFolder: (prefix: string) => void;
  prefix: string;
  setView: (view: R2View) => void;
  view: R2View;
}) {
  const cursors = atom<string[]>([""]);
  const pageIndex = atom(0);
  const at = Math.min(pageIndex(), cursors().length - 1);

  return (
    <R2Page
      key={at}
      slug={slug}
      bucket={bucket}
      cursor={cursors()[at] ?? ""}
      hasPrev={at > 0}
      notify={notify}
      onNext={(next) => {
        cursors.set([...cursors().slice(0, at + 1), next]);
        pageIndex.set(at + 1);
      }}
      onPrev={() => {
        pageIndex.set(Math.max(at - 1, 0));
      }}
      onOpenFolder={onOpenFolder}
      prefix={prefix}
      setView={setView}
      view={view}
    />
  );
}

/** One R2 bucket: breadcrumb header, then the folder view. Owner-only by
 * construction (the server refuses anything else); every session here is
 * the owner's, so writes stay enabled. */
function R2Browser({ slug, bucket }: { slug: string; bucket: R2Bucket }) {
  const prefix = atom("");
  const view = atom<R2View>("list");
  const { notify, toasts } = useToasts();

  return (
    <div class={x(ui.flex, ui.flexCol, ui.hFull, ui.minH0, ui.wFull, ui.overflowHidden)}>
      <div
        class={x(
          s.barBorder,
          s.gapY1,
          ui.hairline,
          ui.flex,
          ui.flexWrap,
          ui.itemsCenter,
          ui.gapX3,
          ui.minW0,
        )}
      >
        <DataBreadcrumb
          crumbs={r2Crumbs(bucket.bucket, prefix(), (next) => {
            prefix.set(next);
          })}
        />
        <span class={`${badge()} ${x(ui.mlAuto, ui.shrink0)}`} title={`Binding ${bucket.binding}`}>
          {bucket.binding}
        </span>
      </div>
      <R2Folder
        key={prefix()}
        slug={slug}
        bucket={bucket.bucket}
        notify={notify}
        onOpenFolder={(next) => {
          prefix.set(next);
        }}
        prefix={prefix()}
        setView={(next) => {
          view.set(next);
        }}
        view={view()}
      />
      <Toaster toasts={toasts()} />
    </div>
  );
}

/** The R2 entry: the single declared bucket, then the browser. Apps that
 * declare no buckets get the empty state with the docs link. */
export function R2View({ slug }: { slug: string }) {
  const buckets = atom<R2Bucket[] | null>(null);
  const loadError = atom("");
  // Fetch once on mount (watch.once, never from render: island bodies
  // re-run on every atom update, so a render-driven fetch loops forever).

  const load = async (): Promise<void> => {
    loadError.set("");
    try {
      const res = await r2Actions.listBuckets.run({ slug });
      buckets.set(res.buckets);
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

  if (loadError() && buckets() === null) {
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

  if (buckets() === null) {
    return (
      <div class={x(ui.flexCol, ui.gap2)}>
        <span class={`${skeleton()} ${x(s.skeletonTall)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
        <span class={`${skeleton()} ${x(s.skeletonRow)}`} />
      </div>
    );
  }

  if (buckets()!.length === 0) {
    return (
      <section class={`${card()} ${x(ui.minW0, s.entryCard)}`}>
        <div
          class={`${cardContent()} ${x(ui.minW0, ui.itemsCenter, ui.gap2, ui.textCenter, ui.py8)}`}
        >
          <span class={x(s.iconCircle, ui.sunken)} aria-hidden="true">
            <DatabaseIcon />
          </span>
          <h3 class={`${cardTitle()} ${x(ui.textBase)}`}>No R2 buckets yet</h3>
          <p class={x(ui.textSm, ui.opacity60, s.emptyCopy)}>
            Declare an <code>r2_buckets</code> binding in <code>void.config.ts</code> and deploy.
            Then browse, preview, upload and delete the files your app stores there.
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

  // At most one bucket per app (deploy validation refuses a second), so
  // the single binding is used directly: no picker, no list.
  return <R2Browser slug={slug} bucket={buckets()![0]} />;
}
