// R2 detail panel: preview plus metadata, download, copy URL and delete.
// Ported from Noite apps/noite/src/lib/storage/r2/{detail,preview}.tsx @
// 58a977a. Outer differences: fetches go through the registered
// data-r2 actions, the delete confirm is the shared modal (the
// contract requires a modal; Noite uses an inline two-step), and text
// larger than the preview cap explains itself instead of silently
// truncating.

import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";

import { button } from "coatx/button";
import { skeleton } from "coatx/skeleton";
import { x, ui } from "../../ui.stylex.ts";
import {
  r2Actions,
  r2RawUrl,
  type R2Object,
} from "../../actions/data-r2.ts";
import { CopyButton } from "../../common.tsx";
import {
  DownloadIcon,
  TrashIcon,
} from "../../icons.tsx";
import {
  ConfirmModal,
  DataEmptyState,
  DetailPanel,
  errorMessage,
  formatAgo,
  formatBytes,
  formatDateTime,
  prettyJson,
  previewKind,
} from "../shared.tsx";

const s = stylex.create({
  previewPre: {
    maxHeight: "16rem",
    overflow: "auto",
    borderRadius: "0.5rem",
    padding: "0.5rem",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    whiteSpace: "pre-wrap",
    margin: 0,
  },
  previewImage: { maxHeight: "16rem", objectFit: "contain" },
  imageFrame: {
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    borderWidth: "1px",
    borderStyle: "solid",
    borderRadius: "0.5rem",
    padding: "0.5rem",
  },
  metaGrid: {
    display: "grid",
    gridTemplateColumns: "auto 1fr",
    columnGap: "0.75rem",
    rowGap: "0.25rem",
    minWidth: 0,
    margin: 0,
  },
  skeletonTall: { height: "6rem", width: "100%" },
});

/** Bounded text/JSON preview of one object (the server sends at most 256 KiB
 * and null for a binary or oversized body). */
function R2TextPreview({
  slug,
  bucket,
  object,
}: {
  slug: string;
  bucket: string;
  object: R2Object;
}) {
  const data = atom<{ text: string | null; truncated: boolean } | null>(null);
  const loadError = atom("");
  // Fetch once on mount (watch.once, never from render: island bodies
  // re-run on every atom update, so a render-driven fetch loops forever).
  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    void (async () => {
      try {
        const file = await r2Actions.file.run({ slug, bucket, key: object.key });
        data.set({ text: file.text, truncated: file.truncated });
      } catch (error) {
        loadError.set(errorMessage(error));
      }
    })();
  });

  if (loadError()) {
    return <p class={`${x(ui.m0, ui.textSm, ui.dangerText)}`}>{loadError()}</p>;
  }

  if (data() === null) {
    return <span class={`${skeleton()} ${x(s.skeletonTall)}`} />;
  }

  if (data()!.text === null) {
    return (
      <p class={x(ui.m0, ui.textSm, ui.opacity60)}>
        {data()!.truncated
          ? "This object is larger than the preview cap — download it to inspect the body."
          : "This object is not UTF-8 text, so there is nothing to preview."}
      </p>
    );
  }

  const isJson = (object.contentType ?? "").includes("json");
  const body = isJson ? prettyJson(data()!.text!) : data()!.text!;

  return (
    <div class={x(ui.flexCol, ui.gap1, ui.minW0)}>
      <pre class={`${x(s.previewPre, ui.sunken, ui.fontMono)}`}>
        {body}
      </pre>
      {data()!.truncated ? (
        <p class={x(ui.m0, ui.textXs, ui.opacity60)}>
          Preview truncated — download the file for the whole body.
        </p>
      ) : null}
    </div>
  );
}

/** The one object the detail panel shows: preview, record, actions. */
export function R2DetailPanel({
  slug,
  bucket,
  busy,
  canWrite,
  object,
  onDelete,
}: {
  slug: string;
  bucket: string;
  busy: boolean;
  canWrite: boolean;
  object: R2Object;
  onDelete: (key: string) => void;
}) {
  const confirming = atom(false);
  const url = r2RawUrl(slug, bucket, object.key);
  const kind = previewKind(object.contentType);

  return (
    <DetailPanel title={object.name}>
      {kind === "image" ? (
        <div class={`${x(s.imageFrame, ui.hairline)}`}>
          <img
            alt={object.name}
            class={x(s.previewImage, ui.maxWFull)}
            loading="lazy"
            src={url}
          />
        </div>
      ) : null}
      {kind === "text" ? (
        <R2TextPreview
          key={object.key}
          slug={slug}
          bucket={bucket}
          object={object}
        />
      ) : null}
      {kind === "binary" ? (
        <p class={x(ui.m0, ui.textSm, ui.opacity60)}>
          No preview for this type — download it to inspect the bytes.
        </p>
      ) : null}
      <dl class={x(s.metaGrid, ui.textSm)}>
        <dt class={x(ui.opacity60)}>Type</dt>
        <dd class={x(ui.m0, ui.minW0, ui.truncate, ui.fontMono, ui.textXs)} title={object.contentType ?? undefined}>
          {object.contentType ?? "—"}
        </dd>
        <dt class={x(ui.opacity60)}>Size</dt>
        <dd class={x(ui.m0)}>{formatBytes(object.size)}</dd>
        <dt class={x(ui.opacity60)}>Last modified</dt>
        <dd class={x(ui.m0)} title={formatDateTime(object.lastModified)}>
          {formatAgo(object.lastModified)}
        </dd>
        <dt class={x(ui.opacity60)}>ETag</dt>
        <dd class={x(ui.m0, ui.minW0, ui.truncate, ui.fontMono, ui.textXs)} title={object.etag ?? undefined}>
          {object.etag ?? "—"}
        </dd>
      </dl>
      <div class={x(ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.mtAuto)}>
        <a
          class={button({ variant: "secondary", size: "sm" })}
          download={object.name}
          href={url}
        >
          <DownloadIcon />
          Download
        </a>
        <CopyButton label={`Copy URL for ${object.name}`} value={url} />
        {canWrite ? (
          <button
            type="button"
            class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.dangerText)}`}
            onclick={() => {
              confirming.set(true);
            }}
          >
            <TrashIcon />
            Delete
          </button>
        ) : null}
      </div>
      {confirming() ? (
        <ConfirmModal
          busy={busy}
          consequence={`“${object.key}” is deleted from R2. This cannot be undone.`}
          onCancel={() => {
            confirming.set(false);
          }}
          onConfirm={() => {
            confirming.set(false);
            onDelete(object.key);
          }}
          title={`Delete ${object.name}?`}
        />
      ) : null}
    </DetailPanel>
  );
}

export function DetailsPlaceholder() {
  return (
    <DetailPanel title="Details">
      <DataEmptyState
        hint="Select a file to preview it, download it or copy its URL."
        title="Nothing selected"
      />
    </DetailPanel>
  );
}
