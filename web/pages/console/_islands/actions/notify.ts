// Console action for the notification-email preference (feature F3): the
// signed-in user toggles their own subscription — an owner flips
// `app.notify_owner`, a collaborator flips their own
// `app_collaborator.notify` row. The Settings card calls `run`; the later
// ⌘K and WebMCP layer imports every `actions/*.ts` registry.
import { request } from "./http.ts";
import type { ActionContext, ConsoleAction } from "./settings.ts";

export interface SetNotifyPreferenceInput {
  slug: string;
  on: boolean;
}

export interface SetNotifyPreferenceOutput {
  notify: boolean;
  /** True when the account-level "Messages from your apps" switch holds this toggle off. */
  account_muted: boolean;
}

const setNotifyPreference: ConsoleAction<SetNotifyPreferenceInput, SetNotifyPreferenceOutput> = {
  name: "set_notify_preference",
  title: "Set notification emails",
  description:
    "Turn your own notification emails for an app on or off. Owners flip the owner subscription, collaborators flip their own. Returns the effective {notify} plus {account_muted}, which is true while the Account-level app-messages switch holds it off.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
      on: { type: "boolean" },
    },
    required: ["slug", "on"],
  },
  readOnly: false,
  consequential: false,
  untrusted: false,
  run(input, _ctx?: ActionContext, signal?: AbortSignal): Promise<SetNotifyPreferenceOutput> {
    return request<SetNotifyPreferenceOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/notify`,
      { on: input.on },
      signal,
    );
  },
};

export interface RotateNotifyTokenInput {
  slug: string;
}

export interface RotateNotifyTokenOutput {
  gen: number;
}

const rotateNotifyToken: ConsoleAction<RotateNotifyTokenInput, RotateNotifyTokenOutput> = {
  name: "rotate_notify_token",
  title: "Rotate notify token",
  description:
    "Invalidate every issued notify token for an app at once. Owner only. The app must redeploy to pick up the new token. Returns {gen}.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
    },
    required: ["slug"],
  },
  readOnly: false,
  consequential: true,
  untrusted: false,
  run(input, _ctx?: ActionContext, signal?: AbortSignal): Promise<RotateNotifyTokenOutput> {
    return request<RotateNotifyTokenOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/notify/rotate`,
      {},
      signal,
    );
  },
};

export const actions: ConsoleAction<unknown, unknown>[] = [
  setNotifyPreference as ConsoleAction<unknown, unknown>,
  rotateNotifyToken as ConsoleAction<unknown, unknown>,
];

export const notifyActions = { setNotifyPreference, rotateNotifyToken };
