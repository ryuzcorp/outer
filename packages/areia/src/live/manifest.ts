import { Schema } from "effect";

import { LiveError } from "./error.ts";
import {
  MAX_ARTBOARDS,
  MAX_CONNECTIONS,
  MAX_COORD,
  checkId,
  checkName,
  checkPagePath,
  checkProjectPath,
} from "./paths.ts";
import type { Artboard, ArtboardConnection, Manifest } from "./types.ts";

export type JsonValue =
  | string
  | number
  | boolean
  | null
  | readonly JsonValue[]
  | { readonly [key: string]: JsonValue };

export const JsonValueSchema: Schema.Codec<JsonValue> = Schema.suspend(
  (): Schema.Codec<JsonValue> =>
    Schema.Union([
      Schema.String,
      Schema.Number,
      Schema.Boolean,
      Schema.Null,
      Schema.Array(JsonValueSchema),
      Schema.Record(Schema.String, JsonValueSchema),
    ]),
);

export const decodeJsonValue = Schema.decodeUnknownSync(JsonValueSchema);

const FieldsSchema = Schema.Record(Schema.String, JsonValueSchema);

type Fields = Schema.Schema.Type<typeof FieldsSchema>;

const decodeFields = Schema.decodeUnknownSync(FieldsSchema);
const decodeString = Schema.decodeUnknownSync(Schema.String);
const decodeNumber = Schema.decodeUnknownSync(Schema.Number);
const decodeArray = Schema.decodeUnknownSync(Schema.Array(JsonValueSchema));

/** Narrow an unknown JSON value to its fields; anything else is a failure. */
const fieldsOf = (value: JsonValue | undefined, where: string): Fields => {
  try {
    return decodeFields(value);
  } catch {
    throw invalid(where, "must be an object");
  }
};

/** The error text for a bad manifest, thrown inline so narrowing holds. */
const invalid = (where: string, what: string): LiveError =>
  new LiveError("LIVE_MANIFEST", `studio.json${where} ${what}`);

const readRequiredString = (entry: Fields, where: string, key: string): string => {
  const text = readOptionalString(entry, where, key);

  if (text === undefined) {
    throw invalid(where, `needs ${key} as a non-empty string`);
  }

  return text;
};

const readOptionalString = (entry: Fields, where: string, key: string): string | undefined => {
  const value: JsonValue | undefined = entry[key];

  if (value === undefined || value === null) {
    return undefined;
  }

  try {
    const text = decodeString(value);

    if (text === "") {
      throw invalid(where, `needs ${key} as a non-empty string`);
    }

    return text;
  } catch (error) {
    if (error instanceof LiveError) {
      throw error;
    }

    throw invalid(where, `needs ${key} as a non-empty string`);
  }
};

const readNumber = (entry: Fields, where: string, key: string): number => {
  const value: JsonValue | undefined = entry[key];

  try {
    const count = decodeNumber(value);

    if (!Number.isFinite(count)) {
      throw invalid(where, `needs ${key} as a number`);
    }

    return count;
  } catch (error) {
    if (error instanceof LiveError) {
      throw error;
    }

    throw invalid(where, `needs ${key} as a number`);
  }
};

const readOptionalPath = (entry: Fields, where: string): string | undefined => {
  const path = readOptionalString(entry, where, "path");

  if (path !== undefined) {
    const problem = checkPagePath(path);

    if (problem !== null) {
      throw invalid(where, problem);
    }
  }

  return path;
};

const readOptionalDuration = (entry: Fields, where: string): number | undefined => {
  const value: JsonValue | undefined = entry["duration"];

  if (value === undefined || value === null) {
    return undefined;
  }

  try {
    const duration = decodeNumber(value);

    if (!Number.isFinite(duration) || duration <= 0) {
      throw invalid(where, "needs duration as a positive number of milliseconds");
    }

    return duration;
  } catch (error) {
    if (error instanceof LiveError) {
      throw error;
    }

    throw invalid(where, "needs duration as a positive number of milliseconds");
  }
};

