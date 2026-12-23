// Canned `/api/console/*` fixture server for visual baselines.
//
// Serves a dashboard `dist/` (default `../dist`) as static files and answers
// the console JSON API with fixed demo data, so screenshots stay identical
// across runs without production access or a real store. Read-only by
// design: every write (POST/PUT/DELETE) answers `{ok: true}` without
// changing anything.
//
// Modes (env):
//   CANNED_EMPTY=1      `/api/console/apps` answers `[]` (empty account).
//   CANNED_SIGNEDOUT=1  every `/api/*` answers 401 (signed-out flow).
//   CANNED_FAIL=1       app data endpoints answer 500 (failed states).
//
// Usage: `bun apps/dashboard/test/canned-server.ts [port] [distDir]`
// (`dev:dashboard` from the repo root builds the console and serves it
// with this fixture's sample data on 127.0.0.1:4422.)
const port = Number(process.argv[2] ?? 4422);
const dist = process.argv[3] ?? new URL("../dist/client", import.meta.url).pathname;
const EMPTY = process.env.CANNED_EMPTY === "1";
const SIGNEDOUT = process.env.CANNED_SIGNEDOUT === "1";
const FAIL = process.env.CANNED_FAIL === "1";
// A fixed clock for pixel comparisons: every server in a run shares one
// CANNED_NOW, so relative times and chart axes match across builds.
const now = Number(process.env.CANNED_NOW ?? Date.now());
const H = 3_600_000;
const appSlug = "demo";
const SHA = "9f3c2ab1d4e5f60718293a4b5c6d7e8f90a1b2c3";

const demoApp = {
  slug: appSlug,
  url: `https://${appSlug}.outer.now`,
  role: "owner",
  visibility: "public",
  access: "open",
  adults_only: false,
  browser_telemetry: false,
  always_on: false,
  notify: true,
  status: "live",
  last_request_at: now - 60_000,
  last_deploy: { sha: SHA, status: "success", at: now - 26 * H, duration_ms: 41_000 },
};

const deploys = [0, 1, 2, 3, 4].map((i) => ({
  deploy_id: `dpl_${1000 - i}`,
  sha: SHA.slice(0, 40 - i) + String(i).repeat(i).slice(0, i),
  status: i === 2 ? "failed" : "success",
  created_at: now - (26 + i * 49) * H,
  duration_ms: 38_000 + i * 1_700,
  message:
    i === 0 ? "Add search to the docs" : i === 2 ? "Type error in billing" : `Deploy ${5 - i}`,
}));

const metrics = (hours: number) => {
  const buckets = Array.from({ length: Math.min(hours, 72) }, (_, i) => ({
    hour: now - (Math.min(hours, 72) - i) * H,
    requests: 120 + ((i * 37) % 300),
    s4xx: (i * 7) % 12,
    s5xx: i % 11 === 0 ? 3 : 0,
  }));
  return {
    requests: 18_204,
    visitors: 3_912,
    s4xx: 214,
    s5xx: 9,
    p50_ms: 41,
    p95_ms: 388,
    buckets,
    top_paths: [
      { path: "/", requests: 8211, s5xx: 2 },
      { path: "/docs", requests: 3102, s5xx: 0 },
      { path: "/pricing", requests: 1290, s5xx: 1 },
    ],
    traffic: {
      pageviews: 18_204,
      visitors: 3_912,
      top: {
        page: [{ key: "/", pageviews: 8211, visitors: 1902 }],
        referrer: [{ key: "direct", pageviews: 9000, visitors: 2100 }],
        utm_source: [{ key: "newsletter", pageviews: 1200, visitors: 400 }],
        country: [{ key: "US", pageviews: 9100, visitors: 2000 }],
        device: [{ key: "desktop", pageviews: 14000, visitors: 2900 }],
        browser: [{ key: "Chrome", pageviews: 11000, visitors: 2400 }],
      },
    },
  };
};

