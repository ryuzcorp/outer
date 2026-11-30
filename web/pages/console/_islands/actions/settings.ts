// Console settings actions: visibility, keep-warm, rename, delete. The UI
// calls `run`; the later ⌘K and WebMCP layer imports every `actions/*.ts`
// registry.
import { ConsoleApiError, request } from "./http.ts";
import type { ConsoleApp } from "../api.ts";
import type { Route } from "../common.tsx";

/** Live console state the navigation actions drive: the Console island
 * builds it on mount and hands it down through the execute context, so no
 * action module keeps its own copy. */
export interface ConsoleBridge {
  getEmail: () => string;
  getRoute: () => Route;
  getApps: () => ConsoleApp[];
  navigate: (next: Partial<Route>) => void;
}

/** Explicit per-run dependencies, threaded through `executeAction` into
 * `run`. Actions that need nothing (slug comes from the caller or the
 * current-app default) ignore it. */
export interface ActionContext {
  bridge?: ConsoleBridge;
}

export interface ConsoleAction<I, O> {
  name: string;
  title: string;
  description: string;
  inputSchema: object;
  readOnly: boolean;
  consequential: boolean;
  untrusted: boolean;
  /** Admin-only actions register in ⌘K/WebMCP for admins alone. */
  adminOnly?: boolean;
  run(input: I, ctx?: ActionContext, signal?: AbortSignal): Promise<O>;
}

export interface SetVisibilityInput {
  slug: string;
  visibility: "unlisted" | "public";
}

export interface SetVisibilityOutput {
  visibility: string;
}

export interface SetAlwaysOnInput {
  slug: string;
  on: boolean;
}

export interface SetAlwaysOnOutput {
  always_on: boolean;
}

export interface SetAccessInput {
  slug: string;
  mode: "open" | "pin" | "password";
  secret?: string;
}

export interface SetAccessOutput {
  access: string;
}

export interface SetAdultsOnlyInput {
  slug: string;
  adults_only: boolean;
}

export interface SetAdultsOnlyOutput {
  adults_only: boolean;
}

export interface SetBrowserTelemetryInput {
  slug: string;
  on: boolean;
}

export interface SetBrowserTelemetryOutput {
  browser_telemetry: boolean;
}

export interface RenameAppInput {
  slug: string;
  newSlug: string;
}

export interface RenameAppOutput {
  slug: string;
  url: string;
}
export interface DeleteAppInput {
  slug: string;
  confirm: string;
}

export interface DeleteAppOutput {
  deleted: boolean;
  slug: string;
  user_message?: string;
}

const setVisibility: ConsoleAction<SetVisibilityInput, SetVisibilityOutput> = {
  name: "set_visibility",
  title: "Set app visibility",
  description:
    "Set an app unlisted (default, kept out of search engines) or public. Public is a Pro feature: Free owners are refused with payment_required. Returns {visibility}.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
      visibility: { type: "string", enum: ["unlisted", "public"] },
    },
    required: ["slug", "visibility"],
  },
  readOnly: false,
  consequential: false,
  untrusted: false,
  run(input, _ctx, signal) {
    return request<SetVisibilityOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/visibility`,
      { visibility: input.visibility },
      signal,
    );
  },
};

const setAlwaysOn: ConsoleAction<SetAlwaysOnInput, SetAlwaysOnOutput> = {
  name: "set_always_on",
  title: "Keep app warm",
  description:
    "Keep a Pro app warm: on skips the idle sleep and restarts the fleet after restarts (up to the host cap). On is a Pro feature: Free owners are refused with payment_required. Returns {always_on}.",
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
  run(input, _ctx, signal) {
    return request<SetAlwaysOnOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/always-on`,
      { on: input.on },
      signal,
    );
  },
};

