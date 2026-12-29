export { LiveError } from "./error.ts";

export type { LiveErrorCode } from "./error.ts";

export { JsonValueSchema, decodeJsonValue, parseManifest, printManifest } from "./manifest.ts";

export type { JsonValue } from "./manifest.ts";

export {
  AGENT_ORIGIN,
  ARTBOARDS_KEY,
  CANVAS_MAP,
  CONNECTIONS_KEY,
  FILES_MAP,
  LOCAL_ORIGIN,
  isEmptyDoc,
  applyTextEdits,
  decodeCaret,
  decodeUpdate,
  decodeVector,
  diffToEdit,
  diffToEdits,
  docFingerprint,
  encodeCaret,
  encodeDiff,
  encodeState,
  encodeUpdate,
  exportStudioJson,
  filesOf,
  importManifest,
  readFiles,
  readManifest,
  readText,
  textOf,
} from "./doc.ts";

export { applyCanvasOps, artboardsForFiles, checkSetOp, disconnect, setArtboard } from "./doc.ts";

export type { CanvasOp, TransactionOrigin } from "./doc.ts";

export type { Artboard, ArtboardConnection, Manifest, Selection, TextEdit } from "./types.ts";

export { StudioClient, snapshotOf } from "./client.ts";

export type { ClientEvents, ClientOptions, ClientStatus, PresenceView, Shot } from "./client.ts";

export {
  MAX_SHOT_CHARS,
  MAX_SHOT_MISSING,
  cappedText,
  clientMessage,
  parseClient,
  parseServer,
  serverMessage,
} from "./protocol.ts";

export type { ClientMessage, PresenceSelection, ServerMessage } from "./protocol.ts";

export { checkArtboard, checkManifestFile } from "./validate.ts";

export { isCode, wholeValues } from "./values.ts";

export { faultsIn, parseCode, walkCode } from "./merge.ts";

export {
  MAX_ARTBOARDS,
  MAX_CONNECTIONS,
  MAX_COORD,
  MAX_ID_LENGTH,
  MAX_PATH_LENGTH,
  assertProjectPath,
  checkId,
  checkName,
  checkPagePath,
  badWindowsSegment,
  checkProjectPath,
} from "./paths.ts";

export {
  MAX_MEDIA_BYTES,
  SNIFF_BYTES,
  formatMedia,
  mediaPath,
  mediaTypeOf,
  parseMedia,
  sha256Hex,
  sniffMedia,
} from "./media.ts";

export type { MediaRef, MediaType } from "./media.ts";
