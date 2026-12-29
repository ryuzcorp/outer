import { mediaTypeOf, parseManifest, parseMedia } from "areia/live";
import type { Artboard, ArtboardConnection, CanvasOp, JsonValue, Selection } from "areia/live";
import { Schema } from "effect";

import { MAX_CANVAS_OPS, MAX_FILE_SIZE } from "./live/limits.ts";
import type { ShotAnswer } from "./live/project.ts";
import type { AgentRefusal } from "./live/room-actions.ts";
import { cappedText } from "areia/live";
import { ProjectCreateError, cleanProjectName } from "./projects.ts";

/**
 * The agent endpoint's operations: structured values in, structured
 * values out. The canvas holds artboards; each artboard is one file
 * default-exporting an Ilha component. An address makes it a page, a
 * length makes it a sequence, neither makes it an image.
 *
 * Agent edits apply against the CURRENT text in the room: no base, no
 * history to rebase over. An exact old/new replacement either lands as
 * the smallest text change or refuses with the closest current text; an
 * edit that stops parsing refuses and the project stays as it was,
 * unless the file already fails to parse — then any edit goes through,
 * so a broken file can be repaired step by step instead of locking the
 * agent out. The call key makes retries safe: a call that fails without
 * an answer may or may not have applied, so retrying with the same key
 * answers with the first call's result instead of applying twice.
 */

export interface AgentState {
  readonly files: Record<string, string | undefined>;
  /** The canvas as `studio.json`. */
  readonly canvas: string;
  /** Applied updates so far; informational only. */
  readonly version: number;
  readonly presence: {
    readonly connection: string;
    readonly presence: {
      readonly author: string;
      readonly selection: Selection;
      readonly shots: boolean;
    };
  }[];
}

/**
 * What the operations need from the server. The caller is already proved
 * (the agent secret) and the account named. `owns` names the caller's
 * projects; every project here belongs to that account, and anything
 * else answers unknown before any room is touched. The route answers
 * through the room's actions, which return refusals for domain
 * complaints and throw only for unexpected failures.
 */
export interface AgentNet {
  /** True when the named project belongs to the calling account. */
  readonly owns: (id: string) => Promise<boolean>;
  /** The caller's projects, newest change last. */
  readonly listProjects: () => Promise<readonly { id: string; name: string; updatedAt: number }[]>;
  /** Create a project and seed its room once; the key makes it idempotent. */
  readonly createProject: (
    name: string,
    key: string,
  ) => Promise<{ id: string; name: string; updatedAt: number }>;
  /** The document, canvas and presence of one of the caller's projects. */
  readonly state: (name: string) => Promise<AgentState>;
  /** An exact agent replacement against the current text. */
  readonly editText: (
    name: string,
    call: { key: string; file: string; old: string; next: string },
  ) => Promise<{ version: number; text: string } | AgentRefusal>;
  /** An agent file creation with its full text. */
  readonly createFile: (
    name: string,
    call: { key: string; file: string; text: string },
  ) => Promise<{ version: number; text: string } | AgentRefusal>;
  /** Agent canvas ops as one transaction, answering the artboard count. */
  readonly editCanvas: (
    name: string,
    call: { key: string; ops: readonly CanvasOp[] },
  ) => Promise<{ artboards: number; version: number; text: string } | AgentRefusal>;
  /** One screenshot round trip: whose tab answered, and its PNG if real. */
  readonly shot: (name: string) => Promise<ShotAnswer>;
}

/** One agent call's answer: a value, or the text the agent can act on. */
export type AgentAnswer = { readonly value: JsonValue } | { readonly error: string };

const ProjectId = cappedText(128);
const FilePath = cappedText(256);
const FileText = cappedText(MAX_FILE_SIZE);

const ProjectArgs = Schema.Tuple([ProjectId]);
const NameArgs = Schema.Tuple([Schema.String]);
const ReadArgs = Schema.Tuple([ProjectId, FilePath]);
const WriteArgs = Schema.Tuple([ProjectId, FilePath, FileText]);
const EditArgs = Schema.Tuple([ProjectId, FilePath, FileText, FileText]);

const AddOp = Schema.Struct({
  duration: Schema.optional(Schema.Number),
  file: cappedText(256),
  id: cappedText(128),
  name: Schema.optional(cappedText(256)),
  op: Schema.Literal("add"),
  path: Schema.optional(cappedText(256)),
  width: Schema.Number,
  x: Schema.optional(Schema.Number),
  y: Schema.optional(Schema.Number),
  height: Schema.Number,
});

