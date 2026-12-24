/**
 * What a publish wrote into an app, kept in the app itself, so the next one
 * can tell its own files from ones changed or added by hand.
 */

import { Schema } from "effect";

/** The website's own files; nothing else in an app may be touched. */
export const PagePath = Schema.String.check(
  Schema.isPattern(/^pages\/(?!.*(?:^|\/)\.\.(?:\/|$))/su),
  Schema.isMaxLength(512),
);

export const RECORD_PATH = "pages/_site/studio-files.json";

/** A file's git blob id, as Outer reports it, and its size in bytes. */
export interface FileState {
  readonly blob: string;
  readonly size: number;
}

const Record = Schema.fromJsonString(
  Schema.Struct({
    files: Schema.Record(PagePath, Schema.Struct({ blob: Schema.String, size: Schema.Number })),
  }),
);

/** The record in `text`; empty when it no longer reads as one. */
export const parseRecord = (text: string): ReadonlyMap<string, FileState> => {
  const decoded = Schema.decodeUnknownOption(Record)(text);

  return new Map(decoded._tag === "Some" ? Object.entries(decoded.value.files) : []);
};

export const formatRecord = (files: ReadonlyMap<string, FileState>): string =>
  `${JSON.stringify({ files: Object.fromEntries([...files].toSorted()) }, null, 2)}\n`;

export const fileState = async (bytes: Uint8Array): Promise<FileState> => {
  const header = new TextEncoder().encode(`blob ${String(bytes.length)}\0`);
  const object = new Uint8Array(header.length + bytes.length);
  object.set(header);
  object.set(bytes, header.length);
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-1", object));

  return {
    blob: Array.from(digest, (byte) => byte.toString(16).padStart(2, "0")).join(""),
    size: bytes.length,
  };
};

/** The address a file under `pages/` answers at, or null when it is no page. */
export const pageAddress = (path: string): string | null => {
  const route = /^pages\/(?<route>.+?)(?:\.server)?\.(?:[jt]sx?|mdx?)$/u.exec(path)?.groups?.route;

  if (route === undefined) {
    return null;
  }

  const segments = route.split("/");

  if (segments.some((segment) => segment.startsWith("_")) || segments.at(-1) === "layout") {
    return null;
  }

  if (segments.at(-1) === "index") {
    segments.pop();
  }

  return `/${segments.join("/")}`;
};

/** An app's files as they are now. `blob` is null when it cannot be read. */
export type AppFiles = ReadonlyMap<string, { readonly blob: string | null; readonly size: number }>;

export interface Plan {
  /** Files an earlier publish wrote that this site no longer has. */
  readonly stale: readonly string[];
  /** Work made outside Studio that publishing would replace. */
  readonly changed: readonly string[];
  /** Hand-made pages at addresses the site wants; replacing removes them. */
  readonly occupied: readonly string[];
}

export const planPublish = (
  current: AppFiles,
  record: ReadonlyMap<string, FileState>,
  next: ReadonlyMap<string, FileState>,
): Plan => {
  const stale: string[] = [];
  const changed: string[] = [];
  const occupied: string[] = [];

  const addresses = new Set(
    [...next.keys()].flatMap((path) => {
      const address = pageAddress(path);

      return address === null ? [] : [address];
    }),
  );

  for (const [path, now] of current) {
    const wrote = record.get(path);
    const write = next.get(path);

    if (wrote !== undefined) {
      if (write === undefined) {
        stale.push(path);
      }

      const edited = now.size !== wrote.size || (now.blob !== null && now.blob !== wrote.blob);

      // An edit that already says what the site would write loses nothing.
      if (edited && (write === undefined || now.blob !== write.blob)) {
        changed.push(path);
      }
    } else if (write !== undefined && now.blob !== write.blob) {
      changed.push(path);
    } else if (write === undefined && addresses.has(pageAddress(path) ?? "")) {
      occupied.push(path);
    }
  }

  return { changed, occupied, stale };
};
