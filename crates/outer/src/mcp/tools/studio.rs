//! The `studio_exec` code-mode tool: run the agent's JavaScript in a
//! walled-off runner container and perform its `await studio.<name>(...)`
//! calls against Studio.
//!
//! One MCP call is one run: Outer dials the runner over a WebSocket, the
//! program runs there (no network, no secrets), and every studio call
//! comes back over the socket for Outer to perform against Studio's
//! `POST <endpoint>/agent` with the caller's account id. The program only
//! ever sees JSON values; screenshots reach the agent as image blocks.
//! Dropping the call (the MCP client disconnecting) drops the run: every
//! in-flight Studio request and the runner socket die with it, and the
//! runner stops the program on the close.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::timeout;

use super::{authed, frame_untrusted, internal, Ctx, UNTRUSTED_NOTICE};
use crate::mcp::error::ToolError;

/// The tool input: the agent's whole program as plain JavaScript.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StudioExecInput {
    /// Plain JavaScript, up to 64 KiB. Either statements with `return` or
    /// one `async () => {...}` arrow function; `await studio.<name>(...)`
    /// performs that Studio call and answers its value.
    pub code: String,
}

/// The tool description, served only to allowed callers (see
/// [`super::studio_visible`]). Stays under 2,000 characters: some clients
/// cut longer copy.
pub const DESCRIPTION: &str = "Run plain JavaScript against Outer Studio and change the canvas from code. One artboard is one file default-exporting an Ilha component, with a size; an address makes it a page, a length in ms makes it a video sequence. Await the studio calls; they run concurrently under Promise.all. studio.projects() -> [{id, name, updatedAt}]; studio.createProject(name) -> {id, name}; studio.canvas(project) -> {artboards: [{id, name, file, x, y, width, height, path, duration}], connections, open: [{author, artboard}]} (read before editing; open is the live editor tabs); studio.files(project) -> string[]; studio.read(project, file) -> string; studio.write(project, file, text) -> {file} (a new file; refuses an existing one); studio.edit(project, file, old, new) -> {file} (old occurs exactly once, empty old appends; a mismatch refuses with the closest text; an edit that stops parsing is refused unless the file already fails to parse); studio.update(project, ops) -> {artboards: number} (ops: {op:\"add\", id, file, width, height, x?, y?, name?, path?, duration?} | {op:\"move\", id, x, y} | {op:\"resize\", id, width, height} | {op:\"rename\", id, name} | {op:\"remove\", id}; applied atomically); studio.screenshot(project) -> {missing: string[]} (at most 4 per run; check your work with it after edits, not for reading source; the PNGs arrive as image blocks). Example: const ps = await studio.projects(); const c = await studio.canvas(ps[0].id); return c.artboards.length; Another account's or an unknown project answers \"unknown project <id>\". At most 50 Studio calls a run; 30 s wall clock, 200 ms CPU; keep the result small. Plain JavaScript only: no imports, no fetch. The long version: docs {topic: \"studio\"}.";

/// The studio calls the runner may name, in protocol order. The runner
/// only ever forwards these; anything else fails the run.
pub const STUDIO_CALLS: &[&str] = &[
    "projects",
    "createProject",
    "canvas",
    "files",
    "read",
    "write",
    "edit",
    "update",
    "screenshot",
];

/// The agent program's CPU budget per run, in milliseconds.
pub const RUN_CPU_MS: u32 = 200;
/// The whole run's wall-clock budget, in seconds.
pub const RUN_WALL_SECS: u64 = 30;
/// The most Studio calls one program may make.
pub const MAX_STUDIO_CALLS: usize = 50;
/// The most screenshots one program may take.
pub const MAX_SCREENSHOTS: usize = 4;
/// The program text cap, in bytes.
pub const MAX_CODE_BYTES: usize = 64 * 1024;
/// What the result plus logs may weigh together, in bytes.
pub const MAX_RESULT_BYTES: usize = 256 * 1024;
/// One runner message or frame past this is hostile, never a program: the
/// runner's own answers stay far below it. Enforced by the socket config
/// while reading, so oversize input fails the connection itself.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Studio's HTTP answer is cut off past this many bytes while reading it,
/// not after: PNGs ride in that body.
pub const MAX_STUDIO_BYTES: usize = 16 * 1024 * 1024;
/// The most studio calls answered-but-open at once; past it the runner is
/// misbehaving and the run fails.
pub const MAX_IN_FLIGHT: usize = 32;

/// The program's shape, parsed by Outer before dialing and sent to the
/// runner, which builds exactly this module for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Expression,
    Statements,
}

impl Form {
    fn wire(self) -> &'static str {
        match self {
            Form::Expression => "expression",
            Form::Statements => "statements",
        }
    }
}

/// Positional arity of each studio call. A mismatch is the program's bug:
/// the call is refused to the program, and the run continues.
fn arity(name: &str) -> usize {
    match name {
        "projects" => 0,
        "createProject" | "canvas" | "files" | "screenshot" => 1,
        "read" | "update" => 2,
        "write" => 3,
        "edit" => 4,
        _ => usize::MAX,
    }
}

/// Which shape the runner will run: expressions first (a bare value or a
/// whole-program arrow), else statements. Anything else is the program's
/// bug, refused before any socket opens, with the real parser error: the
/// runner's loader reports only a flat refusal. Both wraps keep the
/// agent's first line on file line 1, so loader line numbers match.
fn check_program(code: &str) -> Result<Form, ToolError> {
    use oxc_allocator::Allocator;
    use oxc_span::SourceType;
    let source_type = SourceType::mjs();
    let wrapped_expr = format!("(async (studio) => ({code}\n))");
    let allocator = Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, &wrapped_expr, source_type).parse();
    if parsed.diagnostics.is_empty() {
        return Ok(Form::Expression);
    }
    // The statements wrapper sits on the agent's first line, exactly as
    // the runner builds it.
    let wrapped_body = format!("export default async (studio) => {{{code}\n}}");
    let allocator = Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, &wrapped_body, source_type).parse();
    if parsed.diagnostics.is_empty() {
        return Ok(Form::Statements);
    }
    let (line, message) = first_diagnostic(&wrapped_body, &parsed.diagnostics);
    Err(ToolError::invalid_argument(format!(
        "the program does not parse (line {line}): {message}",
    )))
}

/// The first parser diagnostic as a 1-based line plus a short message.
fn first_diagnostic(source: &str, diagnostics: &[oxc_diagnostics::OxcDiagnostic]) -> (u32, String) {
    let Some(first) = diagnostics.first() else {
        return (1, "invalid JavaScript".to_string());
    };
    let mut line = 1u32;
    if let Some(label) = first.labels.first() {
        let offset = label.offset() as usize;
        line = source[..offset.min(source.len())]
            .bytes()
            .filter(|b| *b == b'\n')
            .count() as u32
            + 1;
    }
    let message: String = first.message.to_string().chars().take(300).collect();
    (line, message)
}

/// One studio call the program made, in order, for the result's `calls`.
#[derive(Debug, Clone)]
struct CallRecord {
    name: String,
    ok: bool,
}

