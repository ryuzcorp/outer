import { parseManifest } from "areia/live";
import type { Artboard, ArtboardConnection, CanvasOp, JsonValue, Selection } from "areia/live";
import { Schema } from "effect";

import { MAX_CANVAS_OPS, MAX_FILE_SIZE } from "./live/limits.ts";
import type { ShotAnswer } from "./live/project.ts";
import { cappedText } from "areia/live";
import { cleanProjectName } from "./projects.ts";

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
  /** Agent canvas ops as one transaction. */
  readonly editCanvas: (
    name: string,
    call: { key: string; ops: readonly CanvasOp[] },
  ) => Promise<{ version: number; text: string }>;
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

const decodeProject = Schema.decodeUnknownSync(ProjectArgs);
const decodeArgsList = Schema.decodeUnknownSync(Schema.Array(Schema.Unknown));
const decodeName = Schema.decodeUnknownSync(NameArgs);
const decodeRead = Schema.decodeUnknownSync(ReadArgs);
const decodeWrite = Schema.decodeUnknownSync(WriteArgs);
const decodeEdit = Schema.decodeUnknownSync(EditArgs);
const decodeUpdate = Schema.decodeUnknownSync(UpdateArgs);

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

const projects = async (net: AgentNet): Promise<AgentAnswer> => {
  const listed = await net.listProjects();

  return {
    value: listed.map((project) => ({
      id: project.id,
      name: project.name,
      updatedAt: project.updatedAt,
    })),
  };
};

const createProject = async (net: AgentNet, args: JsonValue, key: string): Promise<AgentAnswer> => {
  let name: string;

  try {
    [name] = decodeName(args);
  } catch {
    throw new Error("malformed");
  }

  const cleaned = cleanProjectName({ name });

  if (cleaned === null) {
    return { error: "a name of 1 to 80 characters is required" };
  }

  try {
    const project = await net.createProject(cleaned, key);

    return { value: { id: project.id, name: project.name } };
  } catch (error) {
    return { error: error instanceof Error ? error.message : "the project was rejected" };
  }
};

const canvas = async (net: AgentNet, args: JsonValue): Promise<AgentAnswer> => {
  let project: string;

  try {
    [project] = decodeProject(args);
  } catch {
    throw new Error("malformed");
  }

  let state: AgentState;

  try {
    state = await net.state(project);
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    throw error;
  }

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

const files = async (net: AgentNet, args: JsonValue): Promise<AgentAnswer> => {
  let project: string;

  try {
    [project] = decodeProject(args);
  } catch {
    throw new Error("malformed");
  }

  try {
    const state = await net.state(project);

    return { value: Object.keys(state.files).toSorted() };
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    throw error;
  }
};

const read = async (net: AgentNet, args: JsonValue): Promise<AgentAnswer> => {
  let project: string;
  let file: string;

  try {
    [project, file] = decodeRead(args);
  } catch {
    throw new Error("malformed");
  }

  let state: AgentState;

  try {
    state = await net.state(project);
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    throw error;
  }

  const source = state.files[file];

  if (source === undefined) {
    return { error: `unknown file ${file}` };
  }

  return { value: source };
};

const write = async (net: AgentNet, args: JsonValue, key: string): Promise<AgentAnswer> => {
  let project: string;
  let file: string;
  let text: string;

  try {
    [project, file, text] = decodeWrite(args);
  } catch {
    throw new Error("malformed");
  }

  try {
    await net.createFile(project, { file, key, text });

    return { value: { file } };
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    // Errors cross the room action boundary as plain Errors, so match the
    // message instead of the class: these strings are this module's own
    // contract with the project layer.
    if (error instanceof Error && error.message.includes("already exists")) {
      const state = await net.state(project);
      const current = state.files[file] ?? "";

      return {
        error: `${file} already exists. Edit it instead of writing it. The closest current text:\n${closestText(current, text)}`,
      };
    }

    return { error: error instanceof Error ? error.message : "the file was rejected" };
  }
};

const edit = async (net: AgentNet, args: JsonValue, key: string): Promise<AgentAnswer> => {
  let project: string;
  let file: string;
  let old: string;
  let next: string;

  try {
    [project, file, old, next] = decodeEdit(args);
  } catch {
    throw new Error("malformed");
  }

  let state: AgentState;

  try {
    state = await net.state(project);
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    throw error;
  }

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

    return { error: error instanceof Error ? error.message : "the edit was rejected" };
  }
};