const MoveOp = Schema.Struct({
  id: cappedText(128),
  op: Schema.Literal("move"),
  x: Schema.Number,
  y: Schema.Number,
});

const ResizeOp = Schema.Struct({
  height: Schema.Number,
  id: cappedText(128),
  op: Schema.Literal("resize"),
  width: Schema.Number,
});

const RenameOp = Schema.Struct({
  id: cappedText(128),
  name: cappedText(256),
  op: Schema.Literal("rename"),
});

const SetOp = Schema.Struct({
  duration: Schema.optional(Schema.NullOr(Schema.Number)),
  id: cappedText(128),
  op: Schema.Literal("set"),
  path: Schema.optional(Schema.NullOr(cappedText(256))),
});

const RemoveOp = Schema.Struct({
  id: cappedText(128),
  op: Schema.Literal("remove"),
});

const CanvasOpSchema = Schema.Union([AddOp, MoveOp, ResizeOp, RenameOp, SetOp, RemoveOp]);
const UpdateArgs = Schema.Tuple([ProjectId, Schema.Array(CanvasOpSchema)]);

/** The canvas value before it becomes plain JSON on the wire. */
interface CanvasWire {
  readonly artboards: readonly Artboard[];
  readonly connections: readonly ArtboardConnection[];
  readonly open: readonly { readonly artboard: string; readonly author: string }[];
}

/**
 * Plain JSON for the wire: the manifest's optional fields stay absent
 * (which `JsonValue` refuses as `undefined`), so the round trip names the
 * shape plain JSON actually has. A clone would keep the absent fields and
 * prove nothing, which is why this is not `structuredClone`.
 */
const toJson = (value: CanvasWire): JsonValue =>
  // SAFETY: a JSON round trip yields plain JSON data by construction.
  // eslint-disable-next-line unicorn/prefer-structured-clone -- the round trip is the point: it drops absent optionals, a clone keeps them.
  JSON.parse(JSON.stringify(value)) as JsonValue;

/** The lines around the best match of `old`, so a retry can add context. */
export const closestText = (current: string, old: string): string => {
  const lines = current.split("\n");

  const first =
    old
      .split("\n")
      .find((line) => line.trim() !== "")
      ?.trim() ?? "";

  let at = first === "" ? 0 : lines.findIndex((line) => line.includes(first));

  if (at === -1) {
    const words = new Set(first.split(/\s+/u).filter((word) => word !== ""));
    let best = 0;
    at = 0;

    for (const [index, line] of lines.entries()) {
      const hits = line.split(/\s+/u).filter((word) => words.has(word)).length;

      if (hits > best) {
        best = hits;
        at = index;
      }
    }
  }

  return lines.slice(Math.max(0, at - 12), at + 13).join("\n");
};

const unknownProject = (project: string): AgentAnswer => ({
  error: `unknown project ${project}`,
});

/** The schema's complaint on one line, so a program mistake reads as one sentence. */
const shortReason = (message: string): string =>
  message
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "")
    .join(" ")
    .slice(0, 200);

/** One call the endpoint answers: decode, prove, run. */
export interface AgentCall {
  readonly call: (net: AgentNet, args: JsonValue, key: string) => Promise<AgentAnswer>;
}

/**
 * One table entry: the schema infers the tuple type, so the run takes
 * exactly what the schema proved — no cast. A program mistake answers
 * 200 with the signature and the reason. The project resolves once,
 * after the decode: the id comes typed out of the proved tuple, and
 * anything else answers unknown before any room is touched. Anything
 * the run throws is unexpected and rides up to the route's 503.
 */
const agentOperation = <S extends Schema.ConstraintDecoder<unknown>>(
  signature: string,
  schema: S,
  projectOf: ((args: S["Type"]) => string) | null,
  run: (net: AgentNet, args: S["Type"], key: string) => Promise<AgentAnswer>,
): AgentCall => ({
  call: async (net, args, key) => {
    let decoded: S["Type"];

    try {
      decoded = Schema.decodeUnknownSync(schema)(args);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);

      return { error: `${signature}: ${shortReason(message)}` };
    }

    if (projectOf !== null) {
      const id = projectOf(decoded);

      if (!(await net.owns(id))) {
        return unknownProject(id);
      }
    }

    return run(net, decoded, key);
  },
});

