import { LiveError, parseManifest } from "areia/live";
import type { Artboard, ArtboardConnection, CanvasOp, JsonValue, Selection } from "areia/live";
import { Schema } from "effect";

import { MAX_CANVAS_OPS, MAX_FILE_SIZE } from "./live/limits.ts";
import type { ShotAnswer } from "./live/project.ts";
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
 * (the agent secret) and the account named; every project here belongs
 * to that account, and anything else answers unknown. The route answers
 * through the room's actions.
 */
export interface AgentNet {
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
  ) => Promise<{ version: number; text: string }>;
  /** An agent file creation with its full text. */
  readonly createFile: (
    name: string,
    call: { key: string; file: string; text: string },
  ) => Promise<{ version: number; text: string }>;
  /** Agent canvas ops as one transaction, answering the artboard count. */
  readonly editCanvas: (
    name: string,
    call: { key: string; ops: readonly CanvasOp[] },
  ) => Promise<{ artboards: number; version: number; text: string }>;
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

const RemoveOp = Schema.Struct({
  id: cappedText(128),
  op: Schema.Literal("remove"),
});

const CanvasOpSchema = Schema.Union([AddOp, MoveOp, ResizeOp, RenameOp, RemoveOp]);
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

/**
 * One operation: its signature, its args, and its run. The run trusts
 * the decode: every cast below names the shape the schema just proved.
 */
interface AgentOperation {
  /** `studio.read takes (project, file)`: names the call in every mistake answer. */
  readonly signature: string;
  readonly decode: (args: JsonValue) => readonly unknown[];
  /** Index of the project id in the decoded args; null when the call names none. */
  readonly projectIndex: number | null;
  readonly run: (net: AgentNet, args: readonly unknown[], key: string) => Promise<AgentAnswer>;
}

// SAFETY: the table's decode proved this exact tuple shape in handleAgent just below.
const asTuple = <T extends readonly unknown[]>(args: readonly unknown[]): T => args as T;

