//! Text extraction for the pre-live gate (spec §15.1).
//!
//! What visitors can read: JSX text, string literals and template-literal
//! quasis from `.ts/.tsx/.js/.jsx/.mjs` (parsed with `oxc_parser`, with
//! line numbers); content files (`.html`, `.md`, `.txt`, `.json` under
//! `public/` plus `manifest.webmanifest`, SVG `<text>`, string literals in
//! SQL migrations/seed files); the visible text of
//! `dist/client/**/*.html`; and app metadata (slug + name).
//!
//! Skipped: `node_modules/`, dot-dirs, build output, test files, comments
//! and identifiers. Only copy-like strings count: a word of at least two
//! letters, not an import specifier, URL or CSS class list.
//!
//! Caps (spec §15.1): at most 3,000 files, 1 MiB each, 8 MiB of text.
//! Anything over is [`TooLarge`], which blocks the deploy as
//! `too_large_to_review`.
//!
//! Files are visited in sorted path order, so findings are deterministic.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::Visit;
use oxc_span::{SourceType, Span};
use sha2::{Digest, Sha256};

/// One reviewable string: the deploying file, 1-based line, raw text.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub path: String,
    pub line: u32,
    pub text: String,
}

/// The deploy carries more text than the gate reviews.
#[derive(Debug, Clone)]
pub struct TooLarge {
    pub files: usize,
    pub bytes: u64,
}

/// Spec caps: file count, single-file size, total extracted text.
/// The per-file cap is the receiver side of Noite's sender cap
/// (`MAX_REVIEWABLE_FILE_BYTES` in its publish gate): the two move in
/// lockstep, or [`validate_hosted_manifest`] rejects files Noite sent.
pub const MAX_FILES: usize = 3000;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

const SCRIPT_EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs"];

/// Directory names never descended into (plus any dot-dir).
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "build",
    "out",
    ".next",
    "coverage",
    ".turbo",
];

/// Collect every chunk under `work`, plus slug/name metadata chunks.
pub fn collect(work: &Path, slug: &str, name: Option<&str>) -> Result<Vec<Chunk>, TooLarge> {
    let mut paths = Vec::new();
    walk_sorted(work, &mut paths);
    let mut chunks = Vec::new();
    let mut bytes: u64 = 0;
    let mut files = 0usize;
    for rel in &paths {
        if files >= MAX_FILES {
            return Err(TooLarge { files, bytes });
        }
        // Classify first: the caps bound what the gate reads, so a file it
        // never reviews (sourcemaps, client bundles under dist/) can't block.
        let display = rel.replace('\\', "/");
        let Some(kind) = classify(&display) else {
            continue;
        };
        let full = work.join(rel);
        let meta = match std::fs::metadata(&full) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() > MAX_FILE_BYTES {
            return Err(TooLarge {
                files: files + 1,
                bytes,
            });
        }
        files += 1;
        let raw = match std::fs::read(&full) {
            Ok(b) => b,
            Err(_) => continue,
        };
        if raw.contains(&0) {
            continue; // binary
        }
        let text = String::from_utf8_lossy(&raw);
        let mut file_chunks = extract_file(&display, kind, &text);
        for c in &file_chunks {
            bytes += c.text.len() as u64;
            if bytes > MAX_TEXT_BYTES {
                return Err(TooLarge { files, bytes });
            }
        }
        chunks.append(&mut file_chunks);
    }
    chunks.push(Chunk {
        path: "slug".to_string(),
        line: 1,
        text: slug.to_string(),
    });
    if let Some(name) = name {
        chunks.push(Chunk {
            path: "name".to_string(),
            line: 1,
            text: name.to_string(),
        });
    }
    Ok(chunks)
}

/// One file's coordinates in a hosted publish-gate manifest: the wire
/// `files[]` entry (`path`, `bytes`, `sha256`) borrowed for validation.
pub struct HostedFile<'a> {
    pub path: &'a str,
    pub bytes: u64,
    pub sha256: &'a str,
}

fn is_credential_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    for segment in lower.split('/') {
        if matches!(
            segment,
            ".env"
                | ".envrc"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | "credentials"
                | "credentials.json"
        ) || segment.starts_with(".env.")
            || segment.ends_with(".env")
            || segment.starts_with("id_rsa")
            || segment.starts_with("id_ed25519")
            || segment.starts_with("id_dsa")
            || segment.starts_with("id_ecdsa")
        {
            return true;
        }
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
        .iter()
        .any(|ext| base.ends_with(ext))
}

/// Hosted classification: the native [`classify`] classes over the built
/// deploy root, plus built JSON anywhere and built-tree files under any
/// `dist/` prefix. Credential paths, dot-paths (`.env`, `.git/`, …),
/// vendored directories and test scripts are never reviewable, so
/// environment files and credentials are never sent to the reviewer and
/// never required in the text map.
fn classify_hosted(display: &str) -> Option<Kind> {
    if is_credential_path(display) {
        return None;
    }
    let lower = display.to_ascii_lowercase();
    if lower
        .split('/')
        .any(|segment| segment.starts_with('.') || segment == "node_modules")
    {
        return None;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == "manifest.webmanifest" {
        return Some(Kind::Json);
    }
    if lower.ends_with(".svg") {
        return Some(Kind::Svg);
    }
    if lower.ends_with(".sql") {
        return Some(Kind::Sql);
    }
    if lower.ends_with(".html") {
        return Some(Kind::Html);
    }
    if lower.ends_with(".md") {
        return Some(Kind::Markdown);
    }
    if lower.ends_with(".txt") {
        return Some(Kind::Text);
    }
    if lower.ends_with(".json") {
        return Some(Kind::Json);
    }
    let ext = lower.rsplit('.').next().unwrap_or("");
    if SCRIPT_EXTS.contains(&ext) && !is_test_file(&lower) {
        return Some(Kind::Script);
    }
    None
}

/// Whether a hosted-build path carries reviewable text.
pub fn is_hosted_reviewable(display: &str) -> bool {
    classify_hosted(display).is_some()
}

fn is_binary_text(content: &str) -> bool {
    content
        .bytes()
        .any(|b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) || b == 0x7f)
}

/// Fail-closed completeness check for a hosted manifest. Every reviewable
/// file in `files` must carry its full UTF-8 text in `text` — present, not
/// partial (`len == bytes`), within the per-file and total caps, not binary,
/// and hashing to the signed `sha256` — and `text` must carry nothing else:
/// no text for unreviewable, environment or credential paths, no duplicates,
/// no entries outside `files`. Error strings are internal labels only; the
/// caller answers with a generic refusal.
pub fn validate_hosted_manifest(
    files: &[HostedFile<'_>],
    text: &std::collections::BTreeMap<String, String>,
) -> Result<(), &'static str> {
    if files.len() > MAX_FILES {
        return Err("manifest files");
    }
    let mut by_path: HashMap<&str, &HostedFile<'_>> = HashMap::with_capacity(files.len());
    for file in files {
        if by_path.insert(file.path, file).is_some() {
            return Err("duplicate manifest path");
        }
    }
    let mut total: u64 = 0;
    for file in files {
        if classify_hosted(file.path).is_none() {
            continue;
        }
        if file.bytes > MAX_FILE_BYTES {
            return Err("reviewable file too large");
        }
        total = total.checked_add(file.bytes).ok_or("manifest text")?;
        if total > MAX_TEXT_BYTES {
            return Err("manifest text too large");
        }
        let Some(content) = text.get(file.path) else {
            return Err("missing reviewable text");
        };
        if content.len() as u64 != file.bytes {
            return Err("partial reviewable text");
        }
        if is_binary_text(content) {
            return Err("binary reviewable text");
        }
        let digest = hex::encode(Sha256::digest(content.as_bytes()));
        if !digest.eq_ignore_ascii_case(file.sha256) {
            return Err("reviewable text hash mismatch");
        }
    }
    for path in text.keys() {
        if !by_path.contains_key(path.as_str()) {
            return Err("text outside the manifest");
        }
        if !is_hosted_reviewable(path) {
            return Err("text for an unreviewable file");
        }
    }
    Ok(())
}