const actionsPage = {
  actions: [
    {
      id: "a8",
      at: now - 2 * H,
      tool: "deploy",
      summary: "Deployed 9f3c2ab: Add search to the docs",
      outcome: "success",
      error_code: null,
      duration_ms: 41_000,
      by: "agent",
    },
    {
      id: "a7",
      at: now - 5 * H,
      tool: "edit_file",
      summary: "Edited src/index.ts (+24/−6)",
      outcome: "success",
      error_code: null,
      duration_ms: 3_100,
      by: "agent",
    },
    {
      id: "a6",
      at: now - 9 * H,
      tool: "rotate_secret",
      summary: "Rotated STRIPE_KEY",
      outcome: "success",
      error_code: null,
      duration_ms: 900,
      by: "you",
    },
    {
      id: "a5",
      at: now - 26 * H,
      tool: "deploy",
      summary: "Deployed 1b2c3d4 (failed: type error)",
      outcome: "error",
      error_code: "build_failed",
      duration_ms: 22_000,
      by: "agent",
    },
    {
      id: "a4",
      at: now - 30 * H,
      tool: "add_domain",
      summary: "Added docs.example.com",
      outcome: "success",
      error_code: null,
      duration_ms: 1_200,
      by: "you",
    },
  ],
  next: null,
};

const errorsSummary = {
  issues: [
    {
      fingerprint: "fp1",
      message: "TypeError: Cannot read properties of null (reading 'id')",
      frame: "at handler (src/api.ts:42:15)",
      count: 34,
      first_seen: now - 20 * H,
      last_seen: now - 1 * H,
      status: "open",
      source: "server",
      resolved_at: null,
      regressed: false,
    },
    {
      fingerprint: "fp2",
      message: "ReferenceError: stripe is not defined",
      frame: "at checkout (src/pay.ts:11:3)",
      count: 12,
      first_seen: now - 70 * H,
      last_seen: now - 50 * H,
      status: "resolved",
      source: "browser",
      resolved_at: now - 49 * H,
      regressed: false,
    },
  ],
  counts: { open: 1, resolved: 1, ignored: 0 },
  s5xx_last_hour: 3,
};

const logs = Array.from({ length: 40 }, (_, i) => ({
  seq: 9000 - i,
  ts: now - i * 45_000,
  stream: i % 3 === 0 ? "stderr" : "stdout",
  line:
    i % 3 === 0
      ? `Error: upstream timeout after 5000ms (req ${9000 - i})`
      : `GET /docs 200 ${20 + (i % 60)}ms`,
}));

const account = {
  email: "review@example.com",
  plan: "Pro",
  plan_status: "active",
  grace_until: null,
  has_customer: true,
  billing_enabled: true,
  billing_test_mode: false,
  launch_discount_active: false,
  member_since: now - 400 * 24 * H,
  usage: {
    apps_owned: 2,
    apps_limit: 20,
    code_changes_today: 14,
    code_changes_limit: 200,
    build_ms_today: 240_000,
    build_minutes_limit: 600,
    rollbacks: [{ slug: appSlug, used_today: 0, limit: 10 }],
    rollback_limit: 10,
    requests_month: 18204,
    requests_limit: 1_000_000,
    storage_peak_bytes: 52_428_800,
    egress_bytes_month: 1_073_741_824,
  },
  alerts: {
    deploy_failed: true,
    error_spike: true,
    quota: true,
    inactivity: false,
    billing: true,
    collaboration: true,
    ops: false,
    moderation: false,
    app_messages: true,
  },
  is_admin: true,
  resets_at: new Date(now + 6 * H).toISOString(),
};