/// A screenshot the run took: the program sees only `missing` (answered
/// inline), the agent sees the PNG as an image block.
struct Shot {
    png_base64: String,
}

/// What one `POST <endpoint>/agent` came back with.
enum StudioAnswer {
    /// Studio answered 200 with `{"value": …}`.
    Value(Value),
    /// Studio answered 200 with `{"error": …}`: the program's bug (an
    /// unknown project, a refused edit), relayed to the program.
    Program(String),
}

/// Why a Studio call aborted the whole run.
enum StudioFault {
    /// The connection failed twice, or Studio answered 5xx: try later.
    Unreachable,
    /// Studio answered 429: back off for the given seconds.
    RateLimited(u64),
    /// Studio answered 401/400/404 or garbage: our side is misconfigured.
    Misconfigured(String),
}

/// True when the caller may see and call `studio_exec`: Studio fully
/// configured and the account allowed. Everyone else gets the unknown-tool
/// answer, exactly like a tool that does not exist.
pub fn studio_visible(config: &crate::config::StudioExecConfig, account_id: Option<&str>) -> bool {
    let Some(account_id) = account_id else {
        return false;
    };
    config.configured() && config.studio_allowed(account_id)
}

pub async fn studio_exec(input: StudioExecInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let principal = authed(ctx)?;
    let account_id = principal.account_id.clone();
    if !studio_visible(&ctx.state.studio.config, Some(&account_id)) {
        // Unreachable through the handler (which answers unknown-tool
        // before dispatch), but a second gate in case dispatch is ever
        // reached another way: hidden means hidden.
        return Err(ToolError::not_found("unknown tool \"studio_exec\""));
    }
    if input.code.len() > MAX_CODE_BYTES {
        return Err(ToolError::invalid_argument(
            "studio_exec `code` is over the 64 KiB cap; send a smaller program",
        ));
    }
    let form = check_program(&input.code)?;
    // One run at a time per account, four overall: anything busier is the
    // caller's retry, answered retryably.
    let _permits = ctx
        .state
        .studio
        .try_run(&account_id)
        .map_err(|message| ToolError::rate_limited(message, 60))?;
    let outcome = timeout(Duration::from_secs(RUN_WALL_SECS), run(
        &ctx.state.studio.config,
        &account_id,
        &input.code,
        form,
    ))
    .await
    .map_err(|_| {
        ToolError::internal(format!(
            "studio_exec took over {RUN_WALL_SECS} s and was stopped; try a smaller program, or try again in a minute"
        ))
    })??;
    Ok(outcome)
}

/// The whole run: dial, drive, finalize. Dropping this future (the MCP
/// client disconnecting) drops every in-flight Studio request and the
/// runner socket with it; the runner stops the program on the close.
async fn run(
    config: &crate::config::StudioExecConfig,
    account_id: &str,
    code: &str,
    form: Form,
) -> Result<Value, ToolError> {
    use tokio_tungstenite::tungstenite::Message;
    let started = std::time::Instant::now();
    // Only reachable through `studio_exec`, which refuses hidden callers
    // first: every piece below is set.
    let endpoint = config
        .endpoint
        .clone()
        .expect("studio_exec runs only when configured (see studio_visible)");
    let runner_url = config
        .runner
        .clone()
        .expect("studio_exec runs only when configured (see studio_visible)");
    // One message or frame past this is hostile, never a program: the
    // runner's own answers stay far below it.
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let (socket, _) = timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async_with_config(&runner_url, Some(ws_config), false),
    )
    .await
    .map_err(|_| {
        ToolError::internal("the code runner is unreachable; nothing ran — try again in a minute")
    })
    .and_then(|r| {
        r.map_err(|_| {
            ToolError::internal(
                "the code runner is unreachable; nothing ran — try again in a minute",
            )
        })
    })?;
    let (mut sink, mut stream) = socket.split();
    sink.send(Message::text(
        serde_json::json!({"code": code, "cpuMs": RUN_CPU_MS, "form": form.wire()}).to_string(),
    ))
    .await
    .map_err(|_| {
        ToolError::internal("the code runner went away; nothing ran — try again in a minute")
    })?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(internal)?;
    let run_id: String = format!("{:032x}", rand::random::<u128>());
    let mut call_seq: u64 = 0;
    let mut calls: Vec<CallRecord> = Vec::new();
    let mut shots: Vec<Shot> = Vec::new();
    let mut screenshots: usize = 0;
    let mut seen_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Calls the program started: answered ones are carried out, open ones
    // hang when the runner dies. Futures stay in this future (never
    // spawned) so a dropped call drops them too.
    #[allow(clippy::type_complexity)]
    let mut pending: futures::stream::FuturesUnordered<
        futures::future::BoxFuture<'_, (u64, String, Result<StudioAnswer, StudioFault>, usize)>,
    > = futures::stream::FuturesUnordered::new();
    let mut done: Option<Value> = None;
    let abort = |calls: &[CallRecord], pending_names: &[String], detail: &str| {
        let mut carried: Vec<&str> = calls
            .iter()
            .filter(|c| c.ok)
            .map(|c| c.name.as_str())
            .collect();
        carried.dedup();
        ToolError::internal(format!(
            "{detail}; Studio calls already carried out: [{}]; left hanging: [{}] — retry the run, keyed writes land once",
            carried.join(", "),
            pending_names.join(", "),
        ))
    };
    loop {
        if done.is_some() && pending.is_empty() {
            break;
        }
        tokio::select! {
            biased;
            message = stream.next(), if done.is_none() => {
                let Some(message) = message else {
                    let pending_names: Vec<String> = calls
                        .iter()
                        .filter(|c| !c.ok)
                        .map(|c| c.name.clone())
                        .collect();
                    return Err(abort(&calls, &pending_names, "the code runner died mid-run"));
                };
                let message = message.map_err(|err| {
                    // An oversize frame is hostile, never a program; any
                    // other socket failure means the runner died.
                    if matches!(
                        err,
                        tokio_tungstenite::tungstenite::Error::Capacity(_)
                    ) {
                        abort(&calls, &[], "the code runner answered garbage")
                    } else {
                        abort(&calls, &[], "the code runner died mid-run")
                    }
                })?;
                let text = match message {
                    Message::Text(text) => text,
                    // Our own runner only ever sends text: a close means
                    // it died, anything else is hostile garbage.
                    Message::Close(_) => {
                        return Err(abort(&calls, &[], "the code runner died mid-run"));
                    }
                    _ => return Err(abort(&calls, &[], "the code runner answered garbage")),
                };
                let value: Value = serde_json::from_str(&text).map_err(|_| {
                    abort(&calls, &[], "the code runner answered garbage")
                })?;
                if let Some(answer) = value.get("done") {
                    done = Some(validate_done(answer).map_err(|detail| {
                        abort(&calls, &[], detail)
                    })?);
                    continue;
                }
                let (id, name, args) = validate_call(&value, &mut seen_ids).map_err(|detail| {
                    abort(&calls, &[], detail)
                })?;
                if args.len() != arity(&name) {
                    // The program called with the wrong arity: refuse this
                    // call to the program with the shape, and continue the
                    // run. Our own runner forwards the program's arguments
                    // untouched, so a mismatch is always the program's bug.
                    let reply = json!({"id": id, "error": arity_error(&name)});
                    calls.push(CallRecord { name, ok: false });
                    sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                        abort(&calls, &[], "the code runner died mid-run")
                    })?;
                    continue;
                }
                if name == "update" && !args[1].is_array() {
                    let reply = json!({"id": id, "error": arity_error(&name)});
                    calls.push(CallRecord { name, ok: false });
                    sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                        abort(&calls, &[], "the code runner died mid-run")
                    })?;
                    continue;
                }
                if pending.len() >= MAX_IN_FLIGHT {
                    return Err(abort(&calls, &[], "the code runner answered garbage"));
                }
                if calls.len() >= MAX_STUDIO_CALLS {
                    let reply = json!({"id": id, "error": format!("at most {MAX_STUDIO_CALLS} studio calls per run")});
                    calls.push(CallRecord { name, ok: false });
                    sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                        abort(&calls, &[], "the code runner died mid-run")
                    })?;
                    continue;
                }
                if name == "screenshot" {
                    if screenshots >= MAX_SCREENSHOTS {
                        let reply = json!({"id": id, "error": format!("screenshot is limited to {MAX_SCREENSHOTS} per run; check the PNGs you already have")});
                        calls.push(CallRecord { name, ok: false });
                        sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                            abort(&calls, &[], "the code runner died mid-run")
                        })?;
                        continue;
                    }
                    screenshots += 1;
                }
                call_seq += 1;
                let key = format!("{run_id}/{call_seq}");
                // A retry must never start after the run's own wall clock
                // is up: past this point the timeout owns the outcome.
                let retry = started.elapsed() < Duration::from_secs(RUN_WALL_SECS - 5);
                let target = StudioTarget {
                    http: &http,
                    endpoint: &endpoint,
                    secret: config.secret.as_deref().unwrap_or_default(),
                    origin: config.origin.as_deref().unwrap_or_default(),
                    account_id,
                    retry,
                };
                let arg_values = args.clone();
                let method = name.clone();
                calls.push(CallRecord { name: name.clone(), ok: false });
                let call_index = calls.len() - 1;
                pending.push(Box::pin(async move {
                    let answer = perform_call(&target, &method, &arg_values, &key).await;
                    (id, method, answer, call_index)
                }) as futures::future::BoxFuture<'_, _>);
            }
            Some((id, method, answer, call_index)) = pending.next(), if !pending.is_empty() => {
                match answer {
                    Ok(StudioAnswer::Value(value)) => {
                        calls[call_index].ok = true;
                        if method == "screenshot" {
                            match split_shot(&value) {
                                Ok((png_base64, missing)) => {
                                    shots.push(Shot { png_base64 });
                                    let reply = json!({"id": id, "value": {"missing": missing}});
                                    sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                                        abort(&calls, &[], "the code runner died mid-run")
                                    })?;
                                }
                                Err(detail) => {
                                    let reply = json!({"id": id, "error": detail});
                                    sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                                        abort(&calls, &[], "the code runner died mid-run")
                                    })?;
                                }
                            }
                        } else {
                            let reply = json!({"id": id, "value": value});
                            sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                                abort(&calls, &[], "the code runner died mid-run")
                            })?;
                        }
                    }
                    Ok(StudioAnswer::Program(message)) => {
                        let reply = json!({"id": id, "error": message});
                        sink.send(Message::text(reply.to_string())).await.map_err(|_| {
                            abort(&calls, &[], "the code runner died mid-run")
                        })?;
                    }
                    Err(fault) => {
                        let hanging: Vec<String> = calls
                            .iter()
                            .filter(|c| !c.ok)
                            .map(|c| c.name.clone())
                            .collect();
                        return Err(match fault {
                            StudioFault::Unreachable => abort(
                                &calls,
                                &hanging,
                                "Studio went away mid-run",
                            ),
                            StudioFault::RateLimited(secs) => ToolError::rate_limited(
                                format!("Studio is rate-limiting Outer right now; try again in {secs}s"),
                                secs,
                            ),
                            StudioFault::Misconfigured(detail) => ToolError::internal(format!(
                                "Studio refused Outer's call ({detail}); the operator must fix the Studio wiring"
                            )),
                        });
                    }
                }
            }
        }
    }
    finalize(done.unwrap_or(Value::Null), calls, shots)
}

