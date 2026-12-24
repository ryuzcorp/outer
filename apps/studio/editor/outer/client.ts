/** Outer from the browser, through this app's own `/outer` routes. */
import type { ProjectFiles } from "areia/project";
import { createWebsite } from "areia/website";
import type { PageArtboard } from "areia/website";

import { OUTER_CHANNEL } from "./channel.ts";

export interface OuterAccount {
  readonly apps: readonly { readonly slug: string; readonly url: string }[];
  readonly email: string;
}

interface DeployStatus {
  readonly error?: string;
  readonly status: string;
  readonly url?: string;
  readonly user_message?: string;
}

/** A refusal with Outer's own words, or this app's. */
export class OuterRefusalError extends Error {
  /** Publishing would replace work made outside Studio; `replace` allows it. */
  readonly changed: boolean;

  constructor(message: string, changed = false) {
    super(message);
    this.name = "OuterRefusalError";
    this.changed = changed;
  }
}

const request = async <T>(route: string, init?: RequestInit): Promise<T> => {
  const response = await fetch(`/outer/${route}`, init);

  // SAFETY: the routes are part of this app; both sides share these shapes.
  const body = (await response.json()) as T & { code?: string; error?: string };

  if (!response.ok) {
    throw new OuterRefusalError(
      body.error ?? "Outer could not do that. Try again.",
      body.code === "changed",
    );
  }

  return body;
};

/** The connected account, or null. */
export const getOuter = async (signal?: AbortSignal): Promise<OuterAccount | null> => {
  const { status } = await fetch("/outer/session", { signal });

  if (status === 401) {
    throw new OuterRefusalError("Sign in to Studio to publish.");
  }

  return status === 204 ? request<OuterAccount>("apps", { signal }) : null;
};

/**
 * Sign in in a popup, because leaving the page would lose the dialog.
 * Resolves once the popup is done or closed.
 */
export const connect = (): Promise<OuterAccount | null> => {
  const { promise, resolve } = Promise.withResolvers<OuterAccount | null>();
  const popup = window.open("/outer/connect", "outer", "width=520,height=720");
  const channel = new BroadcastChannel(OUTER_CHANNEL);

  const finish = (): void => {
    clearInterval(watch);
    channel.close();
    resolve(getOuter());
  };

  // A closed popup sends no event, so look for it.
  const watch = setInterval(() => {
    if (!popup || popup.closed) {
      finish();
    }
  }, 500);

  channel.addEventListener("message", finish);

  return promise;
};

export const disconnect = async (): Promise<void> => {
  await fetch("/outer/disconnect", { method: "POST" });
};

const toBase64 = (bytes: Uint8Array): string => {
  let binary = "";

  for (const byte of bytes) {
    binary += String.fromCodePoint(byte);
  }

  return btoa(binary);
};

/**
 * Publish the project's website and resolve with its address once live.
 * `signal` stops waiting; a commit already sent still builds.
 */
export const publish = async ({
  artboards,
  files,
  isNew,
  onPhase,
  replace,
  signal,
  slug,
}: {
  readonly artboards: readonly PageArtboard[];
  readonly files: ProjectFiles;
  readonly isNew: boolean;
  readonly onPhase: (phase: "building" | "sending") => void;
  /** Replace what was changed outside Studio. */
  readonly replace: boolean;
  readonly signal: AbortSignal;
  readonly slug: string;
}): Promise<string> => {
  const { deletes, writes } = createWebsite(files, artboards);
  onPhase("sending");

  await request("publish", {
    body: JSON.stringify({
      deletes,
      files: [...writes].map(([path, content]) =>
        content instanceof Uint8Array ? { base64: toBase64(content), path } : { content, path },
      ),
      isNew,
      replace,
      slug,
    }),
    headers: { "Content-Type": "application/json" },
    method: "POST",
    signal,
  });
  onPhase("building");

  while (true) {
    // Outer holds each request open while it builds, so this does not spin.
    // oxlint-disable-next-line no-await-in-loop -- one question at a time.
    const { error, status, url, user_message } = await request<DeployStatus>(
      `status?app=${encodeURIComponent(slug)}`,
      { signal },
    );

    if (status === "success" && url) {
      return url;
    }

    if (status === "blocked" || status === "failed") {
      throw new OuterRefusalError(
        user_message ??
          error ??
          "Outer could not build the website. Check your pages and try again.",
      );
    }
  }
};