const setAccess: ConsoleAction<SetAccessInput, SetAccessOutput> = {
  name: "set_access",
  title: "Set visitor access",
  description:
    "Put a visitor gate on the app: open (default, everyone walks in), pin (4-8 digits) or password (8-128 chars). PIN and password are a Pro feature: Free owners are refused with payment_required. Changing the secret signs everyone out. Returns {access}.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
      mode: { type: "string", enum: ["open", "pin", "password"] },
      secret: { type: "string" },
    },
    required: ["slug", "mode"],
  },
  readOnly: false,
  consequential: false,
  untrusted: false,
  run(input, _ctx, signal) {
    return request<SetAccessOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/access`,
      { mode: input.mode, secret: input.secret },
      signal,
    );
  },
};

const setAdultsOnly: ConsoleAction<SetAdultsOnlyInput, SetAdultsOnlyOutput> = {
  name: "set_adults_only",
  title: "Mark app adults-only",
  description:
    "Mark an app adults-only (18+) or clear it: visitors confirm they are an adult before the app serves them, after the visitor gate when one is set. Available on every plan. Returns {adults_only}.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
      adults_only: { type: "boolean" },
    },
    required: ["slug", "adults_only"],
  },
  readOnly: false,
  consequential: false,
  untrusted: false,
  run(input, _ctx, signal) {
    return request<SetAdultsOnlyOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/adults-only`,
      { adults_only: input.adults_only },
      signal,
    );
  },
};

const setBrowserTelemetry: ConsoleAction<SetBrowserTelemetryInput, SetBrowserTelemetryOutput> = {
  name: "set_browser_telemetry",
  title: "Toggle browser error capture",
  description:
    "Turn the page beacon's browser error capture on or off: on, the app reports page crashes and failed page loads as browser-source error issues; off stops the capture. Available on every plan. Returns {browser_telemetry}.",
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
  run(input, _ctx, signal) {
    return request<SetBrowserTelemetryOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/browser-telemetry`,
      { on: input.on },
      signal,
    );
  },
};

const renameApp: ConsoleAction<RenameAppInput, RenameAppOutput> = {
  name: "rename_app",
  title: "Rename app",
  description:
    "Rename an app's slug. Returns {slug, url}. The endpoint may answer 404 while the rename rollout lands; the UI handles that gracefully.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
      newSlug: { type: "string" },
    },
    required: ["slug", "newSlug"],
  },
  readOnly: false,
  consequential: true,
  untrusted: false,
  async run(input, _ctx, signal) {
    try {
      return await request<RenameAppOutput>(
        "POST",
        `/api/console/apps/${encodeURIComponent(input.slug)}/rename`,
        { slug: input.newSlug },
        signal,
      );
    } catch (err: unknown) {
      // The rename endpoint lands separately: while it 404s, say so
      // plainly instead of leaking the status line.
      if (err instanceof ConsoleApiError && err.status === 404) {
        throw new Error(
          "Rename isn't available in this build yet — ask your agent to rename it over MCP.",
        );
      }
      throw err;
    }
  },
};

const deleteApp: ConsoleAction<DeleteAppInput, DeleteAppOutput> = {
  name: "delete_app",
  title: "Delete app",
  description:
    "Delete an app forever: stops the fleet, wipes its code, data and files, and purges its cached pages. The name is free to claim again immediately. Pass confirm equal to the slug. Returns {deleted, slug}.",
  inputSchema: {
    type: "object",
    properties: {
      slug: { type: "string" },
      confirm: { type: "string" },
    },
    required: ["slug", "confirm"],
  },
  readOnly: false,
  consequential: true,
  untrusted: false,
  run(input, _ctx, signal) {
    return request<DeleteAppOutput>(
      "POST",
      `/api/console/apps/${encodeURIComponent(input.slug)}/delete`,
      { confirm: input.confirm },
      signal,
    );
  },
};

export const actions: ConsoleAction<unknown, unknown>[] = [
  setVisibility as ConsoleAction<unknown, unknown>,
  setAlwaysOn as ConsoleAction<unknown, unknown>,
  setAccess as ConsoleAction<unknown, unknown>,
  setAdultsOnly as ConsoleAction<unknown, unknown>,
  setBrowserTelemetry as ConsoleAction<unknown, unknown>,
  renameApp as ConsoleAction<unknown, unknown>,
  deleteApp as ConsoleAction<unknown, unknown>,
];

export const settingsActions = { setVisibility, setAlwaysOn, setAccess, setAdultsOnly, setBrowserTelemetry, renameApp, deleteApp };
