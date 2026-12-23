// Shared fetch for the console islands: same-origin JSON, and a missing or
// expired web session sends the human through the Rust sign-in flow.
// Failures throw ApiError carrying the parsed `{error, message,
// user_message}` body, so views can show the server's human message.
import { signInHref } from "./sign-in.ts";

export class ApiError extends Error {
  status: number;
  body: unknown;
  constructor(status: number, body: unknown) {
    // Older endpoints answer `{error, message}` with no `user_message`;
    // prefer the server's sentence either way over the bare status text.
    let message = `request failed: ${status}`;
    if (body !== null && typeof body === "object") {
      const human =
        (body as Record<string, unknown>).user_message ?? (body as Record<string, unknown>).message;
      if (typeof human === "string" && human.length > 0) {
        message = human;
      }
    }
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.body = body;
  }
}

async function fail(res: Response): Promise<never> {
  let body: unknown = null;
  try {
    body = await res.json();
  } catch {
    body = null;
  }
  throw new ApiError(res.status, body);
}

export async function api<T>(path: string): Promise<T> {
  const res = await fetch(path, { headers: { accept: "application/json" } });
  if (res.status === 401) {
    globalThis.location.assign(signInHref());
    throw new Error("signed out");
  }
  if (!res.ok) {
    await fail(res);
  }
  return (await res.json()) as T;
}

