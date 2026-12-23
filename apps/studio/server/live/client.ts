/**
 * Server-side re-export: the live client and protocol live in `areia/live`
 * so the editor can import them without touching server code.
 */
export { StudioClient, snapshotOf } from "areia/live";

export type { ClientEvents, ClientOptions, ClientStatus, PresenceView } from "areia/live";

export { clientMessage, parseClient, parseServer, serverMessage } from "areia/live";

export type { ClientMessage, PresenceSelection, ServerMessage } from "areia/live";