/// The request handler has already verified the full inventory and hashes.
pub(crate) fn extract_validated_text(
    text: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<Chunk>, TooLarge> {
    let mut chunks = Vec::new();
    let mut bytes: u64 = 0;
    for (index, (path, content)) in text.iter().enumerate() {
        let Some(kind) = classify_hosted(path) else {
            return Err(TooLarge {
                files: text.len(),
                bytes,
            });
        };
        let mut file_chunks = extract_file(path, kind, content);
        for c in &file_chunks {
            bytes = bytes.saturating_add(c.text.len() as u64);
            if bytes > MAX_TEXT_BYTES {
                return Err(TooLarge {
                    files: index + 1,
                    bytes,
                });
            }
        }
        chunks.append(&mut file_chunks);
    }
    Ok(chunks)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Script,
    Html,
    Markdown,
    Text,
    Json,
    Svg,
    Sql,
    DistHtml,
}

/// Route a worktree-relative display path to its extractor, or `None` to
/// ignore it. `dist/` only counts under `dist/client/**/*.html`.
fn classify(display: &str) -> Option<Kind> {
    let lower = display.to_ascii_lowercase();
    if lower.starts_with("dist/") {
        return if lower.starts_with("dist/client/") && lower.ends_with(".html") {
            Some(Kind::DistHtml)
        } else {
            None
        };
    }
    if lower.ends_with(".svg") {
        return Some(Kind::Svg);
    }
    if lower.ends_with(".sql") {
        return Some(Kind::Sql);
    }
    if lower.ends_with(".html") {
        return Some(Kind::Html);
    }
    if lower.ends_with(".md") {
        return Some(Kind::Markdown);
    }
    if lower.ends_with(".txt") {
        return Some(Kind::Text);
    }
    if lower.ends_with(".json")
        && (lower.starts_with("public/")
            || lower == "manifest.webmanifest"
            || lower.ends_with("/manifest.webmanifest"))
    {
        return Some(Kind::Json);
    }
    let ext = lower.rsplit('.').next().unwrap_or("");
    if SCRIPT_EXTS.contains(&ext) && !is_test_file(&lower) {
        return Some(Kind::Script);
    }
    None
}

/// Test files never carry reviewable copy.
fn is_test_file(lower: &str) -> bool {
    lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.split('/').any(|c| {
            matches!(c, "test" | "tests" | "__tests__" | "__test__") || c.starts_with("test_")
        })
        || file_stem(lower).ends_with("_test")
}

fn file_stem(lower: &str) -> &str {
    lower
        .rsplit('/')
        .next()
        .unwrap_or(lower)
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(lower)
}

/// Depth-first walk in sorted order, pruning skipped dirs. Test-file and
/// dot-dir pruning happens here; extension routing in [`classify`].
fn walk_sorted(work: &Path, out: &mut Vec<String>) {
    let mut stack = vec![(work.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let mut entries: Vec<PathBuf> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
            Err(_) => continue,
        };
        entries.sort();
        for path in entries.into_iter().rev() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let child_rel = if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            };
            if path.is_dir() {
                if name.starts_with('.') || SKIP_DIRS.contains(&name) {
                    continue;
                }
                if child_rel == "dist" || child_rel.starts_with("dist/") {
                    // Only dist/client/** is reviewable; prune other dist dirs.
                    // ("dist" itself must stay traversable.)
                    if child_rel != "dist"
                        && child_rel != "dist/client"
                        && !child_rel.starts_with("dist/client/")
                    {
                        continue;
                    }
                }
                if child_rel
                    .split('/')
                    .any(|c| matches!(c, "test" | "tests" | "__tests__" | "__test__"))
                {
                    continue;
                }
                stack.push((path, child_rel));
            } else {
                out.push(child_rel);
            }
        }
    }
    out.sort();
}

fn extract_file(display: &str, kind: Kind, text: &str) -> Vec<Chunk> {
    match kind {
        Kind::Script => script_chunks(display, text),
        Kind::Html | Kind::DistHtml => html_chunks(display, text),
        Kind::Markdown | Kind::Text => line_chunks(display, text),
        Kind::Json => json_chunks(display, text),
        Kind::Svg => svg_chunks(display, text),
        Kind::Sql => sql_chunks(display, text),
    }
}

/// String *values* from JSON (spec §15.1): keys, numbers, booleans and
/// punctuation never reach Jev — `wrangler.json` is keys, so whole-line
/// extraction sent dozens of key-heavy chunks per deploy. A small scanner
/// tracks object-vs-array depth to tell keys (a string after `{`/`,`
/// inside an object, followed by `:`) from values; anything that is not
/// well-formed JSON falls back to whole lines, fail-safe.
fn json_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let Some(values) = json_string_values(text) else {
        return line_chunks(display, text);
    };
    let starts = line_starts(text);
    values
        .into_iter()
        .filter(|(_, v)| is_copy_like(v))
        .map(|(offset, v)| Chunk {
            path: display.to_string(),
            line: line_of(&starts, offset) as u32,
            text: v,
        })
        .collect()
}

/// `(byte offset, unescaped value)` for every string value in well-formed
/// JSON, or `None` when the text is not well-formed (comments, trailing
/// commas, truncation). Escapes are resolved; `\uXXXX` becomes the strict
/// replacement character on malformed input rather than failing the file.
fn json_string_values(text: &str) -> Option<Vec<(u32, String)>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut stack: Vec<bool> = Vec::new(); // true = object (next string may be a key)
    let mut expect_key = false;
    let mut i = 0;
    let mut valid = false;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                stack.push(true);
                expect_key = true;
                i += 1;
            }
            b'[' => {
                stack.push(false);
                expect_key = false;
                i += 1;
            }
            b'}' | b']' => {
                stack.pop()?;
                expect_key = false;
                valid = true;
                i += 1;
            }
            b'"' => {
                let (value, next) = json_string(bytes, i)?;
                let mut j = next;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                    j += 1;
                }
                // A top-level string (`"just words"`) is a value; only an
                // object key followed by `:` is skipped.
                let is_key = matches!(stack.last(), Some(true))
                    && expect_key
                    && j < bytes.len()
                    && bytes[j] == b':';
                if !is_key {
                    out.push((i as u32, value));
                }
                expect_key = false;
                i = next;
            }
            b',' => {
                expect_key = matches!(stack.last(), Some(true));
                i += 1;
            }
            b':' => {
                expect_key = false;
                i += 1;
            }
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            _ => {
                // Numbers, `true`/`false`/`null`: skip the literal.
                stack.last()?;
                while i < bytes.len()
                    && !matches!(bytes[i], b'{' | b'}' | b'[' | b']' | b'"' | b',' | b':')
                    && !bytes[i].is_ascii_whitespace()
                {
                    i += 1;
                }
            }
        }
    }
    if stack.is_empty() {
        valid.then_some(out)
    } else {
        None
    }
}