export async function apiPost<T>(path: string, body: unknown): Promise<T> {
  const res = await fetch(path, {
    method: "POST",
    headers: { accept: "application/json", "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  if (res.status === 401) {
    globalThis.location.assign(signInHref());
    throw new Error("signed out");
  }
  if (!res.ok) {
    await fail(res);
  }
  return (await res.json()) as T;
}

export interface LastDeploy {
  sha: string;
  status: string;
  at?: number;
  duration_ms?: number;
}

export interface ConsoleApp {
  slug: string;
  url: string;
  role: string;
  /** True when this detail was served through the admin override. */
  admin?: boolean;
  visibility: string;
  /** Visitor gate: open, pin or password. Never the hash. */
  access: string;
  /** Adults-only flag (18+): confirmed visitors only. */
  adults_only: boolean;
  /** Browser error capture (F2): the page beacon reports crashes. Owner-only opt-out. */
  browser_telemetry: boolean;
  /** Pro keep-warm flag; stored for every plan, ignored on Free. */
  always_on: boolean;
  /** Your own notification-email subscription for this app. */
  notify: boolean;
  /**
   * True when the account-level "Messages from your apps" switch holds this
   * app's toggle off: the switch shows off and disabled, with a hint linking
   * to Account.
   */
  notify_account_muted?: boolean;
  status: string;
  last_request_at: number | null;
  /** Inactivity deadline (spec §7.8), absent on Pro. */
  deletes_at?: number | null;
  last_deploy?: LastDeploy;
}

export interface ConsoleDeploy {
  deploy_id: string;
  sha: string;
  status: string;
  /** Attempt start, when Noite serves it (beta.28+); null on older pins. */
  created_at: number | null;
  duration_ms?: number;
  message?: string;
}

export interface PreviewInfo {
  url: string;
  sha: string;
  status: string;
  updated_at: number;
}

export interface AppDetail extends ConsoleApp {
  deploys: ConsoleDeploy[];
  preview?: PreviewInfo | null;
}

export interface LogLine {
  seq: number;
  /** Unix milliseconds (the console API converts the stored seconds). */
  ts: number;
  stream: string;
  line: string;
  fingerprint?: string;
  /** The line with its Worker bundle tail mapped to the original position, when a deploy map resolves it. */
  mapped?: string;
}

/**
 * The live version: the newest successful deploy (the list is newest
 * first), or null when nothing succeeded yet. Shared by DeploysView and
 * the Export card so both agree on what "live" downloads or rolls back to.
 */
export function liveDeploySha(deploys: ConsoleDeploy[]): string | null {
  return deploys.find((d) => d.status === "success")?.sha ?? null;
}

/**
 * Merge a quiet actions poll into the panel the user may have paged
 * deeper into: fresh rows prepend (deduped by id) while appended older
 * rows stay, and the older cursor wins whenever kept rows exist — so the
 * 10 s poll never resets the list mid-scroll. Pure (tested in
 * `api.test.ts`).
 */
export function mergeActionsPoll(
  existing: { actions: ActionEntry[]; next: string | null },
  fresh: ActionsPage,
): { actions: ActionEntry[]; next: string | null } {
  const seen = new Set(fresh.actions.map((a) => a.id));
  const kept = existing.actions.filter((a) => !seen.has(a.id));
  return {
    actions: [...fresh.actions, ...kept],
    next: kept.length > 0 ? existing.next : fresh.next,
  };
}

export interface LogFilter {
  q?: string;
  stream?: string;
  level?: string;
  from?: number;
  to?: number;
}

export interface LogsPage {
  lines: LogLine[];
  next_since: number | null;
}

export interface ErrorIssue {
  fingerprint: string;
  message: string;
  frame: string | null;
  /** The frame mapped to the original position, when a deploy map resolves it. */
  mapped_frame?: string | null;
  count: number;
  first_seen: number;
  last_seen: number;
  status: string;
  /** Capture side: server (fleet log stream) or browser (page beacon). */
  source: string;
  resolved_at: number | null;
  regressed: boolean;
}

export interface ErrorCounts {
  open: number;
  resolved: number;
  ignored: number;
}

export interface ErrorsSummary {
  issues: ErrorIssue[];
  counts: ErrorCounts;
  s5xx_last_hour: number;
}

export interface SparkBucket {
  start: number;
  count: number;
}

export interface IssueDetail {
  issue: ErrorIssue;
  sparkline: SparkBucket[];
  recent: LogLine[];
}

export interface MetricsBucket {
  hour: number;
  requests: number;
  s4xx: number;
  s5xx: number;
}

export interface TrafficEntry {
  key: string;
  pageviews: number;
  visitors: number;
}

export interface TrafficTop {
  page: TrafficEntry[];
  referrer: TrafficEntry[];
  utm_source: TrafficEntry[];
  country: TrafficEntry[];
  device: TrafficEntry[];
  browser: TrafficEntry[];
}

export interface TrafficSummary {
  pageviews: number;
  visitors: number;
  top: TrafficTop;
}

export interface PathStat {
  path: string;
  requests: number;
  s5xx: number;
}

export interface MetricsSummary {
  requests: number;
  visitors: number;
  s4xx: number;
  s5xx: number;
  p50_ms: number;
  p95_ms: number;
  buckets: MetricsBucket[];
  top_paths: PathStat[];
  traffic: TrafficSummary;
}

export interface ActionEntry {
  id: string;
  at: number;
  tool: string;
  summary: string;
  outcome: string;
  error_code: string | null;
  duration_ms: number;
  by: string;
}

export interface ActionsPage {
  actions: ActionEntry[];
  next: string | null;
}

export interface SecretEntry {
  name: string;
  updated_at: number;
}

export interface SecretsSummary {
  secrets: SecretEntry[];
}

export interface DomainTxtRecord {
  name: string;
  value: string;
}

export interface DomainEntry {
  hostname: string;
  status: "pending" | "active" | "failed" | string;
  ssl_status: string;
  reason: string | null;
  cname_target: string;
  txt_records: DomainTxtRecord[];
}

export interface DomainsSummary {
  plan: string;
  role: string;
  domains: DomainEntry[];
}

export interface DomainResult {
  domain: DomainEntry | null;
}

export interface CollaboratorEntry {
  email: string;
  status: "joined" | "pending";
  added_at: number;
}

export interface CollaboratorsSummary {
  app: string;
  role: string;
  owner_plan: string;
  collaborators: CollaboratorEntry[];
}

export interface ConnectionEntry {
  id: string;
  client_id: string;
  client_name: string | null;
  host: string | null;
  scope: string;
  created_at: number;
  last_used_at: number | null;
}

export interface ConnectionsSummary {
  console_session: string;
  connections: ConnectionEntry[];
}

export interface ApiKeyEntry {
  id: string;
  name: string | null;
  prefix: string;
  created_at: number;
  last_used_at: number | null;
  client: string | null;
}

export interface ApiKeysSummary {
  console_session: string;
  keys: ApiKeyEntry[];
}

export interface CreatedKey {
  id: string;
  name: string | null;
  prefix: string;
  api_key: string;
}

export interface RollbackUsage {
  slug: string;
  used_today: number;
  limit: number;
}

export interface AccountUsage {
  apps_owned: number;
  apps_limit: number;
  code_changes_today: number;
  code_changes_limit: number;
  build_ms_today: number;
  build_minutes_limit: number;
  rollbacks: RollbackUsage[];
  rollback_limit: number;
  requests_month: number;
  requests_limit: number;
  storage_peak_bytes: number;
  egress_bytes_month: number;
}

export interface AlertPrefs {
  deploy_failed: boolean;
  error_spike: boolean;
  quota: boolean;
  inactivity: boolean;
  billing: boolean;
  collaboration: boolean;
  ops: boolean;
  moderation: boolean;
  app_messages: boolean;
}

export interface AccountSummary {
  email: string;
  plan: string;
  plan_status: string | null;
  grace_until: number | null;
  has_customer: boolean;
  billing_enabled: boolean;
  /** Stripe sandbox keys: Checkout takes test cards, nothing is charged. */
  billing_test_mode: boolean;
  /** Live Stripe coupon state: the $4 launch price applies while true. */
  launch_discount_active: boolean;
  member_since: number;
  usage: AccountUsage;
  alerts: AlertPrefs;
  is_admin: boolean;
  resets_at: string;
}

export function shortSha(sha: string): string {
  return sha.slice(0, 7);
}

export function when(ms: number | null | undefined): string {
  if (ms == null) {
    return "never";
  }
  return new Date(ms).toLocaleString();
}
