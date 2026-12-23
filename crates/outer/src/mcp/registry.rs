//! One tool registry: every tool is defined once (name, description, input
//! type, access, `untrusted` flag). `tools/list`, the Blume site and the M3
//! codemode declarations all render from here.

use serde_json::Value;

use crate::mcp::tools::{
    account, add_example as add_example_inputs, apps as app_inputs, backups as backup_inputs,
    code as code_inputs, collaborators as collab_inputs, configure as configure_inputs,
    data as data_inputs, domains as domain_inputs, drafts as draft_inputs,
    examples as examples_inputs, export as export_inputs, look as look_inputs,
    open_app as open_app_inputs, preview as preview_inputs, runtime as runtime_inputs,
    secrets as secrets_inputs, studio as studio_inputs, NoArgs,
};

/// Who may call the tool. `Public` tools run without a token; anything else
/// answers `401` before it runs when the caller is anonymous (spec §6.1).
/// Collaborators (Pro, spec §7.4) may call the read and change tools; the
/// owner-only tools refuse them with `forbidden`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Public,
    Account,
}

/// One row of the registry.
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub access: Access,
    /// File contents, code matches, logs, patches and query rows can hold
    /// text an app's visitors wrote: results prepend the §8.4 notice as its
    /// own text block.
    pub untrusted: bool,
    pub input_schema: Value,
    /// The `structuredContent` shape, served as `outputSchema` in
    /// `tools/list`. Set for every read-only tool; write tools omit it.
    pub output_schema: Option<Value>,
    /// MCP tool annotations: clients decide from these whether a call needs
    /// the human's confirmation (read-only tools run without asking).
    pub hints: Hints,
}

/// MCP `ToolAnnotations` (2025-06-18). Clients treat a tool without hints
/// as possibly destructive and ask before every call, which turned a first
/// session in Perplexity into a string of "yes" / "yes to all" prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hints {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

impl Hints {
    /// Reads Outer's own state and modifies nothing.
    const READ: Self = Self {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    };
    /// Strictly additive and confined to the account: creates a row, a
    /// backup or a queued review, losing nothing. Repeating the call can
    /// create a second artifact, so it is not idempotent.
    const ADDITIVE: Self = Self {
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    };
    /// Additive, but the result leaves the private account: a public app
    /// URL, an invite email, a 6-digit code mailed to the caller.
    const ADDITIVE_PUBLIC: Self = Self {
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: true,
    };
    /// Overwrites a stored value or replaces who can reach the app (a
    /// secret, the visitor PIN). The old value is gone, so a retry can
    /// never recover it: destructive, never a no-op.
    const OVERWRITE: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    };
    /// Overwrites a value whose effect reaches live visitors. Reapplying a
    /// PIN or password rehashes it and signs existing visitors out, so the
    /// call is not idempotent.
    const OVERWRITE_EXTERNAL: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };
    /// Overwrites a setting whose effect is public: publishing an app can
    /// expose it to search engines and crawlers, and renaming it serves the
    /// same app at a new public hostname. The previous setting or URL is
    /// gone, so clients must confirm.
    const OVERWRITE_PUBLIC: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: true,
    };
    /// Ends access or data for good (a revoked credential, a deleted app).
    /// Repeating it reaches the same end state.
    const DESTRUCTIVE: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: false,
    };
    /// Ends access or data for good, and the add path reaches outside the
    /// account: inviting a collaborator sends them an email. Repeating the
    /// same call refuses (an add that is already a member is an error), so
    /// it is not idempotent.
    const DESTRUCTIVE_PUBLIC: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };
    /// Deploys code to a live or preview URL: it replaces what serves,
    /// publishes to the open web, and every run creates a new commit.
    const PUBLISH: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };
    /// Runs the agent's code against Studio: it changes another surface
    /// (destructive, needs confirmation), every run applies again (not
    /// idempotent), and the effect stays inside the account (closed
    /// world).
    const EXEC: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    };
    /// The fallback for a name this table doesn't know: clients must
    /// confirm, and it may reach the open web. The registry test refuses
    /// any unclassified tool, so this never ships.
    const CAUTIOUS: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };

    pub fn to_json(self, title: &str) -> Value {
        serde_json::json!({
            "title": title,
            "readOnlyHint": self.read_only,
            "destructiveHint": self.destructive,
            "idempotentHint": self.idempotent,
            "openWorldHint": self.open_world,
        })
    }
}