/// The runner's `{id, name, args}` studio call, validated as hostile: only
/// the contract's names, an integer id Outer has not seen, and an argument
/// array of the call's arity.
fn validate_call(
    value: &Value,
    seen_ids: &mut std::collections::HashSet<u64>,
) -> Result<(u64, String, Vec<Value>), &'static str> {
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .ok_or("the code runner answered garbage")?;
    if !seen_ids.insert(id) {
        return Err("the code runner answered garbage");
    }
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .ok_or("the code runner answered garbage")?;
    if !STUDIO_CALLS.contains(&name) {
        return Err("the code runner answered garbage");
    }
    let args = value
        .get("args")
        .and_then(Value::as_array)
        .ok_or("the code runner answered garbage")?;
    Ok((id, name.to_string(), args.clone()))
}

/// Map an arity refusal into the program's reply error.
fn arity_error(name: &str) -> String {
    let params = match name {
        "projects" => "no arguments",
        "createProject" => "(name)",
        "canvas" | "files" | "screenshot" => "(project)",
        "read" => "(project, file)",
        "update" => "(project, ops)",
        "write" => "(project, file, text)",
        "edit" => "(project, file, old, new)",
        _ => "(...)",
    };
    format!("studio.{name} takes {params}")
}

/// The runner's `{done: …}` answer, validated as hostile.
fn validate_done(answer: &Value) -> Result<Value, &'static str> {
    let done = answer
        .as_object()
        .ok_or("the code runner answered garbage")?;
    let has_value = done.contains_key("value");
    let has_error = done.contains_key("error");
    if has_value == has_error {
        return Err("the code runner answered garbage");
    }
    if let Some(error) = done.get("error") {
        if !error.is_string() {
            return Err("the code runner answered garbage");
        }
    }
    let logs = done
        .get("logs")
        .and_then(Value::as_array)
        .ok_or("the code runner answered garbage")?;
    if logs.len() > 2000 {
        return Err("the code runner answered garbage");
    }
    for line in logs {
        let text = line.as_str().ok_or("the code runner answered garbage")?;
        if text.len() > 8192 {
            return Err("the code runner answered garbage");
        }
    }
    Ok(Value::Object(done.clone()))
}

/// Split Studio's screenshot answer into the PNG (kept by Outer) and the
/// `missing` list (seen by the program). Anything else is a Studio fault.
fn split_shot(value: &Value) -> Result<(String, Value), String> {
    use base64::Engine as _;
    let png = value
        .get("png")
        .and_then(Value::as_str)
        .ok_or_else(|| "Studio's screenshot carried no PNG; try again".to_string())?;
    if png.len() > 12 * 1024 * 1024 {
        return Err("Studio's screenshot is over the 12 MiB cap; try again".to_string());
    }
    base64::engine::general_purpose::STANDARD
        .decode(png)
        .map_err(|_| "Studio's screenshot is not valid PNG data; try again".to_string())?;
    let missing = value.get("missing").cloned().unwrap_or(Value::Null);
    Ok((png.to_string(), missing))
}