const adminUsers = {
  users: [
    {
      email: "alice@example.com",
      created_at: now - 300 * 24 * H,
      last_active_at: now - 1 * H,
      last_sign_in_at: now - 2 * H,
      plan: "Pro",
      plan_status: "active",
      has_customer: true,
      has_subscription: true,
      apps_count: 3,
      banned: false,
      signup_source: "website",
      signup_via: "password",
    },
    {
      email: "bob@example.com",
      created_at: now - 90 * 24 * H,
      last_active_at: now - 30 * H,
      last_sign_in_at: now - 30 * H,
      plan: "Free",
      plan_status: null,
      has_customer: false,
      has_subscription: false,
      apps_count: 1,
      banned: false,
      signup_source: "mcp",
      signup_via: "password",
    },
    {
      email: "mallory@example.com",
      created_at: now - 10 * 24 * H,
      last_active_at: now - 9 * 24 * H,
      last_sign_in_at: null,
      plan: "Free",
      plan_status: null,
      has_customer: false,
      has_subscription: false,
      apps_count: 0,
      banned: true,
      signup_source: null,
      signup_via: null,
    },
  ],
  next: null,
  source_counts: { website: 2, mcp: 1 },
};

const treeFiles = [
  { path: "src/index.ts", size: 1840 },
  { path: "src/api.ts", size: 3120 },
  { path: "src/pay.ts", size: 980 },
  { path: "pages/index.tsx", size: 2210 },
  { path: "README.md", size: 410 },
];

const fileText = `import { serve } from "./api.ts";

export default {
  fetch(req: Request): Response {
    const url = new URL(req.url);
    if (url.pathname === "/") {
      return new Response("hello from demo");
    }
    return new Response("not found", { status: 404 });
  },
};

serve(fetch);
`;

