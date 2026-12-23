/**
 * Server-side re-export: the live wire protocol lives in `areia/live` so
 * the editor and the room share one definition.
 */
export { cappedText, clientMessage, parseClient, parseServer, serverMessage } from "areia/live";

export type { ClientMessage, PresenceSelection, ServerMessage } from "areia/live";