/// What one `POST <endpoint>/agent` needs beyond the call itself.
struct StudioTarget<'a> {
    http: &'a reqwest::Client,
    endpoint: &'a str,
    secret: &'a str,
    origin: &'a str,
    account_id: &'a str,
    /// A repeat may still start: false once the run's wall clock is up.
    retry: bool,
}

/// One `POST <endpoint>/agent`, with one retry under the same idempotency
/// key: on any transport failure (including a reset mid-answer) and on
/// 502/503, after a beat for a blip to clear. The key makes the repeat
/// safe; anything else fails the run outright.
async fn perform_call(
    target: &StudioTarget<'_>,
    name: &str,
    args: &[Value],
    key: &str,
) -> Result<StudioAnswer, StudioFault> {
    let url = format!("{}/agent", target.endpoint);
    let host = host_of(target.origin)
        .ok_or_else(|| StudioFault::Misconfigured("bad studio origin".to_string()))?;
    let body = json!({"account_id": target.account_id, "name": name, "args": args, "key": key});
    for attempt in 0..2 {
        let retry = target.retry && attempt == 0;
        let sent = target
            .http
            .post(&url)
            .header("host", &host)
            .bearer_auth(target.secret)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(_) if retry => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            Err(_) => return Err(StudioFault::Unreachable),
        };
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(60)
                .clamp(1, 3600);
            return Err(StudioFault::RateLimited(retry_after));
        }
        if status == reqwest::StatusCode::BAD_GATEWAY
            || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        {
            if retry {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            return Err(StudioFault::Unreachable);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(StudioFault::Misconfigured("wrong secret (401)".to_string()));
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(StudioFault::Misconfigured("unknown path (404)".to_string()));
        }
        if status.is_server_error() {
            return Err(StudioFault::Unreachable);
        }
        if !status.is_success() {
            return Err(StudioFault::Misconfigured(format!("status {status}")));
        }
        // Cap Studio's answer while reading it, not after: PNGs ride in
        // this body and a runaway must not balloon the run.
        let mut raw: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| StudioFault::Unreachable)?;
            if raw.len() + chunk.len() > MAX_STUDIO_BYTES {
                return Err(StudioFault::Misconfigured(format!(
                    "Studio's answer is over the {} byte cap",
                    MAX_STUDIO_BYTES
                )));
            }
            raw.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&raw).map_err(|_| StudioFault::Unreachable)?;
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            return Ok(StudioAnswer::Program(error.to_string()));
        }
        if value.get("value").is_some() {
            return Ok(StudioAnswer::Value(value["value"].clone()));
        }
        return Err(StudioFault::Misconfigured("malformed answer".to_string()));
    }
    Err(StudioFault::Unreachable)
}

