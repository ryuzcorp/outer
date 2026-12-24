/** What the editor does on Outer, through its MCP tools. */
import { checkProjectPath } from "areia/live";
import { Effect, Schema } from "effect";

import { answerFailure, fetchJson, OuterError, outerUrl } from "./http.ts";
import type { RouteContext } from "./http.ts";
import { currentSession } from "./oauth.ts";
import {
  fileState,
  formatRecord,
  PagePath,
  parseRecord,
  planPublish,
  RECORD_PATH,
} from "./site-record.ts";
import type { AppFiles, FileState } from "./site-record.ts";

type Json = boolean | number | string | readonly Json[] | { [key: string]: Json };

/** Call one tool and decode what it returns. */
type CallTool = <T>(
  name: string,
  args: Record<string, Json>,
  result: Schema.ConstraintDecoder<T>,
) => Effect.Effect<T, OuterError>;

const ToolAnswer = Schema.Struct({
  error: Schema.optional(
    Schema.Struct({
      data: Schema.optional(Schema.Struct({ user_message: Schema.optional(Schema.String) })),
      message: Schema.String,
    }),
  ),
  result: Schema.optional(Schema.Struct({ structuredContent: Schema.Unknown })),
});

/** Run `use` as the signed-in user and answer its result as JSON. */
const withTools = <A>(
  context: RouteContext,
  studio: string,
  use: (call: CallTool) => Effect.Effect<A, OuterError>,
): Effect.Effect<Response, OuterError> =>
  Effect.gen(function* steps() {
    const { cookie, session } = yield* currentSession(context, studio);

    const call: CallTool = (name, args, result) =>
      Effect.gen(function* toolSteps() {
        const answer = yield* fetchJson(
          `${outerUrl(context)}/mcp`,
          {
            body: JSON.stringify({
              id: 1,
              jsonrpc: "2.0",
              method: "tools/call",
              params: { arguments: args, name },
            }),
            headers: {
              Accept: "application/json",
              Authorization: `Bearer ${session.accessToken}`,
              "Content-Type": "application/json",
            },
            method: "POST",
          },
          ToolAnswer,
        );

        if (answer.error) {
          const { data, message } = answer.error;

          return yield* new OuterError({
            message: data?.user_message ?? message,
            status: 422,
          });
        }

        return yield* Schema.decodeUnknownEffect(result)(answer.result?.structuredContent).pipe(
          Effect.mapError(
            () =>
              new OuterError({
                message: `Outer changed how "${name}" answers.`,
                status: 502,
              }),
          ),
        );
      });

    const response = yield* answerFailure(
      use(call).pipe(Effect.map((body) => Response.json(body ?? null))),
    );

    if (cookie) {
      response.headers.append("Set-Cookie", cookie);
    }

    return response;
  });

export const account = (context: RouteContext, studio: string) =>
  withTools(context, studio, (call) =>
    Effect.gen(function* steps() {
      const { email } = yield* call("whoami", {}, Schema.Struct({ email: Schema.String }));

      const { apps } = yield* call(
        "list_apps",
        {},
        Schema.Struct({
          apps: Schema.Array(Schema.Struct({ slug: Schema.String, url: Schema.String })),
        }),
      );

      return { apps, email };
    }),
  );

export const deployStatus = (context: RouteContext, studio: string, app: string) =>
  withTools(context, studio, (call) =>
    call(
      "deploy_status",
      { app, wait: true },
      Schema.Struct({
        error: Schema.optional(Schema.String),
        status: Schema.String,
        url: Schema.optional(Schema.String),
        user_message: Schema.optional(Schema.String),
      }),
    ),
  );

/** Refuse publish paths the live document would never hold. */
const checkPaths = (paths: readonly string[]): Effect.Effect<void, OuterError> => {
  for (const path of paths) {
    const rest = path.startsWith("pages/") ? path.slice("pages/".length) : path;
    const problem = checkProjectPath(rest);

    if (problem !== null) {
      return Effect.fail(
        new OuterError({
          message: `${rest} is not a path this editor publishes.`,
          status: 400,
        }),
      );
    }
  }

  return Effect.void;
};

/** Outer's limits for one commit, in bytes. */
const MAX_TEXT = 256 * 1024;
const MAX_FILE = 10 * 1024 * 1024;
const MAX_TOTAL = 25 * 1024 * 1024;