/// Every tool's hints, by name. `None` for a name not classified here: the
/// registry test fails on it, so a new tool can't ship without a decision.
pub fn hints_for(name: &str) -> Option<Hints> {
    Some(match name {
        // Retrieval and computation only: no row, object or deploy changes.
        // `look_at_app` renders the page in a browser but writes nothing.
        "docs" | "whoami" | "list_apps" | "look_at_app" | "open_app" | "read_files"
        | "search_code" | "history" | "deploy_status" | "app_logs" | "app_errors"
        | "app_metrics" | "db_query" | "examples" => Hints::READ,
        // Each of these commits code and deploys it: it overwrites what the
        // live (or preview) URL serves, publishes to the open web, and
        // every call mints a new commit. `commit {preview: true}` deploys
        // the preview host, which is public too.
        "commit" | "ship" | "rollback" | "preview" | "add_example" => Hints::PUBLISH,
        // The one additive write whose result is visible outside the private
        // account: `create_app` publishes a new app URL.
        "create_app" => Hints::ADDITIVE_PUBLIC,
        // Additive writes confined to the account: a new row, a staged
        // draft op, a build (which consumes build minutes, so not
        // read-only), a fresh backup, a triage change, and `export_code`
        // (which persists a new zip in the bucket).
        "export_code" | "stage" | "check" | "backup_database" | "triage_error" => Hints::ADDITIVE,
        // Overwrites an account-confined value; the old secret or tables
        // are gone, and a retry can't restore them. `set_secret` is the
        // audit's example: non-destructive would let injected text swap a
        // Stripe key without a confirmation.
        "set_secret" | "restore_backup" => Hints::OVERWRITE,
        // Replaces settings whose effect reaches live visitors: the visitor
        // gate (reapplying a secret rehashes it and signs visitors out),
        // the public visibility and the rename, applied together.
        "configure_app" => Hints::OVERWRITE_EXTERNAL,
        // Replaces the app's public hostname: the previous hostname is
        // retired and the app serves at the new one. Open-world because the
        // page leaves the account, destructive because the old hostname is
        // overwritten.
        "set_domain" => Hints::OVERWRITE_PUBLIC,
        // Runs code against Studio (see above): destructive, not idempotent,
        // closed world.
        "studio_exec" => Hints::EXEC,
        // Ends access or data for good: the same call reaches the same end
        // state, so repeating it is a no-op.
        "revoke_access" | "delete_app" => Hints::DESTRUCTIVE,
        // Replaces the collaborator set, and inviting one sends an email
        // outside the account: destructive and open-world.
        "set_collaborators" => Hints::DESTRUCTIVE_PUBLIC,
        _ => return None,
    })
}

/// `create_app` → `Create app`, for the annotation title.
pub fn title_of(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => words,
    }
}

fn schema_of<T: schemars::JsonSchema>() -> Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null)
}

fn tool<T: schemars::JsonSchema>(
    name: &'static str,
    description: &'static str,
    access: Access,
    untrusted: bool,
) -> ToolDef {
    // Compile-time guard: every registered input must actually derive the
    // schema the registry advertises.
    let input_schema = schema_of::<T>();
    ToolDef {
        name,
        description,
        access,
        untrusted,
        input_schema,
        output_schema: None,
        // Unclassified names fall back to the cautious default; the
        // registry test refuses them, so this never ships.
        hints: hints_for(name).unwrap_or(Hints::CAUTIOUS),
    }
}

/// Like [`tool`], but the result's `structuredContent` shape is advertised
/// as `outputSchema`. Every read-only tool uses this: the schema names the
/// top-level keys the handler returns (unframed mirrors stay accurate
/// because `ok_untrusted` only *adds* the notice key).
fn tool_out<T: schemars::JsonSchema>(
    name: &'static str,
    description: &'static str,
    access: Access,
    untrusted: bool,
    output_schema: Value,
) -> ToolDef {
    let mut def = tool::<T>(name, description, access, untrusted);
    def.output_schema = Some(output_schema);
    def
}

/// One `{"type": ...}` property schema.
fn prop(typ: &str) -> Value {
    serde_json::json!({"type": typ})
}

/// An array-of-`items` property schema.
fn arr(items: Value) -> Value {
    serde_json::json!({"type": "array", "items": items})
}

/// An object schema over top-level `(name, schema)` properties, with the
/// always-present keys listed as required. Nested values stay shallow
/// (`object` / `array`): the schema pins the keys callers can rely on,
/// not the whole tree.
fn output_schema(props: &[(&str, Value)], required: &[&str]) -> Value {
    let mut map = serde_json::Map::with_capacity(props.len());
    for (name, schema) in props {
        map.insert((*name).to_string(), schema.clone());
    }
    serde_json::json!({"type": "object", "properties": Value::Object(map), "required": required})
}