/// The decoded string starting at the `"` at `start`, plus the offset just
/// past its closing quote. `None` on truncation or a bad escape. Raw bytes
/// accumulate verbatim so multi-byte UTF-8 survives; escapes append their
/// decoded UTF-8.
fn json_string(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let mut value: Vec<u8> = Vec::new();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return String::from_utf8(value).ok().map(|v| (v, i + 1)),
            b'\\' => {
                i += 1;
                let decoded = match *bytes.get(i)? {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{0008}',
                    b'f' => '\u{000C}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let hex = std::str::from_utf8(bytes.get(i + 1..i + 5)?).ok()?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        char::from_u32(code).unwrap_or('\u{FFFD}')
                    }
                    _ => return None,
                };
                let mut buf = [0u8; 4];
                value.extend_from_slice(decoded.encode_utf8(&mut buf).as_bytes());
                i += 1;
            }
            _ => {
                let c = *bytes.get(i)?;
                if c < 0x20 {
                    return None;
                }
                value.push(c);
                i += 1;
            }
        }
    }
    None
}

/// Plain content files: one chunk per non-empty line.
fn line_chunks(display: &str, text: &str) -> Vec<Chunk> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| Chunk {
            path: display.to_string(),
            line: (i + 1) as u32,
            text: l.trim().to_string(),
        })
        .collect()
}

/// Visible text per line: tags stripped, script/style/comments dropped,
/// plus user-visible attribute values (`alt`, `title`, …) as their own
/// chunks. Attributes are how profanity hides in markup: `strip_tags`
/// drops everything inside `<…>`, so without this an `alt="fuck"` image
/// or a `<meta name="description">` never reaches Jev while every visitor
/// (and reader) sees it.
pub(crate) fn html_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let mut out = html_attr_chunks(display, text);
    out.extend(inline_script_chunks(display, text));
    let mut in_skip = false; // inside <script> or <style>
    let mut in_comment = false;
    for (i, raw) in text.lines().enumerate() {
        let mut line = raw.to_string();
        if in_comment {
            if let Some(end) = line.find("-->") {
                line = line[end + 3..].to_string();
                in_comment = false;
            } else {
                continue;
            }
        }
        while let Some(start) = line.find("<!--") {
            if let Some(end) = line[start..].find("-->") {
                line.replace_range(start..start + end + 3, " ");
            } else {
                line.truncate(start);
                in_comment = true;
                break;
            }
        }
        // Same-line <script>…</script> / <style>…</style> blocks are
        // stripped; multi-line ones skip lines until the close tag.
        line = strip_same_line_blocks(&line);
        let lower = line.to_ascii_lowercase();
        if lower.contains("<script") || lower.contains("<style") {
            in_skip = true;
            continue;
        }
        if in_skip {
            if lower.contains("</script") || lower.contains("</style") {
                in_skip = false;
                // Text after the close tag on the same line still counts.
                if let Some(pos) = lower.find("</script").or_else(|| lower.find("</style")) {
                    let rest = line[pos..]
                        .find('>')
                        .map(|i| pos + i + 1)
                        .unwrap_or(line.len());
                    line = line[rest..].to_string();
                } else {
                    continue;
                }
            } else {
                continue;
            }
        }
        let visible = strip_tags(&line);
        let decoded = decode_entities(&visible);
        if !decoded.trim().is_empty() {
            out.push(Chunk {
                path: display.to_string(),
                line: (i + 1) as u32,
                text: decoded.trim().to_string(),
            });
        }
    }
    out.sort_by(|a, b| (a.line, &a.path).cmp(&(b.line, &b.path)));
    out
}

/// User-visible attribute values across the whole file: `alt`, `title`,
/// `placeholder`, `aria-label`, `aria-description`, the `value` of visible
/// inputs/buttons/options, and the `content` of description-ish `<meta>`
/// tags. Script/style contents and comments are skipped exactly like the
/// text path, so inline code never leaks in through its attributes.
/// Values run through the same `is_copy_like` filter as every other
/// chunk: CSRF tokens and hashes stay out, every real word stays in.
fn html_attr_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let starts = line_starts(text);
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_comment = false;
    let mut skip_tag: Option<&'static str> = None; // inside <script> or <style>
    while i < bytes.len() {
        if in_comment {
            if let Some(end) = text[i..].find("-->") {
                i += end + 3;
                in_comment = false;
            } else {
                break;
            }
            continue;
        }
        if let Some(name) = skip_tag {
            match find_close_tag(text, i, name) {
                Some(next) => {
                    i = next;
                    skip_tag = None;
                }
                None => break,
            }
            continue;
        }
        if text[i..].starts_with("<!--") {
            in_comment = true;
            i += 4;
            continue;
        }
        if !text[i..].starts_with('<') {
            // One full char: byte stepping would land inside multi-byte
            // UTF-8 and panic the slice below.
            i += text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            continue;
        }
        let Some(end) = tag_end(text, i) else {
            break;
        };
        let tag = &text[i + 1..end];
        let tag_start = i;
        i = end + 1;
        if tag.starts_with('/') || tag.starts_with('!') || tag.starts_with('?') {
            continue;
        }
        let name_end = tag
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tag.len());
        let name = tag[..name_end].to_ascii_lowercase();
        if name == "script" || name == "style" {
            skip_tag = if name == "script" {
                Some("script")
            } else {
                Some("style")
            };
            continue;
        }
        for value in visible_attr_values(&name, tag) {
            let decoded = decode_entities(&value);
            let trimmed = decoded.trim();
            if !trimmed.is_empty() && is_copy_like(trimmed) {
                out.push(Chunk {
                    path: display.to_string(),
                    line: line_of(&starts, tag_start as u32) as u32,
                    text: trimmed.to_string(),
                });
            }
        }
    }
    out
}

/// End of the `</name` block opened at `from`: the `>` of the first
/// case-insensitive close tag, scanned without a lowercased copy (which
/// would shift byte positions on non-ASCII text). `None` when nothing
/// closes it.
fn find_close_tag(text: &str, from: usize, name: &str) -> Option<usize> {
    close_tag_range(text, from, name).map(|(_, end)| end)
}

/// The byte range of the first case-insensitive `</name …>` tag at or
/// after `from`: `(tag start, first offset past `>`)`. A `</script>`
/// inside a JS string still closes (HTML raw-text rules, mirroring the
/// crawl extractor), so inline bodies never swallow the rest of the page.
fn close_tag_range(text: &str, from: usize, name: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'<' && text[i..].starts_with("</") {
            let after = &text[i + 2..];
            let is_close = after.len() >= name.len()
                && after[..name.len()].eq_ignore_ascii_case(name)
                && after[name.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || c == '/' || c == '>');
            if is_close {
                if let Some(end) = tag_end(text, i) {
                    return Some((i, end + 1));
                }
            }
            i += 2;
        } else {
            i += text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        }
    }
    None
}

/// End of the tag opened at `start` (the `<`): the first `>` outside
/// quotes, or `None` when the tag never closes.
fn tag_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let mut quote = None;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == b'"' || c == b'\'' {
            quote = Some(c);
        } else if c == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Values of the tag's user-visible attributes: what a visitor reads in a