/** Publish slugs and base64 payloads are capped at decode, like text. */
const MAX_SLUG = 64;
const MAX_BASE64 = 14 * 1024 * 1024;

export const PublishRequest = Schema.Struct({
  deletes: Schema.Array(PagePath),
  files: Schema.Array(
    Schema.Union([
      Schema.Struct({
        content: Schema.String.check(Schema.isMaxLength(MAX_TEXT)),
        path: PagePath,
      }),
      Schema.Struct({
        base64: Schema.String.check(Schema.isMaxLength(MAX_BASE64)),
        path: PagePath,
      }),
    ]),
  ),
  isNew: Schema.Boolean,
  /** The user agreed to replace what was changed outside Studio. */
  replace: Schema.Boolean,
  slug: Schema.String.check(Schema.isMaxLength(MAX_SLUG)),
});

const Listing = Schema.Struct({
  files: Schema.Array(
    Schema.Struct({
      error: Schema.optional(Schema.String),
      path: Schema.String,
      size: Schema.optional(Schema.Number),
    }),
  ),
  sha: Schema.String,
  truncated: Schema.optional(Schema.Boolean),
});

const Contents = Schema.Struct({
  files: Schema.Array(
    Schema.Struct({
      blob: Schema.optional(Schema.String),
      error: Schema.optional(Schema.String),
      path: Schema.String,
      text: Schema.optional(Schema.String),
    }),
  ),
});

type Content = (typeof Contents.Type)["files"][number];

/** Every website this editor publishes contains this file. */
const MARKER = "pages/_site/areia/index.ts";

/** Outer refuses to read a file over this; its size is all there is. */
const READ_CAP = 256 * 1024;

/** What one `read_files` call takes without cutting anything. */
const READ_FILES = 20;
const READ_BYTES = 128 * 1024;

/** Read `paths` of an app, in as few calls as Outer's limits allow. */
const readContents = (
  call: CallTool,
  app: string,
  paths: readonly string[],
  sizes: ReadonlyMap<string, number>,
): Effect.Effect<ReadonlyMap<string, Content>, OuterError> =>
  Effect.gen(function* steps() {
    const contents = new Map<string, Content>();
    let waiting = paths.filter((path) => (sizes.get(path) ?? 0) <= READ_CAP);

    while (waiting.length > 0) {
      let bytes = 0;
      let count = 0;

      for (const path of waiting.slice(0, READ_FILES)) {
        bytes += sizes.get(path) ?? 0;

        if (count > 0 && bytes > READ_BYTES) {
          break;
        }

        count += 1;
      }

      const batch = waiting.slice(0, count);
      waiting = waiting.slice(count);

      const { files } = yield* call(
        "read_files",
        { app, files: batch.map((path) => ({ path })) },
        Contents,
      );

      for (const file of files) {
        if (file.blob !== undefined) {
          contents.set(file.path, file);
        } else if (file.error?.startsWith("skipped:") === true) {
          waiting.push(file.path);
        } else if (!/ is (?:binary|not UTF-8)/u.test(file.error ?? "")) {
          // Publishing over a file that could not be read might lose work.
          return yield* new OuterError({
            message: `Outer could not read ${file.path} in "${app}". Try again.`,
            status: 502,
          });
        }
      }
    }

    return contents;
  });

/** `read_files` numbers every line; this is the text without the numbers. */
const unnumbered = (text: string): string => text.replaceAll(/^\d+│ /gmu, "");

/** What is in `app` now, and what the last publish says it wrote there. */
const inspect = (call: CallTool, app: string, next: ReadonlyMap<string, FileState>) =>
  Effect.gen(function* steps() {
    const listing = yield* call("read_files", { app, list: "pages" }, Listing);

    const sizes = new Map(
      listing.files.flatMap(({ error, path, size }) =>
        error === undefined ? [[path, size ?? 0] as const] : [],
      ),
    );

    if (!sizes.has(MARKER)) {
      return yield* new OuterError({
        message: `"${app}" is an app you made another way. Publishing would replace its pages, so pick another address.`,
        status: 409,
      });
    }

    // Part of a listing would leave removed pages live.
    if (listing.truncated === true) {
      return yield* new OuterError({
        message: `"${app}" holds too many files to update from here. Pick another address.`,
        status: 409,
      });
    }

    // The record and the files about to be written usually fit one call.
    const first = yield* readContents(
      call,
      app,
      [RECORD_PATH, ...next.keys()].filter((path) => sizes.has(path)),
      sizes,
    );

    const record = parseRecord(unnumbered(first.get(RECORD_PATH)?.text ?? ""));

    const rest = yield* readContents(
      call,
      app,
      [...record.keys()].filter((path) => sizes.has(path) && !next.has(path)),
      sizes,
    );

    const current: AppFiles = new Map(
      [...sizes].flatMap(([path, size]) => {
        const blob = (first.get(path) ?? rest.get(path))?.blob ?? null;

        return path === RECORD_PATH ? [] : [[path, { blob, size }] as const];
      }),
    );

    return { current, head: listing.sha, record };
  });

