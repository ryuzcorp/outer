import { Schema } from "effect";

/**
 * The live wire protocol: standard Yjs sync (state vectors and updates)
 * over the existing WebSocket, plus presence and screenshots. Every value
 * is a JSON string except binary updates and vectors, which travel as
 * base64. Nothing here names a revision, a change id or a pending list:
 * updates are idempotent and commutative, so the network may lose,
 * duplicate or reorder them freely.
 */

/** Short text the wire accepts: ids, file paths, carets. */
export const cappedText = (length: number) => Schema.String.check(Schema.isMaxLength(length));

const ElementRef = Schema.Struct({
  file: cappedText(256),
  offset: Schema.Number,
  /** The caret as a relative position: stays put while others edit. */
  rel: Schema.optional(cappedText(512)),
});

const Selection = Schema.Union([
  Schema.Null,
  Schema.Struct({
    artboard: cappedText(128),
    element: Schema.optional(ElementRef),
  }),
]);

/** Announce a state vector: the other side answers what is missing. */
const SyncVector = Schema.Struct({
  sv: Schema.String,
  type: Schema.Literal("sync.sv"),
});

/** An edit from a tab. It cannot name an origin: only the room can. */
const ClientUpdate = Schema.Struct({
  /** An undo or redo: it puts earlier text back. */
  restores: Schema.optional(Schema.Boolean),
  /** The state vector the author had seen, so the room can tell what was concurrent. */
  since: Schema.optional(Schema.String),
  type: Schema.Literal("sync.update"),
  update: Schema.String,
});

/** An adopted update; the room marks the ones an agent made. */
const SyncUpdate = Schema.Struct({
  origin: Schema.optional(Schema.String),
  type: Schema.Literal("sync.update"),
  update: Schema.String,
  /** The server's version after adopting it; informational only. */
  version: Schema.optional(Schema.Number),
});

/**
 * Where a tab looks. The author is never claimed: the server stamps it
 * from the connection, so nobody can wear another caret.
 */
const ClientPresence = Schema.Struct({
  selection: Selection,
  shots: Schema.optional(Schema.Boolean),
  type: Schema.Literal("presence.set"),
});

/**
 * Base64 characters in one screenshot: a socket message holds a megabyte,
 * so the tab makes its picture smaller until it is under this.
 */
export const MAX_SHOT_CHARS = 950_000;

/** Artboard ids one screenshot names as not shown at most. */
export const MAX_SHOT_MISSING = 100;

const ClientShot = Schema.Struct({
  id: cappedText(128),
  missing: Schema.optional(
    Schema.Array(cappedText(128)).check(Schema.isMaxLength(MAX_SHOT_MISSING)),
  ),
  png: Schema.optional(Schema.String),
  type: Schema.Literal("shot.result"),
});

const ClientMessageSchema = Schema.Union([SyncVector, ClientUpdate, ClientPresence, ClientShot]);

const Presence = Schema.Struct({
  at: Schema.Number,
  author: Schema.String,
  selection: Selection,
  shots: Schema.Boolean,
});

const PresenceEntry = Schema.Struct({
  connection: Schema.String,
  presence: Presence,
});

const ServerPresence = Schema.Struct({
  presence: Schema.Array(PresenceEntry),
  type: Schema.Literal("presence.list"),
});

/**
 * The room's answer to one socket's join: which presence entry is its
 * own. Tabs filter by this connection id, never by name, so two people
 * wearing the same name still only ever see each other.
 */
const ServerWelcome = Schema.Struct({
  connection: cappedText(128),
  type: Schema.Literal("welcome"),
});

const ServerShot = Schema.Struct({
  id: Schema.String,
  type: Schema.Literal("shot.request"),
});

/** Why the socket is about to close; the client reconnects and resyncs. */
const ServerError = Schema.Struct({
  /** The author's change was applied and taken back: nothing of it is pending. */
  left: Schema.optional(Schema.Boolean),
  reason: Schema.String,
  type: Schema.Literal("error"),
});

const ServerMessageSchema = Schema.Union([
  SyncVector,
  SyncUpdate,
  ServerPresence,
  ServerShot,
  ServerError,
  ServerWelcome,
]);

export type ClientMessage = Schema.Schema.Type<typeof ClientMessageSchema>;

export type ServerMessage = Schema.Schema.Type<typeof ServerMessageSchema>;

/** A presence selection on the wire: the caret may ride as a relative position. */
export type PresenceSelection = Schema.Schema.Type<typeof Selection>;

/** What the browser may send, validated by the room and the harness. */
export const clientMessage = Schema.toStandardSchemaV1(ClientMessageSchema);

/** What the server sends, validated by the client before it touches the canvas. */
export const serverMessage = Schema.toStandardSchemaV1(ServerMessageSchema);

const decodeClient = Schema.decodeUnknownSync(ClientMessageSchema);
const decodeServer = Schema.decodeUnknownSync(ServerMessageSchema);

/** Parse and validate an incoming client message, with a readable reason. */
export const parseClient = (
  raw: Schema.Codec.Encoded<typeof ClientMessageSchema>,
): ClientMessage => {
  try {
    return decodeClient(raw);
  } catch {
    throw new Error("invalid live message");
  }
};

/** Parse and validate an incoming server message, with a readable reason. */
export const parseServer = (
  raw: Schema.Codec.Encoded<typeof ServerMessageSchema>,
): ServerMessage => {
  try {
    return decodeServer(raw);
  } catch {
    throw new Error("invalid live event from the server");
  }
};