/// tooltip, a placeholder, a screen reader or a search snippet. `href`,
/// `src`, `id`, `class` and the like are never collected: they address,
/// they don't read.
fn visible_attr_values(tag_name: &str, tag: &str) -> Vec<String> {
    let attrs = parse_tag_attrs(tag);
    let mut out = Vec::new();
    // Meta descriptions are page copy in every search snippet.
    if tag_name == "meta" {
        let kind = attrs
            .get("name")
            .or_else(|| attrs.get("property"))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            kind.as_str(),
            "description" | "og:title" | "og:description" | "twitter:title" | "twitter:description"
        ) {
            if let Some(content) = attrs.get("content") {
                out.push(content.clone());
            }
        }
        return out;
    }
    for key in [
        "alt",
        "title",
        "placeholder",
        "aria-label",
        "aria-description",
    ] {
        if let Some(value) = attrs.get(key) {
            out.push(value.clone());
        }
    }
    // The visible label of a control. Hidden inputs carry tokens, not copy.
    if matches!(tag_name, "input" | "button" | "option") {
        let hidden = attrs
            .get("type")
            .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
        if !hidden {
            if let Some(value) = attrs.get("value") {
                out.push(value.clone());
            }
        }
    }
    out
}

/// `name="value"`, `name='value'`, `name=value` and bare `name`,
/// lowercased; the tag name (first token) is skipped.
fn parse_tag_attrs(tag: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let mut rest = tag
        .split_once(|c: char| c.is_whitespace())
        .map(|(_, tail)| tail)
        .unwrap_or("")
        .trim_start_matches('/');
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') {
            break;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        rest = rest[name_end..].trim_start();
        if name.is_empty() {
            break;
        }
        if !rest.starts_with('=') {
            attrs.insert(name, String::new());
            continue;
        }
        rest = rest[1..].trim_start();
        let (value, tail) =
            if let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let inner = &rest[quote.len_utf8()..];
                match inner.find(quote) {
                    Some(end) => (inner[..end].to_string(), &inner[end + quote.len_utf8()..]),
                    None => (inner.to_string(), ""),
                }
            } else {
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                (rest[..end].to_string(), &rest[end..])
            };
        attrs.insert(name, value);
        rest = tail;
    }
    attrs
}

fn strip_same_line_blocks(s: &str) -> String {
    let mut out = s.to_string();
    for (open, close) in [("<script", "</script>"), ("<style", "</style>")] {
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(start) = lower.find(open) else {
                break;
            };
            let Some(end) = lower[start..].find(close) else {
                break;
            };
            out.replace_range(start..start + end + close.len(), " ");
        }
    }
    out
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

/// SVG text-like elements: `<text>` plus `<title>` and `<desc>`, whose
/// tooltips and accessibility names every viewer reads. One chunk each.
fn svg_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let mut out = Vec::new();
    for element in ["text", "title", "desc"] {
        let open_tag = format!("<{element}");
        let close_tag = format!("</{element}>");
        let mut rest = text;
        let mut offset = 0;
        while let Some(open) = rest.find(&open_tag) {
            // `<textPath>` is not `<text>`: the next char must end the tag
            // name or start attributes.
            let boundary = rest[open + open_tag.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/');
            if !boundary {
                offset += open + open_tag.len();
                rest = &rest[open + open_tag.len()..];
                continue;
            }
            let abs_open = offset + open;
            let after_tag = match rest[open..].find('>') {
                Some(i) => open + i + 1,
                None => break,
            };
            let Some(close) = rest[after_tag..].find(&close_tag) else {
                break;
            };
            let inner = strip_tags(&rest[after_tag..after_tag + close]);
            let decoded = decode_entities(&inner);
            if !decoded.trim().is_empty() {
                out.push(Chunk {
                    path: display.to_string(),
                    line: line_of(&line_starts(text), abs_open as u32) as u32,
                    text: decoded.trim().to_string(),
                });
            }
            let consumed = after_tag + close + close_tag.len();
            rest = &rest[consumed..];
            offset = abs_open + consumed;
        }
    }
    out
}

/// Single-quoted SQL string literals (`''` escapes), skipping `--` and
/// `/* */` comments. Double-quoted identifiers are not copy.
fn sql_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let chars: Vec<char> = text.chars().collect();
    let starts = line_starts(text);
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            '\'' => {
                let start = i;
                i += 1;
                let mut lit = String::new();
                while i < chars.len() {
                    if chars[i] == '\'' {
                        if chars.get(i + 1) == Some(&'\'') {
                            lit.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        lit.push(chars[i]);
                        i += 1;
                    }
                }
                let byte: usize = text.char_indices().nth(start).map(|(b, _)| b).unwrap_or(0);
                if is_copy_like(&lit) {
                    out.push(Chunk {
                        path: display.to_string(),
                        line: line_of(&starts, byte as u32) as u32,
                        text: lit,
                    });
                }
            }
            '"' => {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    i += 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

/// 1-based line number of `offset` (bytes) in `src`.
fn line_of(starts: &[usize], offset: u32) -> usize {
    starts.partition_point(|&s| s <= offset as usize).max(1)
}

fn line_starts(src: &str) -> Vec<usize> {
    let mut out = vec![0];
    for (i, c) in src.char_indices() {
        if c == '\n' {
            out.push(i + 1);
        }
    }
    out
}

/// Copy-like: a word of at least two letters, and not an import
/// specifier, URL, path, CSS class list or machine token (hash, uuid,
/// base64 blob, filename). Machine tokens are never rendered prose: a
/// displayed build hash carries no profanity to catch, and Jev reads the
/// surrounding copy that does. Dotted-masked words (`f.u.c.k`) re-enter
/// through the joined form: Jev reads masking, so the gate must send it.
fn is_copy_like(s: &str) -> bool {
    let t = s.trim();
    (has_word2(t)
        && !looks_like_url(t)
        && !looks_like_path(t)
        && !looks_like_class_list(t)
        && !looks_like_machine_token(t))
        || dotted_joined_is_copy_like(t)
}

/// `f.u.c.k` reads as `fuck`: a dotted token whose parts are too short to
/// be a filename, rejoined and judged again. The rejoin has no dots, so
/// this cannot recurse; filenames (`index.js`) never reach it because
/// their parts already read as a machine token above.
fn dotted_joined_is_copy_like(t: &str) -> bool {
    t.contains('.')
        && !is_dotted_token(t)
        && t.split('.').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        && is_copy_like(&t.replace('.', ""))
}

/// A single unbroken token that can only be a machine value, never a
/// rendered word: content hashes, uuids, base64 blobs, filenames and
/// dotted identifiers. Anything with whitespace is prose-shaped and
/// always kept, however long: only whole tokens with no space inside are
/// even candidates. Single-word profanity (`alt="fuck"`) always keeps
/// its space-free word because none of the shapes below match it.
fn looks_like_machine_token(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    is_hex_hash(s) || is_uuid(s) || is_base64_blob(s) || is_dotted_token(s)
}

/// `deadbeef…`: 8+ hex chars with at least one digit (so `cafe` and
/// `face` stay), or 32+ hex chars regardless. A digit-bearing hex run is
/// never an English, Portuguese or code-identifier word; the 32+ arm
/// catches digit-free hashes.
fn is_hex_hash(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_hexdigit())
        && ((s.len() >= 8 && s.bytes().any(|b| b.is_ascii_digit())) || s.len() >= 32)
}

/// `123e4567-e89b-12d3-a456-426614174000`: the canonical 8-4-4-4-12 hex
/// shape. Braced uuids contain whitespace-free braces and miss the shape;
/// they still miss `has_word2` only when digit-only, so match the bare
/// shape and let the rest fall through to Jev.
fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    matches!(parts.as_slice(), [a, b, c, d, e]
        if a.len() == 8 && b.len() == 4 && c.len() == 4 && d.len() == 4 && e.len() == 12
        && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_hexdigit())))
}