const runProjects = async (net: AgentNet, args: readonly unknown[]): Promise<AgentAnswer> => {
  if (args.length !== 0) {
    return { error: "studio.projects takes (): Expected no arguments" };
  }

  const listed = await net.listProjects();

  return {
    value: listed.map((project) => ({
      id: project.id,
      name: project.name,
      updatedAt: project.updatedAt,
    })),
  };
};

const runCreateProject = async (
  net: AgentNet,
  [name]: readonly [string],
  key: string,
): Promise<AgentAnswer> => {
  const cleaned = cleanProjectName({ name });

  if (cleaned === null) {
    return { error: "a name of 1 to 80 characters is required" };
  }

  try {
    const project = await net.createProject(cleaned, key);

    return { value: { id: project.id, name: project.name } };
  } catch (error) {
    // Past the cap is a domain refusal the agent can act on; anything
    // else (a seed that never landed, D1 trouble) is unexpected and
    // rides up to the route's 503, so Outer retries with the same key.
    if (error instanceof ProjectCreateError && error.status === 403) {
      return { error: error.message };
    }

    throw error;
  }
};

const runCanvas = async (net: AgentNet, [project]: readonly [string]): Promise<AgentAnswer> => {
  const state = await net.state(project);

  let manifest;

  try {
    manifest = parseManifest(state.canvas);
  } catch (error) {
    return { error: error instanceof Error ? error.message : "the canvas is broken" };
  }

  return {
    value: toJson({
      artboards: manifest.artboards,
      connections: manifest.connections,
      open: state.presence.flatMap((item) =>
        item.presence.selection === null
          ? []
          : [{ artboard: item.presence.selection.artboard, author: item.presence.author }],
      ),
    }),
  };
};

const runFiles = async (net: AgentNet, [project]: readonly [string]): Promise<AgentAnswer> => {
  const state = await net.state(project);

  return { value: Object.keys(state.files).toSorted() };
};

/**
 * The binding a media file imports under: its stem when that names valid
 * JavaScript, `media` otherwise.
 */
const mediaBinding = (file: string): string => {
  const stem = file.split("/").pop()?.split(".").slice(0, -1).join(".") ?? "";

  return /^[A-Za-z_$][A-Za-z0-9_$]*$/u.test(stem) ? stem : "media";
};

const runRead = async (
  net: AgentNet,
  [project, file]: readonly [string, string],
): Promise<AgentAnswer> => {
  const state = await net.state(project);
  const source = state.files[file];

  if (source === undefined) {
    return { error: `unknown file ${file}` };
  }

  // A media file's line names bytes, not text: answer what the bytes are
  // and how to import them instead of the raw line, so the agent shows a
  // picture or plays a sound rather than quoting a hash. Pictures import
  // the file and render an `img`; sounds ride the areia Audio component.
  if (mediaTypeOf(file) !== null) {
    const ref = parseMedia(file, source);

    if (ref === null) {
      return { value: source };
    }

    const binding = mediaBinding(file);
    const image = ref.type.startsWith("image/");

    return {
      value: {
        file,
        hash: ref.hash,
        import: image
          ? `import ${binding} from "./${file}";`
          : `import ${binding} from "./${file}";\nimport { Audio } from "areia";`,
        size: ref.size,
        type: ref.type,
        use: image ? `<img src={${binding}} />` : `<Audio src={${binding}} />`,
      },
    };
  }

  return { value: source };
};

/**
 * Pictures and sounds arrive through the editor's upload, never through
 * agent writes: the bytes behind a media line are content-named, so an
 * agent cannot conjure them by typing a line.
 */
const mediaRefusal = (file: string, verb: string): AgentAnswer => ({
  error: `a person adds pictures and sounds in the editor; agents cannot ${verb} ${file} — ask them to add it there.`,
});

const runWrite = async (
  net: AgentNet,
  [project, file, text]: readonly [string, string, string],
  key: string,
): Promise<AgentAnswer> => {
  if (mediaTypeOf(file) !== null) {
    return mediaRefusal(file, "write");
  }

  const adopted = await net.createFile(project, { file, key, text });

  if ("refused" in adopted) {
    // The file is there: the closest current text says what to edit
    // instead. Anything else stands on the refusal's message.
    if (adopted.kind === "exists") {
      const state = await net.state(project);
      const current = state.files[file] ?? "";

      return {
        error: `${file} already exists. Edit it instead of writing it. The closest current text:\n${closestText(current, text)}`,
      };
    }

    return { error: adopted.refused };
  }

  return { value: { file } };
};