/** The refusal that lists what publishing would replace. */
const changedFiles = (app: string, paths: readonly string[]): OuterError => {
  const named = paths.slice(0, 5).join(", ");
  const more = paths.length > 5 ? ` and ${String(paths.length - 5)} more` : "";

  return new OuterError({
    code: "changed",
    message: `"${app}" was changed outside Studio. Publishing would replace ${named}${more}.`,
    status: 409,
  });
};

/**
 * Check sizes before anything is created: an app whose first commit is refused
 * would keep the address without being a website that can be published again.
 */
const checkSizes = (
  files: (typeof PublishRequest.Type)["files"],
): Effect.Effect<void, OuterError> => {
  let total = 0;

  for (const file of files) {
    const isText = "content" in file;

    const size = isText
      ? new TextEncoder().encode(file.content).length
      : (file.base64.length * 3) / 4;

    total += size;

    if (size > (isText ? MAX_TEXT : MAX_FILE)) {
      return Effect.fail(
        new OuterError({
          message: `${file.path.replace("pages/_site/", "")} is too large for Outer (${isText ? "256 KB of text" : "10 MB"} at most).`,
          status: 413,
        }),
      );
    }
  }

  return total > MAX_TOTAL
    ? Effect.fail(
        new OuterError({
          message: "The website is too large for Outer (25 MB at most).",
          status: 413,
        }),
      )
    : Effect.void;
};

/** The bytes each publish path will hold, as git will name them. */
const written = (files: (typeof PublishRequest.Type)["files"]) =>
  Effect.tryPromise({
    catch: () => new OuterError({ message: "Not a website.", status: 400 }),
    try: async () =>
      new Map(
        await Promise.all(
          files.map(async (file) => {
            const bytes =
              "content" in file
                ? new TextEncoder().encode(file.content)
                : Uint8Array.from(atob(file.base64), (character) => character.codePointAt(0) ?? 0);

            return [file.path, await fileState(bytes)] as const;
          }),
        ),
      ),
  });

/** Commit the website to a new app, or over one it published before. */
export const publish = (
  context: RouteContext,
  studio: string,
  { deletes, files, isNew, replace, slug }: typeof PublishRequest.Type,
) =>
  withTools(context, studio, (call) =>
    Effect.gen(function* steps() {
      yield* checkSizes(files);
      yield* checkPaths([...files.map(({ path }) => path), ...deletes]);
      const next = yield* written(files.filter(({ path }) => path !== RECORD_PATH));
      let stale: readonly string[] = deletes;
      /** The commit the files were compared at. */
      let head: string | null = null;

      if (isNew) {
        yield* call("create_app", { slug, template: "app", wait: false }, Schema.Unknown);
      } else {
        const site = yield* inspect(call, slug, next);
        const plan = planPublish(site.current, site.record, next);
        const lost = [...plan.changed, ...plan.occupied];

        if (lost.length > 0 && !replace) {
          return yield* changedFiles(slug, lost);
        }

        stale = [...plan.stale, ...plan.occupied];
        ({ head } = site);
      }

      const commit = {
        app: slug,
        deletes: stale,
        message: "Publish from Studio",
        wait: false,
        writes: [
          ...files.filter(({ path }) => path !== RECORD_PATH),
          { content: formatRecord(next), path: RECORD_PATH },
        ],
      };

      // A commit made since the files were read is refused, not overwritten.
      yield* call("commit", head === null ? commit : { ...commit, base: head }, Schema.Unknown);

      return null;
    }),
  );