/// 32+ base64-alphabet chars in mixed case, plus a digit, padding or
/// `+/`: bundle blobs, hashes, tokens. `supercalifragilistic…` is
/// all-lowercase and stays; `dGVzdA==` is short and stays; a long
/// camelCase word without digits or padding stays too — the safe miss.
fn is_base64_blob(s: &str) -> bool {
    s.len() >= 32
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
        && s.bytes().any(|b| b.is_ascii_lowercase())
        && s.bytes().any(|b| b.is_ascii_uppercase())
        && s.bytes()
            .any(|b| b.is_ascii_digit() || matches!(b, b'=' | b'+' | b'/'))
}

/// `index.js`, `example.com`, `a.b.c`: no whitespace, a dot inside, every
/// dot-separated part at least two alphanumeric/dash/underscore chars.
/// Single-char parts (`f.u.c.k`, `x.io`) stay: no filename looks like
/// that, and dotted masking is exactly what Jev reads through.
/// `e.g. this` has a space and stays; `1.2.3` never reaches here.
fn is_dotted_token(s: &str) -> bool {
    s.contains('.')
        && s.split('.').all(|part| {
            part.len() >= 2
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

fn has_word2(s: &str) -> bool {
    let mut run = 0;
    for c in s.chars() {
        if c.is_alphabetic() {
            run += 1;
            if run >= 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn looks_like_url(s: &str) -> bool {
    s.contains("://") || s.starts_with("//") || s.starts_with('#') || starts_with_scheme(s)
}

fn starts_with_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for c in chars {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return false;
        }
    }
    false
}

fn looks_like_path(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || s.starts_with('.')
}

/// `flex items-center gap-2`: ≥2 tokens, all class-shaped, one with a
/// separator, none capitalized. Copy (`Add to cart`, `hello world`)
/// keeps its uppercase or its plain words.
fn looks_like_class_list(s: &str) -> bool {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    if tokens.len() < 2 {
        return false;
    }
    tokens.iter().all(|t| {
        !t.is_empty()
            && t.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '_' | '-' | ':' | '.' | '[' | ']' | '(' | ')' | '/' | '#' | '!' | '>' | '+'
                    )
            })
            && !t.chars().any(|c| c.is_uppercase())
    }) && tokens.iter().any(|t| t.contains(['-', ':', '.', '[']))
}

/// Compiled StyleX recipes and theme switches store class names as JS
/// strings. Match only whole lists of `x` + compact base-36 u32 hashes,
/// and only in class properties or compiled `$$css` recipe objects.
fn generated_classes(value: &str) -> bool {
    let mut tokens = value.split_ascii_whitespace().peekable();
    tokens.peek().is_some()
        && tokens.all(|token| {
            let Some(hash) = token.strip_prefix('x') else {
                return false;
            };
            (5..=7).contains(&hash.len())
                && !hash.starts_with('0')
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && u32::from_str_radix(hash, 36).is_ok()
        })
}

/// JSX text, string literals and template quasis via `oxc_parser`, with
/// line numbers. Comments and identifiers never reach the visitor;
/// import/export sources are recorded and skipped.
fn script_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let Ok(source_type) = SourceType::from_path(display) else {
        return Vec::new();
    };
    script_chunks_with(display, text, source_type, 1)
}

/// [`script_chunks`] with an explicit source type and a 1-based `base`
/// added to every line: inline bodies parse as plain JS and report file
/// lines, not body-relative ones.
fn script_chunks_with(display: &str, text: &str, source_type: SourceType, base: u32) -> Vec<Chunk> {
    let allocator = Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
    if parsed.program.is_empty() {
        return Vec::new();
    }
    let starts = line_starts(text);
    let mut collector = Strings::new();
    collector.visit_program(&parsed.program);
    collector
        .raw
        .into_iter()
        .filter(|(_, s)| is_copy_like(s))
        .map(|(offset, s)| Chunk {
            path: display.to_string(),
            line: base + line_of(&starts, offset) as u32 - 1,
            text: s,
        })
        .collect()
}

/// String literals and template quasis inside inline `<script>` bodies:
/// the same JS extraction bundles get, so text a page's own script renders
/// from literals is still classified. `application/ld+json` (and other
/// JSON script types) are data, not code: their values extract like any
/// other JSON. Any other `type` (text templates and the like) stays
/// skipped, exactly like before.
fn inline_script_chunks(display: &str, text: &str) -> Vec<Chunk> {
    let html_starts = line_starts(text);
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !text[i..].starts_with('<') {
            i += text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            continue;
        }
        let Some(open_end) = tag_end(text, i) else {
            break;
        };
        let tag = &text[i + 1..open_end];
        let name_end = tag
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tag.len());
        if tag.starts_with('/') || tag.starts_with('!') || tag.starts_with('?') {
            i = open_end + 1;
            continue;
        }
        if !tag[..name_end].eq_ignore_ascii_case("script") {
            i = open_end + 1;
            continue;
        }
        let script_type = parse_tag_attrs(tag)
            .get("type")
            .cloned()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let body_start = open_end + 1;
        let Some((close_start, close_end)) = close_tag_range(text, body_start, "script") else {
            break;
        };
        let body = &text[body_start..close_start];
        if !body.trim().is_empty() {
            // The body's first line is the file line its `>` sits on.
            let base = line_of(&html_starts, body_start as u32) as u32;
            if is_json_script(&script_type) {
                if let Some(values) = json_string_values(body) {
                    let body_starts = line_starts(body);
                    for (offset, value) in values {
                        if is_copy_like(&value) {
                            out.push(Chunk {
                                path: display.to_string(),
                                line: base + line_of(&body_starts, offset) as u32 - 1,
                                text: value,
                            });
                        }
                    }
                }
            } else if is_js_script(&script_type) {
                if let Ok(source_type) = SourceType::from_path("inline.js") {
                    out.extend(script_chunks_with(display, body, source_type, base));
                }
            }
        }
        i = close_end;
    }
    out
}

/// Untyped and JavaScript-typed scripts hold code.
fn is_js_script(script_type: &str) -> bool {
    matches!(
        script_type,
        "" | "module"
            | "text/javascript"
            | "application/javascript"
            | "text/ecmascript"
            | "application/ecmascript"
    )
}

/// JSON data islands hold values, never code.
fn is_json_script(script_type: &str) -> bool {
    matches!(
        script_type,
        "application/ld+json" | "application/json" | "importmap"
    )
}

struct Strings {
    raw: Vec<(u32, String)>,
    skip: Vec<Span>,
}

impl Strings {
    fn new() -> Self {
        Self {
            raw: Vec::new(),
            skip: Vec::new(),
        }
    }

    fn skipped(&self, span: Span) -> bool {
        self.skip
            .iter()
            .any(|s| s.start <= span.start && span.end <= s.end)
    }
}