const readArtboard = (entry: JsonValue, index: number): Artboard => {
  const where = `: artboards[${index}]`;
  const fields = fieldsOf(entry, where);

  const id = readRequiredString(fields, where, "id");
  const name = readRequiredString(fields, where, "name");
  const file = readRequiredString(fields, where, "file");
  const x = readNumber(fields, where, "x");
  const y = readNumber(fields, where, "y");
  const width = readNumber(fields, where, "width");
  const height = readNumber(fields, where, "height");

  const idProblem = checkId(id);

  if (idProblem !== null) {
    throw invalid(where, idProblem);
  }

  const nameProblem = checkName(name);

  if (nameProblem !== null) {
    throw invalid(where, nameProblem);
  }

  const fileProblem = checkProjectPath(file);

  if (fileProblem !== null) {
    throw invalid(where, fileProblem);
  }

  for (const [key, value] of [
    ["x", x],
    ["y", y],
    ["width", width],
    ["height", height],
  ] as const) {
    if (Math.abs(value) > MAX_COORD) {
      throw invalid(where, `needs ${key} within ±${MAX_COORD}`);
    }
  }

  if (width <= 0 || height <= 0) {
    throw invalid(where, "needs width and height above zero");
  }

  const path = readOptionalPath(fields, where);
  const duration = readOptionalDuration(fields, where);

  if (path === undefined && duration === undefined) {
    return { file, height, id, name, width, x, y };
  }

  return {
    duration,
    file,
    height,
    id,
    name,
    path,
    width,
    x,
    y,
  };
};

const readConnection = (
  entry: JsonValue,
  index: number,
  artboards: ReadonlyMap<string, Artboard>,
): ArtboardConnection => {
  const where = `: connections[${index}]`;
  const fields = fieldsOf(entry, where);

  const id = readRequiredString(fields, where, "id");
  const from = readRequiredString(fields, where, "from");
  const to = readRequiredString(fields, where, "to");
  const transition = readRequiredString(fields, where, "transition");

  for (const value of [id, from, to]) {
    const problem = checkId(value);

    if (problem !== null) {
      throw invalid(where, problem);
    }
  }

  const transitionProblem = checkName(transition);

  if (transitionProblem !== null) {
    throw invalid(where, transitionProblem);
  }

  if (!artboards.has(from)) {
    throw invalid(where, `points from unknown artboard ${from}`);
  }

  if (!artboards.has(to)) {
    throw invalid(where, `points to unknown artboard ${to}`);
  }

  return { from, id, to, transition };
};

const readList = (value: JsonValue | undefined, name: string): JsonValue[] => {
  if (value === undefined) {
    return [];
  }

  try {
    return [...decodeArray(value)];
  } catch {
    throw invalid("", `needs ${name} as a list`);
  }
};

/**
 * Parse `studio.json` text into a Manifest. Every failure names the exact
 * entry and field, so an agent or a person can fix it at once.
 */
export const parseManifest = (text: string): Manifest => {
  let json: JsonValue;

  try {
    json = JSON.parse(text);
  } catch {
    throw new LiveError("LIVE_MANIFEST", "studio.json is not valid JSON");
  }

  const root = fieldsOf(json, "");

  const rawArtboards = readList(root["artboards"], "artboards");
  const rawConnections = readList(root["connections"], "connections");

  if (rawArtboards.length > MAX_ARTBOARDS) {
    throw invalid("", `holds more than ${MAX_ARTBOARDS} artboards`);
  }

  if (rawConnections.length > MAX_CONNECTIONS) {
    throw invalid("", `holds more than ${MAX_CONNECTIONS} connections`);
  }

  const artboards = rawArtboards.map((entry, index) => readArtboard(entry, index));

  const seen = new Set<string>();

  for (const artboard of artboards) {
    if (seen.has(artboard.id)) {
      throw invalid("", `repeats artboard id ${artboard.id}`);
    }

    seen.add(artboard.id);
  }

  const byId = new Map(artboards.map((artboard) => [artboard.id, artboard]));

  const connections = rawConnections.map((entry, index) => readConnection(entry, index, byId));

  const seenLinks = new Set<string>();

  for (const link of connections) {
    if (seenLinks.has(link.id)) {
      throw invalid("", `repeats connection id ${link.id}`);
    }

    seenLinks.add(link.id);
  }

  return { artboards, connections };
};

/**
 * The order fields print in. An undone removal rebuilds its artboard with the
 * keys in another order, and the file has to come out the same.
 */
const FIELDS = [
  "artboards",
  "connections",
  "id",
  "name",
  "file",
  "x",
  "y",
  "width",
  "height",
  "path",
  "duration",
  "from",
  "to",
  "transition",
];

/** Render a Manifest back to `studio.json` text. */
export const printManifest = (manifest: Manifest): string =>
  `${JSON.stringify(manifest, FIELDS, 2)}\n`;
