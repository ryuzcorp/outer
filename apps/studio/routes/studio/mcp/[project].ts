import type { CanvasOp, JsonValue } from "areia/live";
import { decodeJsonValue } from "areia/live";
import { defineHandler } from "void";
import { getRoom } from "void/ws/server";

import { BodyError, readJsonBody } from "../../../server/live/body.ts";
import { MAX_MCP_BODY_BYTES, SHOT_TIMEOUT_MS } from "../../../server/live/limits.ts";
import { handleMcp } from "../../../server/live/mcp.ts";
import type { McpNet, McpState } from "../../../server/live/mcp.ts";

/**
 * The Studio MCP endpoint (streamable HTTP, JSON responses): five tools over
 * one project, authenticated by its bearer token. Reads and writes go through
 * the live room's actions, so agents and people share one document.
 */

const roomOf = (project: string) => getRoom("/studio/live/[project]", { params: { project } });

const netFor = (project: string): McpNet => {
  const room = roomOf(project);

  const state = async (): Promise<McpState> => {
    const { canvas, files, presence, version } = await room.actions.state(project);

    return {
      canvas,
      files,
      presence: presence.map((item) => ({
        connection: item.connection,
        presence: {
          at: item.presence.at,
          author: item.presence.author,
          selection: item.presence.selection,
          shots: item.presence.shots,
        },
      })),
      version,
    };
  };

  return {
    sendTo: (_name, connection, message: { type: "shot.request"; id: string }) => {
      void room.actions.sendTo(connection, message);
    },
    shot: async () => {
      const { png, provider } = await room.actions.requestShot(project, SHOT_TIMEOUT_MS);

      return { png, provider };
    },
    createFile: (
      _name,
      call: { key: string; file: string; text: string },
    ): Promise<{ version: number; text: string }> => room.actions.agentCreate(project, call),
    editCanvas: (
      _name,
      call: { key: string; ops: readonly CanvasOp[] },
    ): Promise<{ version: number; text: string }> => room.actions.agentCanvas(project, call),
    editText: (
      _name,
      call: { key: string; file: string; old: string; next: string },
    ): Promise<{ version: number; text: string }> => room.actions.agentText(project, call),
    state: () => state(),
    token: () => room.actions.token(),
  };
};

export const POST = defineHandler(async (context) => {
  const project = context.req.param("project") ?? "";
  const net = netFor(project);

  let body: JsonValue;

  try {
    body = decodeJsonValue(await readJsonBody(context.req.raw, MAX_MCP_BODY_BYTES));
  } catch (error) {
    const status = error instanceof BodyError ? error.status : 400;

    return Response.json(
      {
        error: status === 413 ? "the body is too large" : "the body must be JSON",
      },
      { status },
    );
  }

  const { json, status } = await handleMcp(
    net,
    project,
    context.req.header("authorization") ?? null,
    body,
  );

  return Response.json(json, { status });
});

export const GET = defineHandler(() =>
  Response.json({ error: "MCP takes POST here" }, { status: 405 }),
);