impl<'a> Visit<'a> for Strings {
    fn visit_object_expression(&mut self, it: &ObjectExpression<'a>) {
        let recipe = it.properties.iter().any(|entry| {
            matches!(entry, ObjectPropertyKind::ObjectProperty(p)
                if !p.computed && p.key.static_name().is_some_and(|name| name.as_str() == Some("$$css")))
        });
        for entry in &it.properties {
            if let ObjectPropertyKind::ObjectProperty(p) = entry {
                if !p.computed
                    && (recipe
                        || p.key.static_name().is_some_and(|name| {
                            matches!(name.as_str(), Some("class" | "className"))
                        }))
                {
                    let value = match &p.value {
                        Expression::StringLiteral(s) => s.value.as_str(),
                        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
                            .quasis
                            .first()
                            .and_then(|q| q.value.cooked.as_ref()?.as_str()),
                        _ => None,
                    };
                    if value.is_some_and(generated_classes) {
                        self.visit_property_key(&p.key);
                        continue;
                    }
                }
            }
            self.visit_object_property_kind(entry);
        }
    }

    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        if !self.skipped(it.span) {
            self.raw.push((
                it.span.start,
                it.value.as_str().unwrap_or_default().to_string(),
            ));
        }
    }

    fn visit_jsx_text(&mut self, it: &JSXText<'a>) {
        self.raw
            .push((it.span.start, it.value.as_str().to_string()));
    }

    fn visit_template_element(&mut self, it: &TemplateElement<'a>) {
        let cooked = it
            .value
            .cooked
            .as_ref()
            .and_then(|s| s.as_str())
            .unwrap_or_else(|| it.value.raw.as_str())
            .to_string();
        self.raw.push((it.span.start, cooked));
    }

    /// Directives (`"use client"`) are pragmas, not copy.
    fn visit_directive(&mut self, _it: &Directive<'a>) {}

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        self.skip.push(it.source.span);
        oxc_ast_visit::walk::walk_import_declaration(self, it);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        self.skip.push(it.source.span);
        oxc_ast_visit::walk::walk_export_from_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        self.skip.push(it.source.span);
        oxc_ast_visit::walk::walk_export_all_declaration(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Expression::StringLiteral(lit) = &it.source {
            self.skip.push(lit.span);
        }
        oxc_ast_visit::walk::walk_import_expression(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        self.skip.push(it.source.span);
        oxc_ast_visit::walk::walk_ts_import_type(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worktree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        }
        dir
    }

    fn texts(chunks: &[Chunk]) -> Vec<(&str, u32, &str)> {
        chunks
            .iter()
            .map(|c| (c.path.as_str(), c.line, c.text.as_str()))
            .collect()
    }

    #[test]
    fn bundled_stylex_classes_are_not_copy_but_nearby_words_are() {
        let chunks = script_chunks(
            "ssr/index.js",
            r#"const theme = {class:`xdchxe9 x1bhdr65`};
const sizeDefault = {kg3NbH:"xnxx81d", other:"xahocic", $$css:!0};
const layout = {className:"x78zum5 xahocic xnxx81d x18g2hj5"};
const labels = ["xnxx81d click here", "xylophone", "xab12345678", "xzzzzzz9", "x1bXy3", "xenial", "xnxx81d"];"#,
        );
        assert_eq!(
            chunks.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            [
                "xnxx81d click here",
                "xylophone",
                "xab12345678",
                "xzzzzzz9",
                "x1bXy3",
                "xenial",
                "xnxx81d",
            ]
        );
        let visible = script_chunks("page.tsx", "const el = <p>xnxx81d</p>;");
        assert_eq!(visible[0].text, "xnxx81d");
        assert!(generated_classes("x1z141z3"));
        assert!(!generated_classes("x1z141z4"));
    }

    #[test]
    fn tsx_strings_carry_lines_and_skip_imports_comments_identifiers() {
        let dir = worktree(&[(
            "pages/index.tsx",
            "import x from './lib';\nimport y from 'https://cdn.example.com/a.js';\n// a fuck comment\nconst label = 'hello';\nconst name = identifier;\nexport default () => <h1 className=\"flex items-center\">hi fuck</h1>;\nconst t = `yo ${name} shit`;\n",
        )]);
        let out = collect(dir.path(), "s", None).unwrap();
        let got = texts(&out);
        assert!(got.contains(&("pages/index.tsx", 4, "hello")), "{got:?}");
        assert!(got.contains(&("pages/index.tsx", 6, "hi fuck")), "{got:?}");
        assert!(got.contains(&("pages/index.tsx", 7, "yo ")), "{got:?}");
        assert!(got.contains(&("pages/index.tsx", 7, " shit")), "{got:?}");
        assert!(!got.iter().any(|(_, _, t)| t.contains("./lib")));
        assert!(!got.iter().any(|(_, _, t)| t.contains("comment")));
        assert!(!got.iter().any(|(_, _, t)| t.contains("items-center")));
        assert!(got.contains(&("slug", 1, "s")));
    }

    #[test]
    fn skips_node_modules_test_files_and_build_output() {
        let dir = worktree(&[
            ("node_modules/pkg/index.js", "const a = 'fuck';"),
            ("pages/a.test.ts", "const a = 'fuck';"),
            ("__tests__/b.ts", "const a = 'fuck';"),
            ("dist/bundle.js", "const a = 'fuck';"),
            (
                "dist/client/index.html",
                "<html><body><p>oh shit</p><script>const a = 'rendered bye';</script></body></html>",
            ),
            ("pages/ok.ts", "const a = 'clean';"),
        ]);
        let out = collect(dir.path(), "s", None).unwrap();
        let got = texts(&out);
        assert!(!got.iter().any(|(p, _, _)| p.starts_with("node_modules")));
        assert!(!got.iter().any(|(p, _, _)| p.contains(".test.")));
        assert!(!got.iter().any(|(p, _, _)| p.starts_with("__tests__")));
        assert!(!got.iter().any(|(p, _, _)| p == &"dist/bundle.js"));
        assert!(
            got.iter()
                .any(|(p, _, t)| p == &"dist/client/index.html" && t.contains("oh shit")),
            "{got:?}"
        );
        // Inline script string literals extract like bundle strings do.
        assert!(
            got.iter()
                .any(|(p, _, t)| p == &"dist/client/index.html" && t.contains("rendered bye")),
            "{got:?}"
        );
    }

    #[test]
    fn content_files_html_sql_svg_and_metadata() {
        let dir = worktree(&[
            ("public/copy.md", "# Title\n\nsome damn text\n"),
            ("public/manifest.webmanifest", "{\"name\": \"My App\"}"),
            (
                "migrations/0002_seed.sql",
                "-- a fuck comment\nINSERT INTO t (note) VALUES ('que porra');\n",
            ),
            ("assets/i.svg", "<svg><text>hi hell</text></svg>"),
        ]);
        let out = collect(dir.path(), "my-app", Some("My App")).unwrap();
        let got = texts(&out);
        assert!(
            got.contains(&("public/copy.md", 3, "some damn text")),
            "{got:?}"
        );
        assert!(
            got.contains(&("migrations/0002_seed.sql", 2, "que porra")),
            "{got:?}"
        );
        assert!(!got.iter().any(|(_, _, t)| t.contains("comment")));
        assert!(got
            .iter()
            .any(|(p, _, t)| p == &"assets/i.svg" && t.contains("hi hell")));
        assert!(got.contains(&("slug", 1, "my-app")));
        assert!(got.contains(&("name", 1, "My App")));
    }

    #[test]
    fn caps_block_as_too_large() {
        let dir = worktree(&[("pages/big.ts", &"x".repeat((MAX_FILE_BYTES + 1) as usize))]);
        assert!(collect(dir.path(), "s", None).is_err());

        // 40 files × 300 KiB > 8 MiB, each under the per-file cap.
        let many: Vec<(String, String)> = (0..40)
            .map(|i| (format!("p/{i}.txt"), "y".repeat(300 * 1024)))
            .collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let dir = worktree(&refs);
        assert!(collect(dir.path(), "s", None).is_err());
    }

    #[test]
    fn unreviewed_build_files_never_hit_the_size_cap() {
        // A hidden sourcemap and a client chunk over the per-file cap: the
        // gate never reads either, so the deploy must not block on them.
        let big = "x".repeat((MAX_FILE_BYTES + 1) as usize);
        let dir = worktree(&[
            ("dist/client/assets/dist-abc.js.map", &big),
            ("dist/client/assets/dist-abc.js", &big),
            ("dist/ssr/assets/server.js", &big),
            ("pages/ok.ts", "const a = 'clean';"),
        ]);
        let got = collect(dir.path(), "s", None).unwrap();
        assert!(texts(&got).contains(&("pages/ok.ts", 1, "clean")));
    }

    #[test]
    fn too_many_files_block() {
        let many: Vec<(String, String)> = (0..3100)
            .map(|i| (format!("p/{i}.txt"), "hi".to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let dir = worktree(&refs);
        assert!(collect(dir.path(), "s", None).is_err());
    }

    struct Manifest {
        entries: Vec<(String, u64, String)>,
        text: std::collections::BTreeMap<String, String>,
    }

    impl Manifest {
        fn new(specs: &[(&str, &str)]) -> Self {
            Self {
                entries: specs
                    .iter()
                    .map(|(path, content)| {
                        (
                            path.to_string(),
                            content.len() as u64,
                            hex::encode(Sha256::digest(content.as_bytes())),
                        )
                    })
                    .collect(),
                text: specs
                    .iter()
                    .map(|(p, c)| (p.to_string(), c.to_string()))
                    .collect(),
            }
        }

        fn files(&self) -> Vec<HostedFile<'_>> {
            self.entries
                .iter()
                .map(|(path, bytes, sha256)| HostedFile {
                    path,
                    bytes: *bytes,
                    sha256,
                })
                .collect()
        }
    }

    #[test]
    fn hosted_manifest_reviews_built_json_and_built_tree_files() {
        let manifest = Manifest::new(&[
            ("data.json", "{\"note\": \"built copy\"}"),
            ("assets/app.js", "const label = 'built script';"),
            ("dist/chunk.js", "const extra = 'dist script';"),
            ("index.html", "<html><body><p>built page</p></body></html>"),
            ("notes.md", "# Built title"),
            ("seed.sql", "INSERT INTO t VALUES ('sql copy');"),
            ("icon.svg", "<svg><text>svg copy</text></svg>"),
            ("logo.png", "not really a png"),
        ]);
        // The binary coordinate needs no text entry and is never reviewed.
        let mut text = manifest.text.clone();
        text.remove("logo.png");
        validate_hosted_manifest(&manifest.files(), &text).unwrap();
        let chunks = extract_validated_text(&text).unwrap();
        let got = texts(&chunks);
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "data.json" && t.contains("built copy")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "assets/app.js" && t.contains("built script")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "dist/chunk.js" && t.contains("dist script")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "index.html" && t.contains("built page")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "notes.md" && t.contains("Built title")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "seed.sql" && t.contains("sql copy")),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(p, _, t)| *p == "icon.svg" && t.contains("svg copy")),
            "{got:?}"
        );
        assert!(!got.iter().any(|(p, _, _)| *p == "logo.png"), "{got:?}");
    }

    #[test]
    fn hosted_manifest_denies_missing_partial_binary_and_mismatched_text() {
        let specs: &[(&str, &str)] = &[("pages/index.tsx", "const a = 'hello';")];
        let manifest = Manifest::new(specs);
        let files = manifest.files();
        assert!(
            validate_hosted_manifest(&files, &std::collections::BTreeMap::new()).is_err(),
            "missing"
        );

        let mut partial = manifest.text.clone();
        partial.get_mut("pages/index.tsx").unwrap().truncate(5);
        assert!(
            validate_hosted_manifest(&files, &partial).is_err(),
            "partial"
        );

        let binary = Manifest::new(&[("pages/index.tsx", "const a = 'he\0llo';")]);
        assert!(
            validate_hosted_manifest(&binary.files(), &binary.text).is_err(),
            "binary"
        );

        let zero = "0".repeat(64);
        let wrong = [HostedFile {
            path: "pages/index.tsx",
            bytes: specs[0].1.len() as u64,
            sha256: &zero,
        }];
        assert!(
            validate_hosted_manifest(&wrong, &manifest.text).is_err(),
            "hash mismatch"
        );
    }

    #[test]
    fn hosted_manifest_denies_env_text_duplicates_and_overlimits() {
        let manifest =
            Manifest::new(&[(".env", "SECRET=do-not-send"), ("index.html", "<p>ok</p>")]);
        let files = manifest.files();
        assert!(
            validate_hosted_manifest(&files, &manifest.text).is_err(),
            "env text must not be reviewed"
        );
        let mut no_env_text = manifest.text.clone();
        no_env_text.remove(".env");
        let creds = Manifest::new(&[("credentials.json", "{\"token\": \"x\"}")]);
        assert!(
            validate_hosted_manifest(&creds.files(), &creds.text).is_err(),
            "credential text must not be reviewed"
        );
        assert!(
            validate_hosted_manifest(&creds.files(), &std::collections::BTreeMap::new()).is_ok(),
            "credential coordinate needs no text"
        );
        assert!(
            validate_hosted_manifest(&files, &no_env_text).is_ok(),
            "env coordinate needs no text"
        );

        let hash = "a".repeat(64);
        let dup = [
            HostedFile {
                path: "index.html",
                bytes: 9,
                sha256: &hash,
            },
            HostedFile {
                path: "index.html",
                bytes: 9,
                sha256: &hash,
            },
        ];
        assert!(
            validate_hosted_manifest(&dup, &no_env_text).is_err(),
            "duplicate files"
        );

        // Over the per-file cap, even with complete matching text.
        let big = "y".repeat((MAX_FILE_BYTES + 1) as usize);
        let manifest = Manifest::new(&[("big.txt", &big)]);
        assert!(
            validate_hosted_manifest(&manifest.files(), &manifest.text).is_err(),
            "per-file cap"
        );

        // Over the total cap: 9 files at the per-file cap (9 MiB > 8 MiB).
        let owned: Vec<(String, String)> = (0..9)
            .map(|i| (format!("f{i}.txt"), "z".repeat(MAX_FILE_BYTES as usize)))
            .collect();
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let manifest = Manifest::new(&refs);
        assert!(
            validate_hosted_manifest(&manifest.files(), &manifest.text).is_err(),
            "total cap"
        );

        // Over the file-count cap.
        let names: Vec<String> = (0..=MAX_FILES).map(|i| format!("p{i}.txt")).collect();
        let hash = "a".repeat(64);
        let refs: Vec<HostedFile<'_>> = names
            .iter()
            .map(|path| HostedFile {
                path,
                bytes: 0,
                sha256: &hash,
            })
            .collect();
        assert!(validate_hosted_manifest(&refs, &std::collections::BTreeMap::new()).is_err());
    }

    #[test]
    fn hosted_manifest_accepts_file_at_per_file_cap() {
        // Exactly at the cap must pass: Noite's sender cap admits this file,
        // so the receiver must not reject it fail-closed.
        let at_cap = "y".repeat(MAX_FILE_BYTES as usize);
        let manifest = Manifest::new(&[("big.txt", &at_cap)]);
        validate_hosted_manifest(&manifest.files(), &manifest.text).unwrap();
    }

    #[test]
    fn html_keeps_visible_attributes_but_drops_code_and_chrome() {
        let chunks = html_chunks(
            "public/index.html",
            "<html><head>\n\
             <meta name=\"description\" content=\"fresh bread &amp; pastries\">\n\
             <meta property=\"og:title\" content=\"Maple Bakery\">\n\
             <meta name=\"viewport\" content=\"width=device-width\">\n\
             </head><body>\n\
             <img src=\"/loaf.jpg\" alt=\"a fuck loaf\" title=\"today&#39;s pick\">\n\
             <input type=\"text\" placeholder=\"search the menu\" value=\"\">\n\
             <input type=\"hidden\" value=\"a3f9c1e27b4d8f0a1234567890abcdef\">\n\
             <button aria-label=\"order now\">Order</button>\n\
             <script>const alt = \"inline copy\";</script>\n\
             <style>.a { color: red; }</style>\n\
             <!-- a hidden note -->\n\
             <p>hello world</p></body></html>",
        );
        let got = texts(&chunks);
        // Visible attributes reach Jev with the line they sit on.
        assert!(
            got.iter().any(|(_, _, t)| *t == "fresh bread & pastries"),
            "{got:?}"
        );
        assert!(got.iter().any(|(_, _, t)| *t == "Maple Bakery"), "{got:?}");
        assert!(got.iter().any(|(_, _, t)| *t == "a fuck loaf"), "{got:?}");
        assert!(got.iter().any(|(_, _, t)| *t == "today's pick"), "{got:?}");
        assert!(
            got.iter().any(|(_, _, t)| *t == "search the menu"),
            "{got:?}"
        );
        assert!(got.iter().any(|(_, _, t)| *t == "order now"), "{got:?}");
        assert!(got.iter().any(|(_, _, t)| *t == "hello world"), "{got:?}");
        // Markup chrome and code never do.
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("viewport")),
            "{got:?}"
        );
        assert!(!got.iter().any(|(_, _, t)| t.contains("color")), "{got:?}");
        // …while the inline script's own string still reaches Jev.
        assert!(got.iter().any(|(_, _, t)| *t == "inline copy"), "{got:?}");
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("hidden note")),
            "{got:?}"
        );
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("loaf.jpg")),
            "{got:?}"
        );
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("a3f9c1e2")),
            "{got:?}"
        );
    }

    #[test]
    fn machine_tokens_are_not_copy_but_words_are() {
        // Hashes, uuids, blobs, filenames: never rendered prose.
        for junk in [
            "deadbeef1234",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "123e4567-e89b-12d3-a456-426614174000",
            "TWFuIGlzIGRpc3Rpbmd1aXNoZWQsIGJ1dCB3ZSBoYXZlIGNvZmZlZQ==",
            "index.js",
            "example.com",
        ] {
            assert!(!is_copy_like(junk), "{junk} must not reach Jev");
        }
        // Real words always stay, however short or oddly cased.
        for word in [
            "fuck",
            "f.u.c.k",
            "cafe",
            "face",
            "Click here",
            "hello world",
            "supercalifragilisticexpialidocious",
            "que porra",
            "logo",
        ] {
            assert!(is_copy_like(word), "{word} must still reach Jev");
        }
    }

    #[test]
    fn json_sends_values_never_keys_or_punctuation() {
        let chunks = json_chunks(
            "wrangler.json",
            "{\"compatibility_date\": \"2026-11-01\", \
              \"name\": \"maple bakery\", \
              \"vars\": {\"PUBLIC_NOTE\": \"fresh & \\\"daily\\\"\"}, \
              \"kv_namespaces\": [{\"binding\": \"KV\", \"id\": \"deadbeef1234\"}]}",
        );
        let got: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
        assert!(got.contains(&"maple bakery"), "{got:?}");
        assert!(got.contains(&"fresh & \"daily\""), "{got:?}");
        assert!(
            !got.iter().any(|t| t.contains("compatibility_date")),
            "{got:?}"
        );
        assert!(!got.iter().any(|t| t.contains("PUBLIC_NOTE")), "{got:?}");
        assert!(!got.iter().any(|t| t.contains("kv_namespaces")), "{got:?}");
        assert!(!got.iter().any(|t| t.contains("deadbeef")), "{got:?}");
        assert!(!got.iter().any(|t| t.contains("2026-11-01")), "{got:?}");
        assert_eq!(chunks[0].line, 1, "values keep their line: {got:?}");
    }

    #[test]
    fn json_falls_back_to_lines_when_not_well_formed() {
        // Trailing commas (jsonc) must fail safe: the old whole-line
        // behavior, never silence.
        let chunks = json_chunks("data.json", "{\"note\": \"hello\",}");
        assert!(
            chunks.iter().any(|c| c.text.contains("hello")),
            "{chunks:?}"
        );
    }

    #[test]
    fn svg_reads_title_and_desc_as_well_as_text() {
        let chunks = svg_chunks(
            "icon.svg",
            "<svg><title>fuck icon</title><desc>a small loaf</desc>\
             <text>hi</text><textPath>not a text element</textPath></svg>",
        );
        let got: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
        assert!(got.contains(&"fuck icon"), "{got:?}");
        assert!(got.contains(&"a small loaf"), "{got:?}");
        assert!(got.contains(&"hi"), "{got:?}");
        assert!(!got.iter().any(|t| t.contains("textPath")), "{got:?}");
    }

    #[test]
    fn inline_scripts_extract_like_bundles_and_json_ld_like_json() {
        let chunks = html_chunks(
            "public/index.html",
            "<html><head>\n\
             <script type=\"application/ld+json\">\n\
             {\"@context\": \"https://schema.org\", \"name\": \"ld loaf\"}\n\
             </script>\n\
             <script type=\"text/template\"><p>not code</p></script>\n\
             </head><body>\n\
             <script>\n\
             const greeting = 'hi fuck';\n\
             </script>\n\
             <script>const early = \"ends\";</script>\n\
             <p>after</p></body></html>",
        );
        let got = texts(&chunks);
        // Bundle-style strings with file lines.
        assert!(
            got.contains(&("public/index.html", 8, "hi fuck")),
            "{got:?}"
        );
        assert!(got.contains(&("public/index.html", 10, "ends")), "{got:?}");
        // JSON-LD: values in, keys and URLs out.
        assert!(got.iter().any(|(_, _, t)| *t == "ld loaf"), "{got:?}");
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("schema.org")),
            "{got:?}"
        );
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("@context")),
            "{got:?}"
        );
        // Unknown script types stay skipped.
        assert!(
            !got.iter().any(|(_, _, t)| t.contains("not code")),
            "{got:?}"
        );
        // The page after the scripts still reads.
        assert!(got.iter().any(|(_, _, t)| *t == "after"), "{got:?}");
    }
}