const runProjects = async (net: AgentNet): Promise<AgentAnswer> => {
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
  args: readonly unknown[],
  key: string,
): Promise<AgentAnswer> => {
  const [name] = asTuple<readonly [string]>(args);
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

const runCanvas = async (net: AgentNet, args: readonly unknown[]): Promise<AgentAnswer> => {
  const [project] = asTuple<readonly [string]>(args);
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

const runFiles = async (net: AgentNet, args: readonly unknown[]): Promise<AgentAnswer> => {
  const [project] = asTuple<readonly [string]>(args);
  const state = await net.state(project);

  return { value: Object.keys(state.files).toSorted() };
};

const runRead = async (net: AgentNet, args: readonly unknown[]): Promise<AgentAnswer> => {
  const [project, file] = asTuple<readonly [string, string]>(args);
  const state = await net.state(project);
  const source = state.files[file];

  if (source === undefined) {
    return { error: `unknown file ${file}` };
  }

  return { value: source };
};

const runWrite = async (
  net: AgentNet,
  args: readonly unknown[],
  key: string,
): Promise<AgentAnswer> => {
  const [project, file, text] = asTuple<readonly [string, string, string]>(args);

  try {
    await net.createFile(project, { file, key, text });

    return { value: { file } };
  } catch (error) {
    // Errors cross the room action boundary as plain Errors, so match
    // the message: this string is this module's own contract with the
    // project layer. Other LiveErrors are domain refusals (an edit that
    // stops parsing) and answer 200; anything else is unexpected and
    // rides up to 503.
    if (error instanceof Error && error.message.includes("already exists")) {
      const state = await net.state(project);
      const current = state.files[file] ?? "";

      return {
        error: `${file} already exists. Edit it instead of writing it. The closest current text:\n${closestText(current, text)}`,
      };
    }

    if (error instanceof LiveError) {
      return { error: error.message };
    }

    throw error;
  }
};

const runEdit = async (
  net: AgentNet,
  args: readonly unknown[],
  key: string,
): Promise<AgentAnswer> => {
  const [project, file, old, next] = asTuple<readonly [string, string, string, string]>(args);
  const state = await net.state(project);
  const current = state.files[file];

  if (current === undefined) {
    return { error: `${file} does not exist. Pass its full text to write to add it.` };
  }

  try {
    await net.editText(project, { file, key, next, old });

    return { value: { file } };
  } catch (error) {
    if (error instanceof Error && error.message.includes("not in")) {
      return {
        error: `that text is not in ${file}. The closest current text:\n${closestText(current, old)}`,
      };
    }

    if (error instanceof LiveError) {
      return { error: error.message };
    }

    throw error;
  }
};

const runUpdate = async (
  net: AgentNet,
  args: readonly unknown[],
  key: string,
): Promise<AgentAnswer> => {
  const [project, ops] = asTuple<readonly [string, readonly CanvasOp[]]>(args);

  if (ops.length === 0) {
    return { error: "ops is required: at least one add, move, resize, rename or remove" };
  }

  if (ops.length > MAX_CANVAS_OPS) {
    return { error: `at most ${MAX_CANVAS_OPS} canvas ops per call` };
  }

  try {
    const adopted = await net.editCanvas(project, { key, ops });

    return { value: { artboards: adopted.artboards } };
  } catch (error) {
    // A refused batch (a ghost artboard, a file that stops parsing)
    // answers 200; anything unexpected rides up to 503.
    if (error instanceof LiveError) {
      return { error: error.message };
    }

    throw error;
  }
};

const runScreenshot = async (net: AgentNet, args: readonly unknown[]): Promise<AgentAnswer> => {
  const [project] = asTuple<readonly [string]>(args);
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

/**
 * A tuple decoder naming JSON values: the schema proves the shape, the
 * wrapper names the return the table's `decode` slot expects.
 */
const decoding =
  <S extends Schema.ConstraintDecoder<unknown>>(schema: S) =>
  (args: JsonValue): S["Type"] =>
    Schema.decodeUnknownSync(schema)(args);

/** Every call the endpoint answers: nine names, one table. */
const operations = {
  canvas: {
    decode: decoding(ProjectArgs),
    projectIndex: 0,
    run: runCanvas,
    signature: "studio.canvas takes (project)",
  },
  createProject: {
    decode: decoding(NameArgs),
    projectIndex: null,
    run: runCreateProject,
    signature: "studio.createProject takes (name)",
  },
  edit: {
    decode: decoding(EditArgs),
    projectIndex: 0,
    run: runEdit,
    signature: "studio.edit takes (project, file, old, new)",
  },
  files: {
    decode: decoding(ProjectArgs),
    projectIndex: 0,
    run: runFiles,
    signature: "studio.files takes (project)",
  },
  projects: {
    decode: (args) => {
      const list = Schema.decodeUnknownSync(Schema.Array(Schema.Unknown))(args);

      if (list.length !== 0) {
        throw new Error("Expected no arguments");
      }

      return list;
    },
    projectIndex: null,
    run: (net: AgentNet) => runProjects(net),
    signature: "studio.projects takes ()",
  },
  read: {
    decode: decoding(ReadArgs),
    projectIndex: 0,
    run: runRead,
    signature: "studio.read takes (project, file)",
  },
  screenshot: {
    decode: decoding(ProjectArgs),
    projectIndex: 0,
    run: runScreenshot,
    signature: "studio.screenshot takes (project)",
  },
  update: {
    decode: decoding(UpdateArgs),
    projectIndex: 0,
    run: runUpdate,
    signature: "studio.update takes (project, ops)",
  },
  write: {
    decode: decoding(WriteArgs),
    projectIndex: 0,
    run: runWrite,
    signature: "studio.write takes (project, file, text)",
  },
} satisfies Record<string, AgentOperation>;

/** True when the program named a call the endpoint answers. */
const isOperationName = (name: string): name is keyof typeof operations =>
  Object.hasOwn(operations, name);

/**
 * Run one agent call for an already proved caller. A program mistake —
 * a missing argument, a wrong type, an unknown op — answers 200 with
 * the signature and the reason, so Outer can hand it back to the
 * program; only a broken envelope or an unknown name throws, which the
 * route answers as a 400. Anything unexpected (D1 down, the room gone)
 * propagates, which the route answers as a 503 with the same key safe
 * to retry.
 */
export const handleAgent = async (
  net: AgentNet,
  name: string,
  args: JsonValue,
  key: string,
): Promise<AgentAnswer> => {
  if (!isOperationName(name)) {
    throw new Error("malformed");
  }

  const operation = operations[name];

  let decoded: readonly unknown[];

  try {
    decoded = operation.decode(args);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);

    return { error: `${operation.signature}: ${shortReason(message)}` };
  }

  try {
    return await operation.run(net, decoded, key);
  } catch (error) {
    // The project resolves here, in the one place: the first argument
    // names it, except the two calls that name none. The room and the
    // route's guard both refuse a foreign id with this message.
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      const index = operation.projectIndex;

      return unknownProject(index === null ? "none" : String(decoded[index]));
    }

    throw error;
  }
};