/// The `untrusted_notice` key [`crate::mcp::tools::ok_untrusted`] adds to
/// every untrusted `structuredContent`: the same §8.4 notice as the text
/// block, so framed data stays framed for clients that read past `content`.
fn untrusted_prop() -> (&'static str, Value) {
    ("untrusted_notice", prop("string"))
}

/// Every M1 tool, in `tools/list` order.
pub fn registry() -> Vec<ToolDef> {
    use Access::{Account, Public};
    vec![
        tool_out::<account::DocsInput>(
            "docs",
            "The Outer guide: omit topic for the overview (what Outer is, how clients connect, the account ground rules) plus the topic list, or pick a topic: quickstart, templates, ilha, void, website, cello, d1, storage, backups, kv, auth, cron, queues, websockets, sse, email, sandboxes, limits, moderation, deploy, custom-domains, export, previews, look, coatx or ui-sdk. `coatx` and `ui-sdk` are the component API references (`coatx/<name>` reads one component page). The ilha guide covers writing code; deploy covers the build pipeline and adding dependencies.",
            Public, false,
            output_schema(
                &[
                    ("what", prop("string")),
                    ("connect", prop("string")),
                    ("rules", arr(prop("string"))),
                    ("plans", prop("string")),
                    ("topics", arr(prop("string"))),
                    ("topic", prop("string")),
                    ("markdown", prop("string")),
                ],
                &[],
            ),
        ),
        tool_out::<NoArgs>(
            "whoami",
            "Your account: email, plan, usage, limits and when they reset, plus your API keys (id, name, prefix, use; secrets are never shown) and OAuth connections. deletes_at is your soonest Free-app deletion date for inactivity (null on Pro or with no apps).",
            Account, false,
            output_schema(
                &[
                    ("email", prop("string")),
                    ("plan", prop("string")),
                    ("usage", prop("object")),
                    ("limits", prop("object")),
                    ("resets_at", prop("string")),
                    ("stopped_apps", arr(prop("string"))),
                    ("deletes_at", prop("string")),
                    ("api_keys", arr(prop("object"))),
                    ("connections", arr(prop("object"))),
                ],
                &["email", "plan", "usage", "limits", "resets_at", "stopped_apps", "api_keys", "connections"],
            ),
        ),
        tool::<account::RevokeAccessInput>(
            "revoke_access",
            "Revoke one credential: pass exactly one of key_prefix (an API key prefix from whoami) or connection_id (an OAuth grant id from whoami).",
            Account, false,
        ),
        tool::<app_inputs::CreateAppInput>(
            "create_app",
            "Create an app and deploy it: {slug, name?, description?, template?, examples?, wait?}. Examples like [\"passkeys\"] seed working features in the first commit. Name (1-60 chars) and description (1-160 chars) brand the app; both default from the slug. Template \"app\" is an interactive Ilha + Void app, \"website\" an Astro content site (default \"app\"). Every app builds on ilha components and state, @ilha/ui-sdk widgets, and coatx recipes for surfaces and controls, with StyleX for layout. Waits for the first deploy by default.",
            Account, false,
        ),
        tool_out::<NoArgs>(
            "list_apps",
            "Your apps: slug, url, role, visibility, status, and deletes_at when a Free app faces deletion for inactivity (absent on Pro).",
            Account, false,
            output_schema(
                &[("apps", arr(prop("object")))],
                &["apps"],
            ),
        ),
        tool::<configure_inputs::ConfigureAppInput>(
            "configure_app",
            "Change app settings in one call: visibility (unlisted, or public on Pro), always_on (keep warm on Pro), access (the visitor gate {mode, secret?}; pin and password are a Pro feature), adults_only, slug (rename a native app, applied last; counts one code change and redeploys a running app — hosted apps keep their slug and refuse the rename), request_review (re-crawl a held app or queue a blocked deploy or suspended app). Owner only; at least one field. Every field is validated before any is applied, then applied in a fixed order with per-field results.",
            Account, false,
        ),
        tool::<app_inputs::DeleteAppInput>(
            "delete_app",
            "Delete an app forever: stops the fleet, wipes its code, data and files, and purges its cached pages. Pass confirm equal to the slug. The freed name is claimable again immediately.",
            Account, false,
        ),
        tool::<collab_inputs::SetCollaboratorsInput>(
            "set_collaborators",
            "Set an app's collaborators in one call: add emails, remove emails, then return the resulting list. Owner only; collaborators are a Pro feature (up to 10 per app). Collaborators can change and deploy the code, and every deploy makes the app's secrets available to that code as env vars. A removal ends access at once and stales issued notify tokens.",
            Account, false,
        ),
        tool::<domain_inputs::SetDomainInput>(
            "set_domain",
            "An app's custom domain (Pro, one per app): a hostname string adds it and returns the CNAME/TXT records to create at your DNS; null removes it and purges its cached pages. A string while a different domain is set is refused: set null first, then add the new one. The domain serves the app once its status turns active.",
            Account, false,
        ),
        tool::<export_inputs::ExportCodeInput>(
            "export_code",
            "Download your app's whole code as a zip (every plan, owner only): {app, sha?} defaults to main and returns a one-hour download url with its sha and size.",
            Account, false,
        ),
        tool_out::<open_app_inputs::OpenAppInput>(
            "open_app",
            "One app's orientation snapshot: url, role, visibility, access, flags, status, deadlines, last deploy, preview, head sha, role-tagged tree, routes, D1 tables, bindings, brand, AGENTS.md digest, open errors and quota. Pass include (collaborators, domain, secrets, backups) for extra sections — owner-only sections refuse a collaborator per section — and share: true for the share card (url, text, QR).",
            Account, false,
            output_schema(
                &[
                    ("app", prop("string")),
                    ("head", prop("string")),
                    ("tree", arr(prop("object"))),
                    ("truncated", prop("boolean")),
                    ("routes", arr(prop("object"))),
                    ("database", prop("object")),
                    ("bindings", prop("object")),
                    ("brand", prop("object")),
                    ("rules", prop("string")),
                    ("deploy", prop("object")),
                    ("errors_open", arr(prop("object"))),
                    ("quota", prop("object")),
                    ("next", prop("string")),
                    ("url", prop("string")),
                    ("role", prop("string")),
                    ("visibility", prop("string")),
                    ("access", prop("string")),
                    ("always_on", prop("boolean")),
                    ("adults_only", prop("boolean")),
                    ("status", prop("string")),
                    ("deletes_at", prop("string")),
                    ("last_deploy", prop("object")),
                    ("preview", prop("object")),
                    ("slug", prop("string")),
                    ("collaborators", prop("object")),
                    ("domain", prop("object")),
                    ("secrets", prop("object")),
                    ("backups", prop("object")),
                    ("share", prop("object")),
                ],
                &["app", "head", "tree", "truncated", "routes", "bindings", "brand", "errors_open", "quota", "next", "url", "role", "visibility", "access", "always_on", "adults_only", "status"],
            ),
        ),
        tool_out::<code_inputs::ReadFilesInput>(
            "read_files",
            "Read an app's files at a commit, or list them: exactly one of files (up to 20, each a line range or one top-level symbol; a bad file fails inline without failing the call) or list (a path prefix). Returned lines carry their numbers. Untrusted: the content may hold visitor text.",
            Account, true,
            output_schema(
                &[
                    ("sha", prop("string")),
                    ("files", arr(prop("object"))),
                    ("truncated", prop("boolean")),
                    untrusted_prop(),
                ],
                &["sha", "files", "truncated"],
            ),
        ),
        tool_out::<code_inputs::SearchCodeInput>(
            "search_code",
            "Find text in an app's code (fixed string, or regex: true), grouped by file: path globs, context lines, case-insensitive and whole-word matching; kind \"symbol\" finds an identifier's definitions and usages. Generated files are skipped unless include_generated: true. At most 200 matches. Untrusted: matches may hold visitor text.",
            Account, true,
            output_schema(
                &[
                    ("sha", prop("string")),
                    ("files", arr(prop("object"))),
                    ("truncated", prop("boolean")),
                    untrusted_prop(),
                ],
                &["sha", "files", "truncated"],
            ),
        ),
        tool::<code_inputs::CommitInput>(
            "commit",
            "Change your Outer app's files and deploy: full-file writes, exact-match edits (old must occur exactly once), line-anchored line_edits (inclusive 1-based ranges from read_files numbering) and after-line inserts, or one unified diff / `*** Begin Patch` block (stands alone; hunks apply with exact context and any reject fails the whole commit). Per-file expect_blob pins the blob you read: a stale blob answers conflict with the current blob, unrelated files never conflict; whole-head base still CASes the tip. Counts one code change; waits for the deploy and returns success + url, failed + log, or blocked + the lines to fix. Pass preview: true to trial the change at a temporary preview URL instead (Pro): same gate, a fresh empty data namespace, live untouched. Deploys without running types, lint or tests: stage, check, then ship is the safe path.",
            Account, false,
        ),
        tool::<draft_inputs::StageInput>(
            "stage",
            "Stage file changes into your per-app draft without deploying: writes, exact-match edits, line edits, inserts, a patch, deletes and moves — every commit shape, with optional per-file expect_blob CAS. No deploy, no code change. A patch stages alone, never mixed. Write/delete rules span the whole draft, not one call: a path may be written only once, and a written or deleted path cannot be edited, inserted into, or deleted again — even in a later call. Put the final content in one write, or ship/discard the draft and start over.",
            Account, false,
        ),
        tool::<draft_inputs::CheckInput>(
            "check",
            "Run your draft's `verify` script in the build sandbox: install, then the build, then `verify` (types, lint, tests). Never deploys, never spends a code change; charges build minutes. Formatting is never checked. Returns pass (build and verify passed), build_only (build passed but types, lint and tests were NOT checked), fail or stale, with steps [{name, status}] plus structured diagnostics [{file, line, col, code, severity, message}]. diff: true also returns the draft's unified diff. Untrusted: the diff may hold visitor text.",
            Account, false,
        ),
        tool::<draft_inputs::ShipInput>(
            "ship",
            "Ship your draft as one commit through the normal path (gate, deploy, one code change) and clear it — or discard: true drops the draft without deploying (message and wait ignored). Rebases onto the current head when it moved, or answers conflict with current_sha when the draft no longer applies.",
            Account, false,
        ),
        tool_out::<code_inputs::HistoryInput>(
            "history",
            "An app's commits, newest first, with the next_skip cursor — or pass sha for one commit's metadata, changed files and unified patch. Untrusted: the patch may hold visitor text.",
            Account, true,
            output_schema(
                &[
                    ("head", prop("string")),
                    ("commits", arr(prop("object"))),
                    ("next_skip", prop("integer")),
                    ("commit", prop("object")),
                    ("files", arr(prop("object"))),
                    ("truncated", prop("boolean")),
                    ("root", prop("boolean")),
                    untrusted_prop(),
                ],
                &[],
            ),
        ),
        tool::<code_inputs::RollbackInput>(
            "rollback",
            "Redeploy an earlier successfully deployed commit: a new commit copying its tree, then the deploy. Never counts as a code change.",
            Account, false,
        ),
        tool::<preview_inputs::PreviewInput>(
            "preview",
            "Promote your app's preview to live (Pro; needs a successful preview deploy) or discard it: action is promote or discard. A discard stops the preview fleet and removes its trial state; live is untouched, and cleanup is always allowed, even off Pro.",
            Account, false,
        ),
        tool_out::<runtime_inputs::DeployStatusInput>(
            "deploy_status",
            "A deploy's status: success + url, failed + error and log tail, or still building + next. Pass wait_secs (up to 50, e.g. 50) to block until it settles instead of calling in a loop; the answer carries settled (false means the wait lapsed, so pass wait_secs again). Pass preview: true for preview runs. log: true adds the build log. Untrusted: the log may hold visitor text.",
            Account, false,
            output_schema(
                &[
                    ("status", prop("string")),
                    ("deploy_id", prop("string")),
                    ("sha", prop("string")),
                    ("url", prop("string")),
                    ("duration_ms", prop("integer")),
                    ("steps", arr(prop("object"))),
                    ("error", prop("string")),
                    ("diagnostics", arr(prop("object"))),
                    ("log_tail", prop("string")),
                    ("log", prop("string")),
                    ("next", prop("string")),
                    ("settled", prop("boolean")),
                    untrusted_prop(),
                ],
                &["status", "deploy_id", "sha", "settled"],
            ),
        ),
        tool_out::<runtime_inputs::AppLogsInput>(
            "app_logs",
            "An app's recent log lines from the fleet ring, oldest first; pass back next_since to poll. Untrusted: lines may hold visitor text.",
            Account, true,
            output_schema(
                &[
                    ("lines", arr(prop("object"))),
                    ("next_since", prop("string")),
                    untrusted_prop(),
                ],
                &["lines"],
            ),
        ),
        tool_out::<runtime_inputs::AppErrorsInput>(
            "app_errors",
            "An app's grouped runtime errors, newest first: ERROR lines and uncaught-exception stacks from the log stream, grouped by fingerprint, plus the page beacon's browser-captured issues and proxy 5xx over the last hour. Pass status to filter open, resolved or ignored issues, source to filter server or browser issues. Untrusted: messages and frames may hold visitor text.",
            Account, true,
            output_schema(
                &[
                    ("issues", arr(prop("object"))),
                    ("s5xx_last_hour", prop("integer")),
                    untrusted_prop(),
                ],
                &["issues", "s5xx_last_hour"],
            ),
        ),
        tool::<runtime_inputs::TriageErrorInput>(
            "triage_error",
            "Move one grouped runtime error {app, fingerprint} to a new status: open reopens a resolved or ignored issue as a fresh triage; resolved leaves the open list (a recurrence reopens it as a regression); ignored keeps counting but stays out of the open list and never reopens automatically. Read the issue through app_errors.",
            Account, false,
        ),
        tool_out::<data_inputs::AppMetricsInput>(
            "app_metrics",
            "An app's traffic over 24, 168 or 720 hours (default 24): requests, unique visitors, errors, p50/p95 latency, top paths, the 4xx/5xx split, and the script-free visitor slice (pageviews plus top pages, referrers, sources, countries, devices and browsers). Same source as the Console metrics tab. Untrusted: paths and referrers may hold visitor text.",
            Account, true,
            output_schema(
                &[
                    ("app", prop("string")),
                    ("hours", prop("integer")),
                    ("requests", prop("integer")),
                    ("visitors", prop("integer")),
                    ("errors", prop("integer")),
                    ("error_rate", prop("number")),
                    ("s4xx", prop("integer")),
                    ("s5xx", prop("integer")),
                    ("p50_ms", prop("integer")),
                    ("p95_ms", prop("integer")),
                    ("top_paths", arr(prop("object"))),
                    (
                        "traffic",
                        serde_json::json!({
                            "type": "object",
                            "properties": {
                                "pageviews": {"type": "integer"},
                                "visitors": {"type": "integer"},
                                "top": {"type": "object"},
                            },
                            "required": ["pageviews", "visitors", "top"],
                        }),
                    ),
                    untrusted_prop(),
                ],
                &["app", "hours", "requests", "visitors", "errors", "error_rate", "s4xx", "s5xx", "p50_ms", "p95_ms", "top_paths", "traffic"],
            ),
        ),
        tool_out::<data_inputs::DbQueryInput>(
            "db_query",
            "Read an app's live D1 with one SELECT, WITH … SELECT or PRAGMA table_info (? placeholders come from params); at most 200 rows. Read-only: it refuses writes. Untrusted: rows may hold visitor data.",
            Account, true,
            output_schema(
                &[
                    ("app", prop("string")),
                    ("binding", prop("string")),
                    ("columns", arr(prop("string"))),
                    ("rows", arr(prop("object"))),
                    ("row_count", prop("integer")),
                    ("truncated", prop("boolean")),
                    untrusted_prop(),
                ],
                &["app", "binding", "columns", "rows", "row_count", "truncated"],
            ),
        ),
        tool_out::<look_inputs::LookAtAppInput>(
            "look_at_app",
            "Renders an app's live page in a real browser and returns a screenshot plus its HTTP status and title, console errors and failed requests. Untrusted: the screenshot and console entries render app content. When the console recorder cannot run, the note says why.",
            Account, true,
            output_schema(
                &[
                    ("url", prop("string")),
                    ("http_status", prop("integer")),
                    ("title", prop("string")),
                    ("width", prop("integer")),
                    ("full_page", prop("boolean")),
                    ("capture", prop("string")),
                    ("console", arr(prop("object"))),
                    ("failed_requests", arr(prop("object"))),
                    ("note", prop("string")),
                    untrusted_prop(),
                ],
                &["url", "http_status", "title", "width", "full_page", "capture", "console", "failed_requests", "note"],
            ),
        ),
        tool::<secrets_inputs::SetSecretInput>(
            "set_secret",
            "Set or unset one app secret {app, key, value}: a string value sets it (names use uppercase letters, digits and _, at most 64 characters, at most 50 secrets per app, reserved names refused; encrypted at rest, never shown again), null unsets it. Applies on the next deploy. Owner only; secret names are listed by open_app {include: [\"secrets\"]}.",
            Account, false,
        ),
        tool::<backup_inputs::BackupDatabaseInput>(
            "backup_database",
            "Back up an app's D1 database now: {app, binding?} (binding defaults to the single declared binding). Returns the stored backup id, time and size. Owner only.",
            Account, false,
        ),
        tool::<backup_inputs::RestoreBackupInput>(
            "restore_backup",
            "Restore an app's D1 database from a backup: {app, binding?, backup_id, confirm} with confirm equal to backup_id. Takes a fresh backup first, then replaces the live tables with the dump. Owner only.",
            Account, false,
        ),
        tool_out::<examples_inputs::ExamplesInput>(
            "examples",
            "Ready features for apps and sites: with no name it lists them; with a name it shows the README and file list (contents with files: true).",
            Public, false,
            // Union of both result shapes: listing names `examples`, one
            // example names its metadata keys. Nothing is required, since
            // the two shapes share no key.
            output_schema(
                &[
                    ("examples", arr(prop("object"))),
                    ("next", prop("string")),
                    ("name", prop("string")),
                    ("title", prop("string")),
                    ("summary", prop("string")),
                    ("template", prop("string")),
                    ("requires", arr(prop("string"))),
                    ("nav", arr(prop("object"))),
                    ("bindings", prop("object")),
                    ("readme", prop("string")),
                    ("files", arr(prop("object"))),
                    ("truncated", prop("boolean")),
                ],
                &[],
            ),
        ),
        tool::<add_example_inputs::AddExampleInput>(
            "add_example",
            "Add a ready feature to your app: {app, name} (+ optional wait). Commits the example's pages, nav, bindings and migrations in one change and deploys. Examples may need minimum dependency versions; a refusal names the package, the required and installed versions, and the package.json bump that fixes it.",
            Account, false,
        ),
        tool::<studio_inputs::StudioExecInput>(
            "studio_exec",
            studio_inputs::DESCRIPTION,
            Account, true,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_shapes() {
        let tools = registry();
        assert_eq!(tools.len(), 33);
    }

    /// Claude Connectors review criteria (tool design): every tool name is
    /// at most 64 chars and matches `^[a-zA-Z0-9_-]+$`.
    #[test]
    fn tool_names_are_directory_safe() {
        for tool in registry() {
            assert!(
                tool.name.len() <= 64,
                "{} is {} chars, over the 64-char limit",
                tool.name,
                tool.name.len()
            );
            assert!(
                !tool.name.is_empty()
                    && tool
                        .name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{} is not ^[a-zA-Z0-9_-]+$",
                tool.name
            );
        }
    }

    /// Directory review rule (Anthropic, 2026-11-28): tool copy must not
    /// name specific AI assistants, or the listing reads as aimed at
    /// another client. Covers every description and schema (schemars
    /// turns field doc comments into schema descriptions) plus the
    /// server-level text sent in `initialize`.
    #[test]
    fn tool_copy_names_no_ai_assistant() {
        const NAMES: &[&str] = &[
            "claude",
            "anthropic",
            "chatgpt",
            "openai",
            "codex",
            "gemini",
            "copilot",
            "perplexity",
        ];
        let mut texts = vec![
            (
                "server instructions".to_string(),
                crate::mcp::INSTRUCTIONS.to_string(),
            ),
            (
                "server description".to_string(),
                crate::mcp::SERVER_DESCRIPTION.to_string(),
            ),
        ];
        for tool in registry() {
            texts.push((tool.name.to_string(), tool.description.to_string()));
            texts.push((tool.name.to_string(), tool.input_schema.to_string()));
            if let Some(schema) = &tool.output_schema {
                texts.push((tool.name.to_string(), schema.to_string()));
            }
        }
        for (owner, text) in texts {
            let lower = text.to_lowercase();
            for name in NAMES {
                assert!(!lower.contains(name), "{owner} names {name}: {text}");
            }
        }
    }

    /// Every read-only tool advertises its `structuredContent` shape as
    /// `outputSchema`; write tools omit it.
    #[test]
    fn read_only_tools_advertise_output_schema() {
        for tool in registry() {
            let hints = hints_for(tool.name)
                .unwrap_or_else(|| panic!("{} has no annotation hints", tool.name));
            if hints.read_only {
                let schema = tool
                    .output_schema
                    .as_ref()
                    .unwrap_or_else(|| panic!("{} is read-only without outputSchema", tool.name));
                assert_eq!(schema.get("type").and_then(Value::as_str), Some("object"));
                assert!(
                    schema
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|p| !p.is_empty()),
                    "{} outputSchema has no properties",
                    tool.name
                );
            } else {
                assert!(
                    tool.output_schema.is_none(),
                    "{} is a write tool but carries outputSchema",
                    tool.name
                );
            }
        }
    }

    /// Commerce guidelines (owner decision D2): no tool description
    /// advertises a price, a discount, a promotion, a checkout or a coupon.
    /// "Pro feature" statements stay allowed.
    #[test]
    fn no_description_promotes_commerce() {
        for tool in registry() {
            let text = tool.description.to_lowercase();
            for banned in ["$", "checkout", "discount", "launch price", "coupon"] {
                assert!(
                    !text.contains(banned),
                    "{} description mentions {banned:?}: {}",
                    tool.name,
                    tool.description
                );
            }
        }
    }
}

#[cfg(test)]
mod stack_tests {
    use super::*;

    /// The app-creation path mandates the stack mechanically, not just in
    /// prose: the server instructions, `create_app`'s own description and
    /// its input schema must name ilha, @ilha/ui-sdk and coatx, so a client
    /// that reads only `initialize` or `tools/list` still learns the
    /// mandate.
    #[test]
    fn create_app_description_mandates_the_stack() {
        for required in ["ilha", "@ilha/ui-sdk", "coatx"] {
            assert!(
                crate::mcp::INSTRUCTIONS.contains(required),
                "server instructions lack {required:?}: {}",
                crate::mcp::INSTRUCTIONS
            );
        }
        let tool = registry()
            .into_iter()
            .find(|tool| tool.name == "create_app")
            .expect("create_app is registered");
        for required in ["ilha", "@ilha/ui-sdk", "coatx"] {
            assert!(
                tool.description.contains(required),
                "create_app description lacks {required:?}: {}",
                tool.description
            );
            assert!(
                tool.input_schema.to_string().contains(required),
                "create_app input schema lacks {required:?}: {}",
                tool.input_schema
            );
        }
    }
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    /// Every tool has a decision, no tool is both read-only and
    /// destructive, untrusted tools never change state, and the pinned
    /// destructive set matches the handlers' actual effects.
    #[test]
    fn every_tool_is_classified_and_the_destructive_set_is_pinned() {
        for tool in registry() {
            let hints = hints_for(tool.name)
                .unwrap_or_else(|| panic!("{} has no annotation hints", tool.name));
            assert!(
                !(hints.read_only && hints.destructive),
                "{} can't be both read-only and destructive",
                tool.name
            );
            let destructive = matches!(
                tool.name,
                "revoke_access"
                    | "delete_app"
                    | "set_collaborators"
                    | "configure_app"
                    | "set_domain"
                    | "set_secret"
                    | "restore_backup"
                    | "commit"
                    | "ship"
                    | "rollback"
                    | "preview"
                    | "add_example"
                    | "studio_exec"
            );
            assert_eq!(hints.destructive, destructive, "{}", tool.name);
            // Untrusted tools return app content; they must never change
            // state — except `studio_exec`, which executes code against
            // Studio (destructive by design) while its results still carry
            // project text under the §8.4 notice.
            if tool.untrusted {
                assert!(
                    hints.read_only || tool.name == "studio_exec",
                    "{} is untrusted but not read-only",
                    tool.name
                );
            }
        }
        assert!(hints_for("list_apps").is_some_and(|h| h.read_only));
        // Every restore takes a fresh backup first, so a retry is never a
        // no-op: destructive but not idempotent.
        assert!(hints_for("restore_backup").is_some_and(|h| h.destructive && !h.idempotent));
        assert_eq!(title_of("create_app"), "Create app");
    }

    /// The classes pinned by what a caller would notice: a live deploy is
    /// open-world and destructive (except `create_app`, which adds an app
    /// rather than replacing one), every `delete_`/`remove_`/`revoke_`/
    /// `unset_`/`discard_` tool is destructive, `configure_app` replaces
    /// the gate, visibility and name in one call, and a read-only tool
    /// never claims an effect.
    #[test]
    fn hints_follow_the_handlers_effects() {
        // These can deploy live code; the owner's site changes.
        for name in [
            "commit",
            "ship",
            "rollback",
            "preview",
            "add_example",
            "create_app",
        ] {
            let hints = hints_for(name).unwrap_or_else(|| panic!("{name} is unclassified"));
            assert!(!hints.read_only, "{name} deploys but reads as read-only");
            assert!(hints.open_world, "{name} deploys but reads as closed-world");
            if name == "create_app" {
                // A new app overwrites nothing.
                assert!(!hints.destructive, "create_app adds an app");
            } else {
                assert!(hints.destructive, "{name} replaces what is live");
            }
        }
        for tool in registry() {
            let hints =
                hints_for(tool.name).unwrap_or_else(|| panic!("{} unclassified", tool.name));
            if tool.name.starts_with("delete_")
                || tool.name.starts_with("remove_")
                || tool.name.starts_with("revoke_")
                || tool.name.starts_with("unset_")
                || tool.name.starts_with("discard_")
            {
                assert!(hints.destructive, "{} removes something", tool.name);
            }
            if hints.read_only {
                assert!(
                    !hints.destructive,
                    "{} is read-only and destructive",
                    tool.name
                );
                assert!(
                    !hints.open_world,
                    "{} is read-only and open-world",
                    tool.name
                );
            }
        }
        // The audit's example: a silent `set_secret` would let injected text
        // swap a Stripe key without the human ever seeing a prompt.
        assert!(hints_for("set_secret").is_some_and(|h| h.destructive && !h.read_only));
        // `configure_app` replaces the visitor gate, the public visibility
        // and the name in one call, so it is open-world as well as
        // destructive.
        assert!(hints_for("configure_app").is_some_and(|h| h.destructive && h.open_world));
        // `set_domain` retires the old custom hostname and serves the app
        // at the new one.
        assert!(hints_for("set_domain").is_some_and(|h| h.destructive && h.open_world));
        // `set_collaborators` ends access for the removed and invites the
        // added by email outside the account: destructive and open-world.
        assert!(hints_for("set_collaborators").is_some_and(|h| h.destructive && h.open_world));
    }
}
