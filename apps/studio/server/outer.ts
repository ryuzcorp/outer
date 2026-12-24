/** What the editor does on Outer, through its MCP tools. */
import { checkProjectPath } from "areia/live";
import { Effect, Schema } from "effect";

import { answerFailure, fetchJson, OuterError, outerUrl } from "./http.ts";
import type { RouteContext } from "./http.ts";
import { currentSession } from "./oauth.ts";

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
  use: (call: CallTool) => Effect.Effect<A, OuterError>,
): Effect.Effect<Response, OuterError> =>
  Effect.gen(function* steps() {
    const { cookie, session } = yield* currentSession(context);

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

export const account = (context: RouteContext) =>
  withTools(context, (call) =>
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

export const deployStatus = (context: RouteContext, app: string) =>
  withTools(context, (call) =>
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

/** The website's own files; nothing else in an app may be touched. */
const PagePath = Schema.String.check(
  Schema.isPattern(/^pages\/(?!.*(?:^|\/)\.\.(?:\/|$))/su),
  Schema.isMaxLength(512),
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
  slug: Schema.String.check(Schema.isMaxLength(MAX_SLUG)),
});

const Listing = Schema.Struct({
  files: Schema.Array(
    Schema.Struct({
      error: Schema.optional(Schema.String),
      path: Schema.String,
    }),
  ),
  truncated: Schema.optional(Schema.Boolean),
});

/** Every website this editor publishes contains this file. */
const MARKER = "pages/_site/areia/index.ts";

/** What a publish writes and may take away again: the site's folder and its
 * route files, one `index` in the folder of each address. */
const PUBLISHED = /^pages\/(?:_site\/|(?:(?!_)[^/]+\/)*index(?:\.server)?\.tsx?$)/u;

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

/** Commit the website to a new app, or over one it published before. */
export const publish = (
  context: RouteContext,
  { deletes, files, isNew, slug }: typeof PublishRequest.Type,
) =>
  withTools(context, (call) =>
    Effect.gen(function* steps() {
      yield* checkSizes(files);
      yield* checkPaths([...files.map(({ path }) => path), ...deletes]);
      let stale = deletes;

      if (isNew) {
        yield* call("create_app", { slug, template: "app", wait: false }, Schema.Unknown);
      } else {
        const site = yield* call("read_files", { app: slug, list: "pages" }, Listing);

        const published = site.files.map(({ path }) => path);

        if (!published.includes(MARKER)) {
          return yield* new OuterError({
            message: `"${slug}" is an app you made another way. Publishing would replace its pages, so pick another address.`,
            status: 409,
          });
        }

        // Part of a listing would leave removed pages live.
        if (site.truncated === true) {
          return yield* new OuterError({
            message: `"${slug}" holds too many files to update from here. Pick another address.`,
            status: 409,
          });
        }

        const kept = new Set(files.map(({ path }) => path));
        stale = published.filter((path) => PUBLISHED.test(path) && !kept.has(path));
      }

      yield* call(
        "commit",
        {
          app: slug,
          deletes: stale,
          message: "Publish from Studio",
          wait: false,
          writes: files,
        },
        Schema.Unknown,
      );

      return null;
    }),
  );