const runEdit = async (
  net: AgentNet,
  [project, file, old, next]: readonly [string, string, string, string],
  key: string,
): Promise<AgentAnswer> => {
  if (mediaTypeOf(file) !== null) {
    return mediaRefusal(file, "edit");
  }

  const state = await net.state(project);
  const current = state.files[file];

  if (current === undefined) {
    return { error: `${file} does not exist. Pass its full text to write to add it.` };
  }

  const adopted = await net.editText(project, { file, key, next, old });

  if ("refused" in adopted) {
    // The old text is not there: the closest current text says what to
    // match instead. Anything else stands on the refusal's message.
    if (adopted.kind === "missing-text") {
      return {
        error: `that text is not in ${file}. The closest current text:\n${closestText(current, old)}`,
      };
    }

    return { error: adopted.refused };
  }

  return { value: { file } };
};

const runUpdate = async (
  net: AgentNet,
  [project, ops]: readonly [string, readonly CanvasOp[]],
  key: string,
): Promise<AgentAnswer> => {
  if (ops.length === 0) {
    return { error: "ops is required: at least one add, move, resize, rename, set or remove" };
  }

  if (ops.length > MAX_CANVAS_OPS) {
    return { error: `at most ${MAX_CANVAS_OPS} canvas ops per call` };
  }

  const adopted = await net.editCanvas(project, { key, ops });

  if ("refused" in adopted) {
    return { error: adopted.refused };
  }

  return { value: { artboards: adopted.artboards } };
};

const runScreenshot = async (net: AgentNet, [project]: readonly [string]): Promise<AgentAnswer> => {
  const state = await net.state(project);

  if (!state.presence.some((item) => item.presence.shots)) {
    return {
      error:
        "No editor tab is open on this project, so there is nothing to see through. Ask the person to open it, then try again.",
    };
  }

  const { missing, png } = await net.shot(project);

  if (png === null) {
    return { error: "An editor tab is open but could not take the picture. Try again." };
  }

  return { value: { missing, png } };
};

/** The first tuple element names the project. */
const firstOf = (args: readonly [string, ...unknown[]]): string => args[0];

/** Every call the endpoint answers: nine names, one table. */
const operations = {
  canvas: agentOperation("studio.canvas takes (project)", ProjectArgs, firstOf, runCanvas),
  createProject: agentOperation(
    "studio.createProject takes (name)",
    NameArgs,
    null,
    runCreateProject,
  ),
  edit: agentOperation("studio.edit takes (project, file, old, new)", EditArgs, firstOf, runEdit),
  files: agentOperation("studio.files takes (project)", ProjectArgs, firstOf, runFiles),
  projects: agentOperation(
    "studio.projects takes ()",
    Schema.Array(Schema.Unknown),
    null,
    runProjects,
  ),
  read: agentOperation("studio.read takes (project, file)", ReadArgs, firstOf, runRead),
  screenshot: agentOperation(
    "studio.screenshot takes (project)",
    ProjectArgs,
    firstOf,
    runScreenshot,
  ),
  update: agentOperation("studio.update takes (project, ops)", UpdateArgs, firstOf, runUpdate),
  write: agentOperation("studio.write takes (project, file, text)", WriteArgs, firstOf, runWrite),
} satisfies Record<string, AgentCall>;

/** True when the program named a call the endpoint answers. */
export const isOperationName = (name: string): name is keyof typeof operations =>
  Object.hasOwn(operations, name);

/**
 * Run one agent call for an already proved caller. The project resolves
 * once, here: the first argument names it, except the two calls that
 * name none — anything else answers unknown before any room is touched.
 * A program mistake answers 200 with the signature and the reason; only
 * an unknown name throws, which the route answers as a 400. Anything
 * unexpected (D1 down, the room gone) propagates, which the route
 * answers as a 503 with the same key safe to retry.
 */
export const handleAgent = (
  net: AgentNet,
  name: string,
  args: JsonValue,
  key: string,
): Promise<AgentAnswer> => {
  if (!isOperationName(name)) {
    throw new Error("malformed");
  }

  return operations[name].call(net, args, key);
};
