/**
 * One authorization for the upgrade and every recheck: the socket's
 * Origin must be exactly our own, its session valid and allowed, and the
 * project its owner's. Every refusal looks the same — the id, the reason
 * and the account never leak into the status — and a D1 failure is a
 * 503, never a sign-out.
 */
import { authorizeSessionHash, isProjectId } from "./accounts.ts";
import type { StudioStore } from "./accounts.ts";
import type { StudioEnv } from "./auth.ts";
import { hashId, readSessionId } from "./auth.ts";
import { studioOrigin } from "./origin.ts";

export interface RoomGrant {
  readonly accountId: string;
  readonly displayName: string;
  readonly idHash: string;
}

export type RoomRefusal =
  | { readonly status: 401 }
  | { readonly status: 404 }
  | { readonly status: 500 }
  | { readonly status: 503 };

/**
 * The one read the upgrade and the once-a-minute recheck share: the
 * session and the project from D1. Null when the session is gone,
 * expired, disallowed or the project is not its owner's; throws only
 * when D1 itself is unreachable.
 */
export const proveRoomSession = async (
  store: StudioStore,
  env: StudioEnv,
  idHash: string,
  projectId: string,
  now: number = Date.now(),
): Promise<RoomGrant | null> => {
  const authed = await authorizeSessionHash(store, env, idHash, now);

  if (authed === null) {
    return null;
  }

  const project = await store.projectById(projectId);

  if (project === null || project.accountId !== authed.accountId) {
    return null;
  }

  return { accountId: authed.accountId, displayName: authed.displayName, idHash };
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
    const id = readSessionId(origin, req);

    if (id === null) {
      return { refusal: { status: 401 } };
    }

    // Not a generated id, not an address: 404 before any room is touched,
    // so the limits room and tombstone keys are unreachable by path.
    if (!isProjectId(projectId)) {
      return { refusal: { status: 404 } };
    }

    const grant = await proveRoomSession(store, env, await hashId(id), projectId);

    if (grant === null) {
      return { refusal: { status: 401 } };
    }

    return { grant };
  } catch {
    return { refusal: { status: 503 } };
  }
};