function json(value: unknown, status = 200): Response {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

const SIGNIN_STUB = `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Sign in · Outer</title></head>
<body><main><h1>Sign in (canned stub)</h1><p>The real form is server-rendered; the static app redirects here when signed out.</p></main></body></html>`;

// Mirror of the Rust `console_csp` (site.rs): script-src/style-src carry
// sha256 hashes of every inline block in the served bytes. Enable with
// CANNED_CSP=1 to check the page against the real policy in a browser.
import { createHash } from "node:crypto";

function consoleCsp(html: Uint8Array): string {
  const text = new TextDecoder().decode(html);
  const hashes: string[] = [];
  for (const tag of ["script", "style"]) {
    const re = new RegExp(`<${tag}(\\s[^>]*)?>([\\s\\S]*?)<\\/${tag}>`, "gi");
    for (const m of text.matchAll(re)) {
      if (/src\s*=/i.test(m[1] ?? "")) continue;
      hashes.push(`'sha256-${createHash("sha256").update(m[2]).digest("base64")}'`);
    }
  }
  return `default-src 'none'; script-src 'self' ${hashes.join(" ")}; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`;
}

const CANNED_CSP = process.env.CANNED_CSP === "1";

async function staticFile(pathname: string): Promise<Response | null> {
  const rel = decodeURIComponent(pathname).replace(/^\/+/, "");
  if (rel.includes("..") || rel.includes("\\")) return null;
  const tries = rel === "" ? ["index.html"] : [rel, `${rel}/index.html`, `${rel}.html`];
  for (const t of tries) {
    const f = Bun.file(`${dist}/${t}`);
    if (await f.exists()) return new Response(f);
  }
  if (pathname.startsWith("/console/sign-in")) {
    return new Response(SIGNIN_STUB, { headers: { "content-type": "text/html; charset=utf-8" } });
  }
  return null;
}

Bun.serve({
  port,
  hostname: "127.0.0.1",
  async fetch(req) {
    const u = new URL(req.url);
    const method = req.method;
    if (u.pathname.startsWith("/api/")) {
      // Data endpoints fail; the app root itself still answers, so views
      // load and show their own error states (never an app-level 404).
      if (FAIL && /^\/api\/console\/apps\/[^/]+\/.+/.test(u.pathname))
        return json({ error: "unavailable", message: "could not load" }, 500);
      if (SIGNEDOUT) return json({ error: "unauthorized", message: "signed out" }, 401);
      // The D1 grid reads rows with POST (filters ride the body).
      if (
        method === "POST" &&
        /^\/api\/console\/apps\/[^/]+\/data\/d1\/DB\/tables\/[^/]+\/rows$/.test(u.pathname)
      )
        return json({
          table: "notes",
          columns: ["id", "body"],
          rows: [
            ["1", "first"],
            ["2", "second"],
            ["3", "third"],
          ],
          total: 3,
          page: 0,
          page_size: 50,
        });
      if (method !== "GET") return json({ ok: true });
      const p = u.pathname;
      if (p === "/api/console/me")
        return json({ email: account.email, plan: account.plan, is_admin: true });
      if (p === "/api/console/apps")
        return json({
          apps: EMPTY
            ? []
            : [demoApp, { ...demoApp, slug: "second", url: "https://second.outer.now" }],
        });
      if (p === "/api/console/account") return json(account);
      if (p === "/api/console/connections")
        return json({
          console_session: "sess_demo",
          connections: [
            {
              id: "c1",
              client_id: "claude",
              client_name: "Claude",
              host: null,
              scope: "studio",
              created_at: now - 30 * 24 * H,
              last_used_at: now - 3 * H,
            },
          ],
        });
      if (p === "/api/console/api-keys")
        return json({
          console_session: "sess_demo",
          keys: [
            {
              id: "k1",
              name: "ci",
              prefix: "ok_live_ab12",
              created_at: now - 60 * 24 * H,
              last_used_at: now - 24 * H,
              client: null,
            },
          ],
        });
      if (p === "/api/console/alerts/prefs") return json(account.alerts);
      if (p === "/api/console/admin/users") return json(adminUsers);
      if (p === "/api/console/admin/apps") return json({ apps: [], next: null });
      if (p === "/api/console/admin/telemetry") return json({ series: [], totals: {} });
      const m = p.match(/^\/api\/console\/apps\/([^/]+)(.*)$/);
      if (m) {
        const rest = m[2] || "/";
        if (rest === "/" || rest === "") return json({ ...demoApp, deploys, preview: null });
        if (rest.startsWith("/metrics"))
          return json(metrics(Number(u.searchParams.get("hours")) || 24));
        if (rest.startsWith("/actions")) return json(actionsPage);
        if (rest.startsWith("/errors")) {
          const seg = rest.split("/");
          if (seg.length >= 4 && seg[2])
            return json({
              issue: errorsSummary.issues[0],
              sparkline: [{ start: now - 5 * H, count: 4 }],
              recent: logs.slice(0, 5),
            });
          return json(errorsSummary);
        }
        if (rest.startsWith("/logs"))
          return json({ lines: logs, next_since: logs.at(-1)?.seq ?? null });
        if (rest === "/secrets")
          return json({
            secrets: [
              { name: "STRIPE_KEY", updated_at: now - 9 * H },
              { name: "DATABASE_URL", updated_at: now - 100 * 24 * H },
            ],
          });
        if (rest === "/collaborators")
          return json({
            app: appSlug,
            role: "owner",
            owner_plan: "Pro",
            collaborators: [
              { email: "teammate@example.com", status: "pending", added_at: now - 2 * 24 * H },
            ],
          });
        if (rest === "/domains")
          return json({
            plan: "Pro",
            role: "owner",
            domains: [
              {
                hostname: "docs.example.com",
                status: "active",
                ssl_status: "active",
                reason: null,
                cname_target: `${appSlug}.outer.now`,
                txt_records: [],
              },
            ],
          });
        if (rest === "/code/tree")
          return json({ sha: SHA, live_sha: SHA, files: treeFiles, truncated: false });
        if (rest === "/code/file")
          return json({
            path: u.searchParams.get("path") ?? "src/index.ts",
            sha: SHA,
            kind: "text",
            text: fileText,
            total_lines: fileText.split("\n").length,
            size: fileText.length,
            live_sha: SHA,
          });
        if (rest === "/code/history")
          return json({
            head: SHA,
            live_sha: SHA,
            commits: [
              {
                sha: SHA,
                author: "Agent",
                email: "agent@example.com",
                at: now - 26 * H,
                message: "Add search to the docs",
              },
            ],
            next_skip: null,
          });
        if (rest === "/code/diff" || rest === "/code/compare")
          return json({
            commit: {
              sha: SHA,
              author: "Agent",
              email: "agent@example.com",
              at: now - 26 * H,
              message: "Add search",
            },
            parent: SHA,
            files: [
              { path: "src/index.ts", status: "modified", added: 24, removed: 6, binary: false },
            ],
            patch: "@@ -1,3 +1,5 @@\n+hello\n",
            truncated: false,
          });
        if (rest === "/data/d1/databases")
          return json({ databases: [{ binding: "DB", database_name: "demo-db" }] });
        if (rest === "/data/d1/DB/tables")
          return json({
            binding: "DB",
            database: "demo-db",
            tables: [
              { name: "notes", row_count: 3 },
              { name: "users", row_count: 12 },
            ],
          });
        if (/^\/data\/d1\/DB\/tables\/[^/]+\/schema$/.test(rest)) {
          const table = decodeURIComponent(rest.split("/")[5]);
          return json({
            binding: "DB",
            table,
            columns: [
              { name: "id", type: "TEXT", not_null: true, default_value: null, pk: 1 },
              { name: "body", type: "TEXT", not_null: false, default_value: null, pk: 0 },
            ],
            foreign_keys: [],
            indexes: [{ name: `idx_${table}_id`, unique: false, columns: ["id"] }],
            sql: `CREATE TABLE ${table} (id TEXT PRIMARY KEY, body TEXT)`,
          });
        }
        if (/^\/data\/d1\/DB\/tables\/[^/]+\/rows$/.test(rest))
          return json({
            table: "notes",
            columns: ["id", "body"],
            rows: [
              ["1", "first"],
              ["2", "second"],
              ["3", "third"],
            ],
            total: 3,
            page: 0,
            page_size: 50,
          });
        if (rest === "/data/r2/buckets")
          return json({ buckets: [{ binding: "FILES", bucket: "demo-files" }] });
        if (rest.startsWith("/data/r2/list"))
          return json({
            bucket: "demo-files",
            prefix: "",
            folders: [{ name: "uploads", prefix: "uploads/" }],
            objects: [
              {
                key: "logo.png",
                name: "logo.png",
                size: 48210,
                lastModified: new Date(now - 5 * H).toISOString(),
                contentType: "image/png",
                etag: "abc123",
              },
            ],
            nextCursor: null,
          });
        if (rest.startsWith("/data/r2/file"))
          return json({
            key: "logo.png",
            size: 48210,
            truncated: false,
            contentType: "image/png",
            text: null,
          });
        if (rest === "/data/do/classes") return json({ classes: [] });
        if (rest === "/export") return json({ sha: SHA });
        return json({ error: "not_found", message: `canned: no fixture for ${rest}` }, 404);
      }
      return json({ error: "not_found", message: `canned: no fixture for ${p}` }, 404);
    }
    const file = await staticFile(u.pathname);
    if (file) {
      if (CANNED_CSP && u.pathname.startsWith("/console")) {
        const bytes = new Uint8Array(await file.arrayBuffer());
        return new Response(bytes, {
          headers: {
            "content-type": "text/html; charset=utf-8",
            "content-security-policy": consoleCsp(bytes),
            "x-content-type-options": "nosniff",
            "referrer-policy": "same-origin",
          },
        });
      }
      return file;
    }
    return new Response("not found", { status: 404 });
  },
});
console.log(
  `canned on 127.0.0.1:${port} serving ${dist} (empty=${EMPTY ? 1 : 0} signedout=${SIGNEDOUT ? 1 : 0})`,
);