const update = async (net: AgentNet, args: JsonValue, key: string): Promise<AgentAnswer> => {
  let project: string;
  let ops: readonly CanvasOp[];

  try {
    [project, ops] = decodeUpdate(args);
  } catch {
    throw new Error("malformed");
  }

  if (ops.length === 0) {
    return { error: "ops is required: at least one add, move, resize, rename or remove" };
  }

  if (ops.length > MAX_CANVAS_OPS) {
    return { error: `at most ${MAX_CANVAS_OPS} canvas ops per call` };
  }

  try {
    await net.editCanvas(project, { key, ops });
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    return { error: error instanceof Error ? error.message : "the canvas change was rejected" };
  }

  // The canvas call answers prose; the count comes from the canvas
  // itself, which a successful batch always leaves parseable.
  try {
    const state = await net.state(project);

    return { value: { artboards: parseManifest(state.canvas).artboards.length } };
  } catch (error) {
    return { error: error instanceof Error ? error.message : "the canvas is broken" };
  }
};

const screenshot = async (net: AgentNet, args: JsonValue): Promise<AgentAnswer> => {
  let project: string;

  try {
    [project] = decodeProject(args);
  } catch {
    throw new Error("malformed");
  }

  let state: AgentState;

  try {
    state = await net.state(project);
  } catch (error) {
    if (error instanceof Error && error.message.startsWith("unknown project")) {
      return unknownProject(project);
    }

    throw error;
  }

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

/** The read-only calls: nothing here writes, so no key rides along. */
const readCall = (net: AgentNet, name: string, args: JsonValue): Promise<AgentAnswer> => {
  switch (name) {
    case "projects": {
      try {
        if (decodeArgsList(args).length !== 0) {
          throw new Error("malformed");
        }
      } catch {
        throw new Error("malformed");
      }

      return projects(net);
    }

    case "canvas": {
      return canvas(net, args);
    }

    case "files": {
      return files(net, args);
    }

    case "read": {
      return read(net, args);
    }

    case "screenshot": {
      return screenshot(net, args);
    }

    default: {
      throw new Error("malformed");
    }
  }
};

/** The writing calls: the key makes every one safe to retry. */
const writeCall = (
  net: AgentNet,
  name: string,
  args: JsonValue,
  key: string,
): Promise<AgentAnswer> => {
  switch (name) {
    case "createProject": {
      return createProject(net, args, key);
    }

    case "write": {
      return write(net, args, key);
    }

    case "edit": {
      return edit(net, args, key);
    }

    case "update": {
      return update(net, args, key);
    }

    default: {
      throw new Error("malformed");
    }
  }
};

/**
 * Run one agent call for an already proved caller: every canvas call
 * names its project, anything else answers unknown. Throws on malformed
 * args, which the route answers as a 400; every domain refusal is a
 * 200 error the agent can act on.
 */
export const handleAgent = (
  net: AgentNet,
  name: string,
  args: JsonValue,
  key: string,
): Promise<AgentAnswer> => {
  switch (name) {
    case "projects":
    case "canvas":
    case "files":
    case "read":
    case "screenshot": {
      return readCall(net, name, args);
    }

    case "createProject":
    case "write":
    case "edit":
    case "update": {
      return writeCall(net, name, args, key);
    }

    default: {
      throw new Error("malformed");
    }
  }
};