/// The `Host` header Outer sends Studio: the origin's host, so the
/// loopback endpoint still routes to the right tenant.
fn host_of(origin: &str) -> Option<String> {
    let url = url::Url::parse(origin).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

/// Assemble the MCP result: a text block with pretty `{result, logs}`,
/// one image block per screenshot, and framed `structuredContent`. A
/// program error is `isError` with the message, the logs and the calls.
fn finalize(done: Value, calls: Vec<CallRecord>, shots: Vec<Shot>) -> Result<Value, ToolError> {
    let logs: Vec<String> = done
        .get("logs")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let call_list: Vec<Value> = calls
        .iter()
        .map(|c| json!({"name": c.name, "ok": c.ok}))
        .collect();
    if let Some(error) = done.get("error").and_then(Value::as_str) {
        let mut text = error.to_string();
        if !logs.is_empty() {
            text.push_str("\nlogs:\n");
            text.push_str(&logs.join("\n"));
        }
        return Err(ToolError::new("invalid_argument", text)
            .with_extra("logs", json!(logs))
            .with_extra("calls", json!(call_list)));
    }
    let result = done.get("value").cloned().unwrap_or(Value::Null);
    let pretty = serde_json::to_string_pretty(&json!({"result": result, "logs": logs}))
        .unwrap_or_else(|_| "{}".to_string());
    if pretty.len() > MAX_RESULT_BYTES {
        return Err(ToolError::new(
            "invalid_argument",
            format!(
                "the result plus logs are {} bytes, over the {} byte cap; return less",
                pretty.len(),
                MAX_RESULT_BYTES,
            ),
        )
        .with_extra("calls", json!(call_list)));
    }
    let summary = format!(
        "studio run: {} studio call{}",
        calls.len(),
        if calls.len() == 1 { "" } else { "s" },
    );
    let mut content = vec![
        json!({"type": "text", "text": summary}),
        json!({"type": "text", "text": format!("{UNTRUSTED_NOTICE}\n\n{pretty}")}),
    ];
    for shot in &shots {
        content.push(json!({
            "type": "image",
            "data": shot.png_base64,
            "mimeType": "image/png",
        }));
    }
    Ok(json!({
        "content": content,
        "structuredContent": frame_untrusted(json!({
            "result": result,
            "logs": logs,
            "calls": call_list,
        })),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::response::IntoResponse;

    const SECRET: &str = "test-studio-secret-0123456789abcdef";

    /// One scripted runner step after the opening `{code, cpuMs}`.
    enum RunnerStep {
        /// Send one studio call to Outer, in order.
        Call { name: &'static str, args: Value },
        /// Send one raw binary frame (never valid here).
        Binary(Vec<u8>),
        /// Send the final answer and close.
        Done(Value),
        /// Close without answering.
        Hangup,
    }

    /// What a fake runner run observed: the opening message plus every
    /// reply Outer sent back.
    struct RunnerLog {
        first: Value,
        replies: Vec<Value>,
    }

    /// A fake runner: one connection, a fixed script, then close. Returns
    /// its ws URL plus the run's log.
    async fn fake_runner(script: Vec<RunnerStep>) -> (String, tokio::task::JoinHandle<RunnerLog>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut sink, mut stream) = socket.split();
            let first: Value = {
                use tokio_tungstenite::tungstenite::Message;
                let message = stream.next().await.unwrap().unwrap();
                let Message::Text(text) = message else {
                    panic!("runner opening was not text");
                };
                serde_json::from_str(&text).unwrap()
            };
            let mut id: u64 = 0;
            let mut replies = Vec::new();
            for step in script {
                match step {
                    RunnerStep::Binary(bytes) => {
                        use tokio_tungstenite::tungstenite::Message;
                        sink.send(Message::Binary(bytes.into())).await.unwrap();
                    }
                    RunnerStep::Call { name, args } => {
                        id += 1;
                        use tokio_tungstenite::tungstenite::Message;
                        sink.send(Message::text(
                            json!({"id": id, "name": name, "args": args}).to_string(),
                        ))
                        .await
                        .unwrap();
                        let message = stream.next().await.unwrap().unwrap();
                        let Message::Text(text) = message else {
                            panic!("runner reply was not text");
                        };
                        replies.push(serde_json::from_str(&text).unwrap());
                    }
                    RunnerStep::Done(done) => {
                        use tokio_tungstenite::tungstenite::Message;
                        sink.send(Message::text(json!({"done": done}).to_string()))
                            .await
                            .unwrap();
                    }
                    RunnerStep::Hangup => {
                        use tokio_tungstenite::tungstenite::Message;
                        sink.send(Message::Close(None)).await.ok();
                    }
                }
            }
            RunnerLog { first, replies }
        });
        (url, handle)
    }

    /// One scripted Studio answer for the next `POST /agent`.
    #[derive(Debug)]
    enum StudioReply {
        Value(Value),
        Error(String),
        Status(u16),
        RateLimited(u64),
    }

    /// What the fake Studio saw per call.
    #[derive(Debug)]
    struct SeenCall {
        account_id: String,
        name: String,
        args: Value,
        key: String,
        host: String,
    }

    /// A fake Studio: scripted answers in order, recording every call. The
    /// origin stays `http://studio.example` while the endpoint is
    /// loopback, so the Host assertion is meaningful.
    async fn fake_studio(script: Vec<StudioReply>) -> (String, Arc<Mutex<Vec<SeenCall>>>) {
        let script = Arc::new(Mutex::new(script.into_iter().collect::<Vec<_>>()));
        let seen: Arc<Mutex<Vec<SeenCall>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_handler = seen.clone();
        let app = axum::Router::new().route(
            "/agent",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
                let script = script.clone();
                let seen = seen_handler.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    assert_eq!(auth, format!("Bearer {SECRET}"), "wrong studio secret");
                    let host = headers
                        .get("host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let call: Value = serde_json::from_str(&body).unwrap();
                    seen.lock().unwrap().push(SeenCall {
                        account_id: call["account_id"].as_str().unwrap_or("").to_string(),
                        name: call["name"].as_str().unwrap_or("").to_string(),
                        args: call["args"].clone(),
                        key: call["key"].as_str().unwrap_or("").to_string(),
                        host,
                    });
                    let next = script.lock().unwrap().remove(0);
                    match next {
                        StudioReply::Value(value) => (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"value": value})),
                        )
                            .into_response(),
                        StudioReply::Error(message) => (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"error": message})),
                        )
                            .into_response(),
                        StudioReply::Status(status) => axum::http::StatusCode::from_u16(status)
                            .unwrap()
                            .into_response(),
                        StudioReply::RateLimited(secs) => (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [(axum::http::header::RETRY_AFTER, secs.to_string())],
                            axum::Json(json!({"error": "slow down"})),
                        )
                            .into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (url, seen)
    }

    fn exec_config(
        endpoint: &str,
        runner: &str,
        accounts: crate::config::StudioAllowlist,
    ) -> crate::config::StudioExecConfig {
        crate::config::StudioExecConfig {
            origin: Some("http://studio.example".to_string()),
            accounts,
            endpoint: Some(endpoint.to_string()),
            secret: Some(SECRET.to_string()),
            runner: Some(runner.to_string()),
        }
    }

    /// A state whose Studio wiring points at the fakes, plus ana's token
    /// and id. `allow` decides whether ana may use `studio_exec`.
    async fn state_with(
        endpoint: &str,
        runner: &str,
        allow: bool,
    ) -> (crate::mcp::McpState, String, String) {
        let pool = crate::db::open_ephemeral().await.unwrap();
        let (auth_cfg, _codes) = crate::auth::test_support::test_config();
        let auth_state = crate::auth::AuthState {
            pool: pool.clone(),
            config: auth_cfg,
        };
        let mut state = crate::mcp::McpState::for_tests(pool, auth_state);
        let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
            .await
            .unwrap();
        let accounts = if allow {
            crate::config::StudioAllowlist::Ids(vec![account_id.clone()])
        } else {
            crate::config::StudioAllowlist::Ids(vec!["someone-else".to_string()])
        };
        state.studio = crate::mcp::StudioExec::new(exec_config(endpoint, runner, accounts));
        let token = crate::auth::create_api_key(&state.pool, &account_id, None)
            .await
            .unwrap()
            .key;
        (state, token, account_id)
    }

    /// Run `studio_exec` through dispatch, returning the MCP result object
    /// (ok result or `isError`).
    async fn run_tool(state: &crate::mcp::McpState, token: &str, code: &str) -> Value {
        let principal = crate::auth::resolve_bearer(&state.pool, &state.auth.config, token)
            .await
            .unwrap();
        let ctx = Ctx {
            state,
            principal,
            client_ip: None,
        };
        match studio_exec(
            StudioExecInput {
                code: code.to_string(),
            },
            &ctx,
        )
        .await
        {
            Ok(ok) => ok,
            Err(err) => err.into_result(),
        }
    }

    #[test]
    fn description_fits_client_cut() {
        assert!(
            DESCRIPTION.len() <= 2000,
            "studio_exec description is {} bytes, over the 2,000 cut",
            DESCRIPTION.len()
        );
    }

    #[tokio::test]
    async fn check_program_names_the_form() {
        for code in [
            "return await studio.projects();",
            "const x = 1;",
            "throw new Error('boom');",
        ] {
            assert_eq!(check_program(code).unwrap(), Form::Statements, "{code}");
        }
        for code in [
            "async () => { return await studio.projects(); }",
            "async (studio) => { return 1; }",
            "1 + 2",
            "await studio.projects()",
        ] {
            assert_eq!(check_program(code).unwrap(), Form::Expression, "{code}");
        }
        let err = check_program("const x = (;").unwrap_err();
        assert_eq!(err.code, "invalid_argument");
        assert!(
            err.message.contains("does not parse"),
            "unclear: {}",
            err.message
        );
        assert!(err.message.contains("line 1"), "no line: {}", err.message);
    }

    #[tokio::test]
    async fn happy_path_runs_parallel_calls() {
        let (runner_url, runner) = fake_runner(vec![
            RunnerStep::Call {
                name: "projects",
                args: json!([]),
            },
            RunnerStep::Call {
                name: "read",
                args: json!(["p1", "a.tsx"]),
            },
            RunnerStep::Done(json!({"value": {"n": 2}, "logs": ["hi"]})),
        ])
        .await;
        let (studio_url, seen) = fake_studio(vec![
            StudioReply::Value(json!([{"id": "p1"}])),
            StudioReply::Value(json!("text")),
        ])
        .await;
        let (state, token, account_id) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        let structured = &out["structuredContent"];
        assert_eq!(structured["result"], json!({"n": 2}));
        assert_eq!(structured["logs"], json!(["hi"]));
        assert_eq!(
            structured["calls"],
            json!([{"name": "projects", "ok": true}, {"name": "read", "ok": true}]),
        );
        assert_eq!(
            structured["untrusted_notice"],
            json!(super::super::UNTRUSTED_NOTICE)
        );
        let text = &out["content"][1]["text"].as_str().unwrap();
        assert!(text.contains("\"n\": 2"), "no pretty result: {text}");
        // The runner opening carries the program, the CPU budget and the
        // parsed form.
        let log = runner.await.unwrap();
        assert_eq!(log.first["code"], json!("return 1;"));
        assert_eq!(log.first["cpuMs"], json!(RUN_CPU_MS));
        assert_eq!(log.first["form"], json!("statements"));
        assert_eq!(log.replies.len(), 2);
        // Every studio call carries the caller's account, and a key unique
        // per call so a retry lands once.
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].account_id, account_id);
        assert_eq!(seen[0].name, "projects");
        assert_eq!(seen[1].name, "read");
        assert_eq!(seen[1].args, json!(["p1", "a.tsx"]));
        assert!(!seen[0].key.is_empty() && seen[0].key != seen[1].key);
        // The loopback endpoint still routes by the origin's Host.
        assert_eq!(seen[0].host, "studio.example");
    }

    #[tokio::test]
    async fn program_error_carries_logs_and_calls() {
        let (runner_url, _) = fake_runner(vec![RunnerStep::Done(json!({
            "error": "Error: boom",
            "logs": ["l1", "l2"],
        }))])
        .await;
        let (studio_url, _) = fake_studio(vec![]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "throw new Error('boom');").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        let structured = &out["structuredContent"];
        assert_eq!(structured["error"], json!("invalid_argument"));
        assert!(structured["message"].as_str().unwrap().contains("boom"));
        assert!(structured["message"].as_str().unwrap().contains("l1"));
        assert_eq!(structured["logs"], json!(["l1", "l2"]));
        assert_eq!(structured["calls"], json!([]));
    }

    #[tokio::test]
    async fn hostile_runner_name_fails_run() {
        let (runner_url, _) = fake_runner(vec![RunnerStep::Call {
            name: "dropTable",
            args: json!([]),
        }])
        .await;
        let (studio_url, seen) = fake_studio(vec![]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert!(
            out["structuredContent"]["message"]
                .as_str()
                .unwrap()
                .contains("garbage"),
            "unclear: {out}"
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing may run");
    }

    #[tokio::test]
    async fn hostile_runner_done_shape_fails_run() {
        for done in [
            json!({"value": 1}),
            json!({"value": 1, "error": "x", "logs": []}),
            json!({"logs": []}),
            json!({"value": 1, "logs": [1]}),
        ] {
            let (runner_url, _) = fake_runner(vec![RunnerStep::Done(done)]).await;
            let (studio_url, _) = fake_studio(vec![]).await;
            let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
            let out = run_tool(&state, &token, "return 1;").await;
            assert_eq!(out.get("isError"), Some(&json!(true)), "accepted {out}");
        }
    }

    #[tokio::test]
    async fn oversize_code_never_dials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runner_url = format!("ws://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        let connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = connects.clone();
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let (studio_url, _) = fake_studio(vec![]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, &"x".repeat(MAX_CODE_BYTES + 1)).await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert!(out["structuredContent"]["message"]
            .as_str()
            .unwrap()
            .contains("64 KiB"));
        assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn fifty_first_call_refuses_to_the_program() {
        let mut script: Vec<RunnerStep> = (0..51)
            .map(|_| RunnerStep::Call {
                name: "projects",
                args: json!([]),
            })
            .collect();
        script.push(RunnerStep::Done(json!({"value": "ok", "logs": []})));
        let (runner_url, runner) = fake_runner(script).await;
        let script: Vec<StudioReply> = (0..50).map(|_| StudioReply::Value(json!([]))).collect();
        let (studio_url, seen) = fake_studio(script).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        assert_eq!(seen.lock().unwrap().len(), 50);
        let log = runner.await.unwrap();
        assert_eq!(log.replies.len(), 51);
        for reply in &log.replies[..50] {
            assert!(reply.get("value").is_some(), "early call refused: {reply}");
        }
        let last = &log.replies[50];
        assert!(
            last["error"].as_str().unwrap().contains("50"),
            "unclear: {last}"
        );
    }

    #[tokio::test]
    async fn fifth_screenshot_refuses_to_the_program() {
        let mut script: Vec<RunnerStep> = (0..5)
            .map(|_| RunnerStep::Call {
                name: "screenshot",
                args: json!(["p1"]),
            })
            .collect();
        script.push(RunnerStep::Done(json!({"value": "ok", "logs": []})));
        let (runner_url, runner) = fake_runner(script).await;
        let png = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"fakepng");
        let script: Vec<StudioReply> = (0..4)
            .map(|_| StudioReply::Value(json!({"png": png, "missing": []})))
            .collect();
        let (studio_url, seen) = fake_studio(script).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        assert_eq!(seen.lock().unwrap().len(), 4);
        let log = runner.await.unwrap();
        assert!(log.replies[4]["error"].as_str().unwrap().contains('4'));
        // The four PNGs ride back as image blocks; the program saw only
        // `{missing}` (asserted on the replies below).
        let images: Vec<&Value> = out["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "image")
            .collect();
        assert_eq!(images.len(), 4);
        assert_eq!(images[0]["mimeType"], json!("image/png"));
        assert_eq!(images[0]["data"], json!(png));
        for reply in log.replies.iter().take(4) {
            assert_eq!(reply["value"], json!({"missing": []}));
        }
    }

    #[tokio::test]
    async fn oversize_result_is_a_program_error() {
        let big = "x".repeat(MAX_RESULT_BYTES);
        let (runner_url, _) = fake_runner(vec![RunnerStep::Done(json!({
            "value": big,
            "logs": [],
        }))])
        .await;
        let (studio_url, _) = fake_studio(vec![]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert!(
            out["structuredContent"]["message"]
                .as_str()
                .unwrap()
                .contains("cap"),
            "unclear: {out}"
        );
    }

    #[tokio::test]
    async fn runner_dies_mid_run_names_carried_calls() {
        let (runner_url, _) = fake_runner(vec![
            RunnerStep::Call {
                name: "projects",
                args: json!([]),
            },
            RunnerStep::Hangup,
        ])
        .await;
        let (studio_url, _) = fake_studio(vec![StudioReply::Value(json!([]))]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        let message = out["structuredContent"]["message"].as_str().unwrap();
        assert!(message.contains("died"), "unclear: {message}");
        assert!(
            message.contains("projects"),
            "names nothing carried out: {message}"
        );
    }

    #[tokio::test]
    async fn binary_frame_from_runner_is_garbage() {
        let (runner_url, _) = fake_runner(vec![RunnerStep::Binary(vec![1, 2, 3])]).await;
        let (studio_url, _) = fake_studio(vec![]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert!(
            out["structuredContent"]["message"]
                .as_str()
                .unwrap()
                .contains("garbage"),
            "unclear: {out}"
        );
    }

    #[tokio::test]
    async fn expression_form_reaches_the_runner() {
        let (runner_url, runner) =
            fake_runner(vec![RunnerStep::Done(json!({"value": 3, "logs": []}))]).await;
        let (studio_url, _) = fake_studio(vec![]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "1 + 2").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        assert_eq!(out["structuredContent"]["result"], json!(3));
        let log = runner.await.unwrap();
        assert_eq!(log.first["form"], json!("expression"));
    }

    #[tokio::test]
    async fn studio_502_retries_once_with_same_key() {
        let (runner_url, _) = fake_runner(vec![
            RunnerStep::Call {
                name: "projects",
                args: json!([]),
            },
            RunnerStep::Done(json!({"value": "ok", "logs": []})),
        ])
        .await;
        let (studio_url, seen) = fake_studio(vec![
            StudioReply::Status(502),
            StudioReply::Value(json!([{"id": "p1"}])),
        ])
        .await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the 502 must be retried: {seen:?}");
        assert_eq!(seen[0].key, seen[1].key, "the retry must reuse the key");
    }

    #[tokio::test]
    async fn studio_call_retries_a_refused_connection() {
        // A port with nothing behind it: the first attempt refuses the
        // connection, the retry (after a beat) finds the server up.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let endpoint = format!("http://127.0.0.1:{port}");
        let (runner_url, _) = fake_runner(vec![
            RunnerStep::Call {
                name: "projects",
                args: json!([]),
            },
            RunnerStep::Done(json!({"value": "ok", "logs": []})),
        ])
        .await;
        let (state, token, _) = state_with(&endpoint, &runner_url, true).await;
        let seen: Arc<Mutex<Vec<SeenCall>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_handler = seen.clone();
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let app = axum::Router::new().route(
                "/agent",
                axum::routing::post(move |body: String| {
                    let seen = seen_handler.clone();
                    async move {
                        let call: Value = serde_json::from_str(&body).unwrap();
                        seen.lock().unwrap().push(SeenCall {
                            account_id: call["account_id"].as_str().unwrap_or("").to_string(),
                            name: call["name"].as_str().unwrap_or("").to_string(),
                            args: call["args"].clone(),
                            key: call["key"].as_str().unwrap_or("").to_string(),
                            host: String::new(),
                        });
                        axum::Json(json!({"value": []})).into_response()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
                .await
                .unwrap();
            axum::serve(listener, app).await.ok();
        });
        let out = run_tool(&state, &token, "return 1;").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "expected exactly the retry to land: {seen:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn unreachable_studio_fails_naming_nothing_carried_out() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let endpoint = format!("http://127.0.0.1:{port}");
        let (runner_url, _) = fake_runner(vec![
            RunnerStep::Call {
                name: "projects",
                args: json!([]),
            },
            RunnerStep::Done(json!({"value": "ok", "logs": []})),
        ])
        .await;
        let (state, token, _) = state_with(&endpoint, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        // Nothing listens, even for the retry: the run fails naming
        // nothing carried out.
        assert_eq!(out.get("isError"), Some(&json!(true)));
        let message = out["structuredContent"]["message"].as_str().unwrap();
        assert!(message.contains("carried out: []"), "unclear: {message}");
    }

    #[tokio::test]
    async fn unknown_project_relays_as_program_error() {
        let (runner_url, runner) = fake_runner(vec![
            RunnerStep::Call {
                name: "read",
                args: json!(["nope", "a.tsx"]),
            },
            RunnerStep::Done(json!({"value": "ok", "logs": []})),
        ])
        .await;
        let (studio_url, _) =
            fake_studio(vec![StudioReply::Error("unknown project nope".to_string())]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert!(out.get("isError").is_none(), "failed: {out}");
        let log = runner.await.unwrap();
        assert_eq!(log.replies[0]["error"], json!("unknown project nope"));
    }

    #[tokio::test]
    async fn studio_404_is_our_misconfiguration() {
        let (runner_url, _) = fake_runner(vec![RunnerStep::Call {
            name: "projects",
            args: json!([]),
        }])
        .await;
        let (studio_url, _) = fake_studio(vec![StudioReply::Status(404)]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert_eq!(out["structuredContent"]["error"], json!("internal"));
        assert!(out["structuredContent"]["message"]
            .as_str()
            .unwrap()
            .contains("operator"));
    }

    #[tokio::test]
    async fn rate_limited_aborts_run() {
        let (runner_url, _) = fake_runner(vec![RunnerStep::Call {
            name: "projects",
            args: json!([]),
        }])
        .await;
        let (studio_url, _) = fake_studio(vec![StudioReply::RateLimited(17)]).await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert_eq!(out["structuredContent"]["error"], json!("rate_limited"));
        assert_eq!(out["structuredContent"]["retry_after_s"], json!(17));
    }

    #[tokio::test]
    async fn second_run_per_account_refuses() {
        // The first run holds its account slot; the second refuses
        // retryably instead of queueing behind it.
        let (runner_url, runner) = fake_runner(vec![]).await;
        let (studio_url, _) = fake_studio(vec![]).await;
        let (state, token, account_id) = state_with(&studio_url, &runner_url, true).await;
        let _held = state.studio.try_run(&account_id).unwrap();
        let out = run_tool(&state, &token, "return 1;").await;
        assert_eq!(out.get("isError"), Some(&json!(true)));
        assert_eq!(out["structuredContent"]["error"], json!("rate_limited"));
        assert!(out["structuredContent"]["message"]
            .as_str()
            .unwrap()
            .contains("one studio run at a time"));
        runner.abort();
    }

    #[test]
    fn fifth_concurrent_run_refuses() {
        // Four overall slots: the fifth account waits instead of running.
        let exec = crate::mcp::StudioExec::new(crate::config::StudioExecConfig::disabled());
        let held: Vec<_> = ["a", "b", "c", "d"]
            .iter()
            .map(|account| exec.try_run(account).unwrap())
            .collect();
        let err = exec.try_run("e").unwrap_err();
        assert!(err.contains("at most 4"), "unclear: {err}");
        drop(held);
        assert!(exec.try_run("e").is_ok());
    }

    /// Live run against the real runner container (the pinned Cello image
    /// serving this repo's `apps/runner`, jailed like production) plus a
    /// fake Studio: a good run, a memory bomb, and a good run again.
    /// Ignored: needs docker and the image pull. Run explicitly:
    /// `cargo test --locked -p outer --lib live_runner -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn live_runner_good_bomb_good() {
        let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/runner")
            .canonicalize()
            .expect("apps/runner missing (run from the outer checkout)");
        // A free loopback port for the container's 8080.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let name = format!("studio-e2e-{}", std::process::id());
        let image = "ghcr.io/ryuzcorp/cello:0.8.0@sha256:9ae206b4dae43fb2290d88ccb8b50bf333afefe321b47470ffa9d113a75ff061";
        let run = |args: &[&str]| {
            std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker missing (this test drives a real container)")
        };
        let status = run(&[
            "run",
            "-d",
            "--name",
            &name,
            "--read-only",
            "--tmpfs",
            "/tmp:size=64m",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "512m",
            "--memory-swap",
            "512m",
            "--cpus",
            "1",
            "--pids-limit",
            "256",
            "-v",
            &format!("{}:/app", repo.display()),
            "-p",
            &format!("127.0.0.1:{port}:8080"),
            image,
            "dev",
            "/app",
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--no-watch",
            "--state",
            "/tmp/st",
        ]);
        assert!(
            status.status.success(),
            "docker run failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        struct Guard {
            name: String,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                std::process::Command::new("docker")
                    .args(["rm", "-f", &self.name])
                    .output()
                    .ok();
            }
        }
        let _guard = Guard { name: name.clone() };
        // Wait for the runner to answer.
        let runner_url = format!("ws://127.0.0.1:{port}/");
        let mut ready = false;
        for _ in 0..100 {
            if tokio_tungstenite::connect_async(&runner_url).await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(ready, "the runner never came up on {port}");
        let (studio_url, _) = fake_studio(vec![
            StudioReply::Value(json!([{"id": "p1"}])),
            StudioReply::Value(json!([{"id": "p1"}])),
        ])
        .await;
        let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
        let good = "const ps = await studio.projects(); return ps.length;";
        let out = run_tool(&state, &token, good).await;
        assert!(out.get("isError").is_none(), "good run failed: {out}");
        assert_eq!(out["structuredContent"]["result"], json!(1));
        let bomb = "const a = []; while (true) a.push(new Uint8Array(1000000)); return a.length;";
        let out = run_tool(&state, &token, bomb).await;
        assert_eq!(
            out.get("isError"),
            Some(&json!(true)),
            "bomb survived: {out}"
        );
        let out = run_tool(&state, &token, good).await;
        assert!(
            out.get("isError").is_none(),
            "run after the bomb failed: {out}"
        );
        assert_eq!(out["structuredContent"]["result"], json!(1));
    }

    #[cfg(test)]
    mod handler_tests {

        use super::super::DESCRIPTION;
        use super::{fake_runner, fake_studio, state_with, RunnerStep, StudioReply};
        use axum::body::Body;
        use axum::extract::{Request, State};
        use axum::http::StatusCode;
        use serde_json::{json, Value};

        fn app_state(state: &crate::mcp::McpState) -> crate::http::AppState {
            crate::http::AppState {
                pool: state.pool.clone(),
                sync: crate::store::snapshot::StateSync::new("test"),
                auth: state.auth.clone(),
                mcp: state.clone(),
                site: crate::http::site::SiteDir::new(std::path::Path::new("/nonexistent")),
                legal: crate::http::legal::LegalDir::missing(),
            }
        }

        async fn post(
            state: &crate::mcp::McpState,
            token: Option<&str>,
            body: Value,
        ) -> (StatusCode, Value) {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json");
            if let Some(token) = token {
                builder = builder.header("authorization", format!("Bearer {token}"));
            }
            let req = builder
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let resp = crate::mcp::mcp_handler(State(app_state(state)), req).await;
            let (parts, body) = resp.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let parsed: Value = serde_json::from_slice(&bytes).unwrap();
            (parts.status, parsed)
        }

        async fn list_names(state: &crate::mcp::McpState, token: Option<&str>) -> Vec<String> {
            let (_, body) = post(
                state,
                token,
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            )
            .await;
            body["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        }

        async fn call(
            state: &crate::mcp::McpState,
            token: Option<&str>,
            name: &str,
            args: Value,
        ) -> (StatusCode, Value) {
            post(
                state,
                token,
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": name, "arguments": args}}),
            )
            .await
        }

        #[tokio::test]
        async fn hidden_without_config() {
            let pool = crate::db::open_ephemeral().await.unwrap();
            let (auth_cfg, _) = crate::auth::test_support::test_config();
            let state = crate::mcp::McpState::for_tests(
                pool,
                crate::auth::AuthState {
                    pool: crate::db::open_ephemeral().await.unwrap(),
                    config: auth_cfg,
                },
            );
            let account_id = crate::apps::ensure_account(&state.pool, "ana@example.com")
                .await
                .unwrap();
            let token = crate::auth::create_api_key(&state.pool, &account_id, None)
                .await
                .unwrap()
                .key;
            for caller in [None, Some(token.as_str())] {
                let names = list_names(&state, caller).await;
                assert!(
                    !names.contains(&"studio_exec".to_string()),
                    "leaked: {names:?}"
                );
            }
            let (_, body) = call(&state, Some(&token), "studio_exec", json!({"code": "1"})).await;
            assert_eq!(body["error"]["code"], json!(-32602));
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown tool"));
            // The docs topic refuses exactly like an unknown one.
            let (_, body) = call(&state, Some(&token), "docs", json!({"topic": "studio"})).await;
            assert_eq!(body["result"]["isError"], json!(true));
            assert!(body["result"]["structuredContent"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown docs topic"));
        }

        #[tokio::test]
        async fn hidden_for_other_account() {
            let (runner_url, runner) = fake_runner(vec![]).await;
            let (studio_url, _) = fake_studio(vec![]).await;
            let (state, token, _) = state_with(&studio_url, &runner_url, false).await;
            let names = list_names(&state, Some(&token)).await;
            assert!(!names.contains(&"studio_exec".to_string()));
            let (_, body) = call(&state, Some(&token), "studio_exec", json!({"code": "1"})).await;
            assert_eq!(body["error"]["code"], json!(-32602));
            let (_, body) = call(&state, Some(&token), "docs", json!({"topic": "studio"})).await;
            assert_eq!(body["result"]["isError"], json!(true));
            runner.abort();
        }

        #[tokio::test]
        async fn visible_end_to_end_for_allowed_account() {
            let (runner_url, _) = fake_runner(vec![
                RunnerStep::Call {
                    name: "projects",
                    args: json!([]),
                },
                RunnerStep::Done(json!({"value": [], "logs": []})),
            ])
            .await;
            let (studio_url, _) = fake_studio(vec![StudioReply::Value(json!([]))]).await;
            let (state, token, _) = state_with(&studio_url, &runner_url, true).await;
            let (_, body) = post(
                &state,
                Some(&token),
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            )
            .await;
            let entry = body["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == "studio_exec")
                .expect("studio_exec absent for an allowed account")
                .clone();
            assert_eq!(entry["description"].as_str().unwrap(), DESCRIPTION);
            assert!(entry["description"].as_str().unwrap().len() <= 2000);
            assert_eq!(
                entry["annotations"],
                json!({
                    "title": "Studio exec",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": false,
                })
            );
            assert!(
                entry.get("outputSchema").is_none(),
                "write tools omit outputSchema"
            );
            let (_, body) = call(
                &state,
                Some(&token),
                "studio_exec",
                json!({"code": "return 1;"}),
            )
            .await;
            assert!(body["result"].get("isError").is_none(), "failed: {body}");
            assert_eq!(body["result"]["structuredContent"]["result"], json!([]));
            // The docs topic opens up under the same rule.
            let (_, body) = call(&state, None, "docs", json!({})).await;
            assert!(
                !body["result"]["structuredContent"]["topics"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("studio")),
                "anonymous overview leaks studio"
            );
            let (_, body) = call(&state, Some(&token), "docs", json!({})).await;
            assert!(body["result"]["structuredContent"]["topics"]
                .as_array()
                .unwrap()
                .contains(&json!("studio")));
            let (_, body) = call(&state, Some(&token), "docs", json!({"topic": "studio"})).await;
            assert_eq!(
                body["result"]["structuredContent"]["topic"],
                json!("studio")
            );
            assert!(body["result"]["structuredContent"]["markdown"]
                .as_str()
                .unwrap()
                .contains("artboard"));
        }
    }
}
