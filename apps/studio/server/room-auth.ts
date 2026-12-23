/**
 * One authorization for the upgrade and every recheck: the socket's
 * Origin must be exactly our own, its token proved again at Outer, and
 * the project its owner's. Every refusal looks the same — the token, the
 * reason and the account never leak into the status — and Outer or D1
 * trouble is a 503, never a sign-out.
 */
import { isProjectId, presenceName } from "./accounts.ts";
import type { StudioStore } from "./accounts.ts";
import type { StudioEnv } from "./auth.ts";
import { readToken } from "./auth.ts";
import { outerUrl } from "./oauth-client.ts";
import { studioOrigin } from "./origin.ts";
import { verifyStudioToken } from "./studio-token.ts";

export interface RoomGrant {
  readonly accountId: string;
  readonly displayName: string;
  readonly token: string;
}

export type RoomRefusal =
  | { readonly status: 401 }
  | { readonly status: 404 }
  | { readonly status: 500 }
  | { readonly status: 503 };

/**
 * The one read the upgrade and the once-a-minute recheck share: the
 * token proved at Outer (a good answer is remembered for a minute) and
 * the project from D1. Null when the token is gone, revoked or the
 * project is not its owner's; throws when Outer or D1 is unreachable.
 */
export const proveRoomSession = async (
  store: StudioStore,
  env: StudioEnv,
  token: string,
  projectId: string,
): Promise<RoomGrant | null> => {
  const caller = await verifyStudioToken(outerUrl(env), token);

  if (caller === null) {
    return null;
  }

  const project = await store.projectById(projectId);

  if (project === null || project.accountId !== caller.accountId) {
    return null;
  }

  return {
    accountId: caller.accountId,
    displayName: presenceName(caller.accountId, caller.displayName),
    token,
  };
};

export const authorizeRoom = async (
  store: StudioStore,
  env: StudioEnv,
  req: Request,
  projectId: string,
): Promise<{ grant: RoomGrant } | { refusal: RoomRefusal }> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    // Fail closed without logging here: the route logs once per upgrade.
    return { refusal: { status: 500 } };
  }

  // Browsers always send Origin on the upgrade; a missing or foreign one
  // is refused, so only our own pages open sockets.
  if (req.headers.get("origin") !== origin) {
    return { refusal: { status: 401 } };
  }

  try {
    const token = readToken(origin, req);

    if (token === null) {
      return { refusal: { status: 401 } };
    }

    // Not a generated id, not an address: 404 before any room is touched,
    // so the limits room and tombstone keys are unreachable by path.
    if (!isProjectId(projectId)) {
      return { refusal: { status: 404 } };
    }

    const grant = await proveRoomSession(store, env, token, projectId);

    if (grant === null) {
      return { refusal: { status: 401 } };
    }

    return { grant };
  } catch {
    // Outer or D1 trouble: 503, never a sign-out. Open sockets keep the
    // last good answer for a bounded grace (see the room's recheck).
    return { refusal: { status: 503 } };
  }
};
