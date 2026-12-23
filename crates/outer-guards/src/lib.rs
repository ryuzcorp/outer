//! Pure guard functions for Outer: redirect targets, well-known paths,
//! attribution sanitizers, slug rules, host mapping and plan-limit checks.
//!
//! Moved verbatim (logic-identical) out of the `outer` crate so the pure
//! rules live in one dependency-free place. `outer` delegates to everything
//! here; the unit tests there still pin the behavior end to end. There is
//! exactly one copy of each number and rule: the table below, not a second
//! one in `outer`.
//!
//! The `#[cfg(test)]` module below pins the high-value invariants with
//! deterministic tables over boundary inputs. Behaviors no pure unit test
//! can cover by construction:
//! - the `/.well-known/` serving path behind the lexical check (base
//!   canonicalization, `O_NOFOLLOW` open, `/proc/self/fd` verification):
//!   filesystem behavior covered by `outer`'s `serve_well_known_file`
//!   integration tests instead.
//! - the async quota call sites (`apps::create_inner`, `check_build_quota`,
//!   the storage sweep): the DB reads are not pure, so the tests below pin
//!   the pure predicates they decide on ([`app_quota_refuses`],
//!   [`build_quota_refuses`], [`storage_freezes`]) at every `u64` edge.
//! - brand filtering in `validate_slug`: an extra refusal on top of the
//!   covered core, pinned by `outer`'s slug unit tests.

#![forbid(unsafe_code)]

// ---------------------------------------------------------------------------
// Post-sign-in redirect targets (`outer::http::console::safe_next`)
// ---------------------------------------------------------------------------

/// Whether `next` holds a scheme separator (`://`) anywhere: a plain
/// byte-window scan, exactly `next.contains("://")`. Written out so the
/// check reads the same on bytes and on chars; the unit tests below pin the
/// equivalence on both sides of every boundary (`":/"`, `"://"`, `"://"`
/// mid-path).
fn has_scheme_sep(next: &str) -> bool {
    next.as_bytes().windows(3).any(|w| w == b"://")
}

/// The post-sign-in destination a `next` form field names: only a local
/// path (starts with a single `/`, no `//`, no `\`, no scheme, no control
/// characters). Anything else falls back to `/console`, so an attacker
/// cannot turn sign-in into an open redirect.
pub fn safe_next(next: Option<&str>) -> String {
    let Some(next) = next else {
        return "/console".to_string();
    };
    let local = next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !has_scheme_sep(next)
        && !next.chars().any(char::is_control);
    if local {
        next.to_string()
    } else {
        "/console".to_string()
    }
}

// ---------------------------------------------------------------------------
// Operator well-known dir remainder (`outer::http::valid_well_known_rest`)
// ---------------------------------------------------------------------------

/// Longest raw remainder served from the operator well-known dir.
pub const WELL_KNOWN_MAX_REST_BYTES: usize = 256;
/// Most `/`-separated segments in a served remainder.
pub const WELL_KNOWN_MAX_SEGMENTS: usize = 4;

/// The raw remainder must be at most 256 bytes in at most 4 `/`-separated
/// segments of `[A-Za-z0-9._-]+`, none empty and none `.`/`..`. Raw means
/// still percent-encoded here (`%` is not in the alphabet), so an encoded
/// traversal (`%2e%2e`) never decodes into anything else.
pub fn valid_well_known_rest(rest: &str) -> bool {
    // Byte-level split: a byte `/` can never appear inside a multi-byte
    // UTF-8 sequence, so this splits exactly like `rest.split('/')`.
    // Pinned by the well-known unit tests in `outer`.
    let bytes = rest.as_bytes();
    if bytes.is_empty() || bytes.len() > WELL_KNOWN_MAX_REST_BYTES {
        return false;
    }
    let mut segments = 0;
    for segment in bytes.split(|b| *b == b'/') {
        segments += 1;
        if segments > WELL_KNOWN_MAX_SEGMENTS {
            return false;
        }
        if segment.is_empty() || segment == b"." || segment == b".." {
            return false;
        }
        if !segment
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'.' || *b == b'_')
        {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Attribution sanitizers (`outer::auth::attribution`)
// ---------------------------------------------------------------------------

/// Longest value ever stored. Tags truncate here; hosts and langs drop past
/// it (see [`sanitize_host`]).
pub const MAX_LEN: usize = 64;

fn is_tag_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '~')
}

/// A campaign tag: trimmed, dropped entirely when any char falls outside
/// `[A-Za-z0-9._~-]`, then truncated to [`MAX_LEN`] chars. Validation runs
/// on the whole value first, so a bad char past the cap still drops it.
pub fn sanitize_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.chars().all(is_tag_char) {
        return None;
    }
    Some(trimmed.chars().take(MAX_LEN).collect())
}

/// A referring host: trimmed, lowercased, one trailing dot stripped (the
/// FQDN root, not a different domain). Must be a dotted hostname of at
/// most [`MAX_LEN`] chars whose labels are `[a-z0-9-]` without leading or
/// trailing hyphens; all-numeric hosts (IPv4) and numeric final labels
/// (a port that slipped through, a version string) are not referrers.
/// Anything else (ports, paths, single labels, overlong) drops the value.
pub fn sanitize_host(raw: &str) -> Option<String> {
    let lower = raw.trim().to_lowercase();
    let host = lower.strip_suffix('.').unwrap_or(&lower);
    // A byte `.` can never appear inside a multi-byte UTF-8 sequence, so
    // splitting on `.` agrees byte-wise and char-wise either way.
    let hb = host.as_bytes();
    if hb.is_empty() || hb.len() > MAX_LEN || !hb.contains(&b'.') {
        return None;
    }
    let mut all_numeric = true;
    let labels_ok = host.split('.').all(|label| {
        let label_ok = !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if label_ok && !label.chars().all(|c| c.is_ascii_digit()) {
            all_numeric = false;
        }
        label_ok
    });
    if !labels_ok || all_numeric {
        return None;
    }
    if host
        .rsplit('.')
        .next()
        .is_some_and(|tld| tld.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(host.to_string())
}

/// A page language: only the site's own locales survive.
pub fn sanitize_lang(raw: &str) -> Option<String> {
    match raw.trim().to_lowercase().as_str() {
        "en" | "pl" | "es" => Some(raw.trim().to_lowercase()),
        _ => None,
    }
}

/// An OAuth client name: server-side text, so the gate is light but real.
/// Control characters and `<> &"'` never survive (names render into admin
/// HTML and audit text); runs of whitespace collapse to one space; then
/// trim and truncate to [`MAX_LEN`] chars, and trim the tail once more —
/// the cut can land on a collapsed space, and stored names never end in
/// whitespace. `None` when nothing remains.
/// Names like `Flow App` keep their space.
pub fn sanitize_via(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut last_was_space = true;
    for c in raw.chars() {
        if matches!(c, '<' | '>' | '&' | '"' | '\'') {
            continue;
        }
        if c.is_whitespace() {
            if !last_was_space {
                cleaned.push(' ');
                last_was_space = true;
            }
            continue;
        }
        // Remaining controls (NUL and friends) never survive.
        if c.is_control() {
            continue;
        }
        cleaned.push(c);
        last_was_space = false;
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    // The head is clean (trimmed above, and the cut only shortens the
    // tail), so trimming the end cannot empty the value.
    Some(
        trimmed
            .chars()
            .take(MAX_LEN)
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// Slugs and app-host mapping (`outer::apps::slug`, `outer::http::proxy`)
// ---------------------------------------------------------------------------

/// Slugs that would collide with platform routes or invite abuse (spec §7.1).
/// Checked before the shape rule so the error names the real problem.
/// `console` and friends are refused even though no route serves them yet:
/// a `console.outer.now` app would look official enough to phish with.
pub const RESERVED_SLUGS: &[&str] = &[
    "www",
    "mcp",
    "api",
    // Hosted Noite routes `id.<apps domain>` to Noite ID and refuses the slug.
    "id",
    "app",
    "git",
    "admin",
    "auth",
    "oauth",
    "login",
    "billing",
    "docs",
    "help",
    "status",
    "mail",
    "static",
    "cdn",
    "outer",
    "abuse",
    "ilha",
    "ssh",
    "console",
    "keys",
    "account",
    "dashboard",
    "studio",
    "support",
    "security",
    "privacy",
    "terms",
];

/// The host suffix marking a preview: `<slug>--preview.<apps_domain>`.
/// One DNS label, so `*.outer.now` covers `<slug>--preview.outer.now`.
pub const PREVIEW_HOST_SUFFIX: &str = "--preview";

/// The host infix marking a Studio artboard frame pool hostname:
/// `sNN--artboard.<apex>` (the apex is Outer's own domain in production).
/// A tenant app called `foo--artboard` would share an origin class with
/// Studio's frames, so the suffix refuses like the preview suffix. Bare
/// `artboard` stays claimable: only the `*--artboard` class collides.
pub const ARTBOARD_HOST_SUFFIX: &str = "--artboard";

/// Whether `slug` is refused before the shape rule: on the reserved list,
/// or carrying the preview or artboard suffix (a live app there would
/// collide with its own preview hostname or Studio's artboard frames).
pub fn slug_is_reserved(slug: &str) -> bool {
    RESERVED_SLUGS.contains(&slug)
        || slug.ends_with(PREVIEW_HOST_SUFFIX)
        || slug.ends_with(ARTBOARD_HOST_SUFFIX)
}

fn slug_edge_ok(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

/// Noite's slug shape rule without the regex engine: `^[a-z0-9]` then up to
/// 46 `[a-z0-9-]`, then `[a-z0-9]`, 48 bytes max. Exactly what
/// `validate_slug` enforced through its compiled regex: one leading and one
/// trailing ASCII lowercase/digit, middle bytes ASCII lowercase/digit/hyphen.
/// Non-ASCII input is all multi-byte, so the byte-length cap plus the
/// first-byte class check refuse it exactly like the regex did.
pub fn slug_shape_ok(slug: &str) -> bool {
    let b = slug.as_bytes();
    if b.is_empty() || b.len() > 48 {
        return false;
    }
    if !slug_edge_ok(b[0]) {
        return false;
    }
    if b.len() == 1 {
        return true;
    }
    if !slug_edge_ok(b[b.len() - 1]) {
        return false;
    }
    b[1..b.len() - 1]
        .iter()
        .all(|c| *c == b'-' || slug_edge_ok(*c))
}

/// The single label in front of the apps domain, if the host is exactly
/// `<slug>.<apps_domain>`.
pub fn slug_for(host: &str, apps_domain: &str) -> Option<String> {
    let domain = apps_domain.trim().trim_matches('.').to_lowercase();
    let host = host.trim().trim_matches('.').to_lowercase();
    let slug = host.strip_suffix(&domain)?.strip_suffix('.')?;
    if slug.is_empty() || slug.contains('.') {
        return None;
    }
    Some(slug.to_string())
}

// ---------------------------------------------------------------------------
// Plan limits (spec §3, owner-set 2026-10-26): the one table
// ---------------------------------------------------------------------------

/// Free unless the `user` row says `pro`.
pub fn is_pro(plan: &str) -> bool {
    plan == "pro"
}

/// App slots: Free 2, Pro 20. Enforced in `apps::create` and the MCP early check.
pub const FREE_APPS: u64 = 2;
/// App slots: Free 2, Pro 20. Enforced in `apps::create` and the MCP early check.
pub const PRO_APPS: u64 = 20;

/// Code changes per UTC day: Free 40, Pro 1,000 (fair use).
pub const FREE_CHANGES_PER_DAY: u64 = 40;
/// Code changes per UTC day: Free 40, Pro 1,000 (fair use).
pub const PRO_CHANGES_PER_DAY: u64 = 1_000;

/// Build minutes per UTC day: Free 30, Pro 300. Charged from the deploy
/// pipeline's install+build wall time; a build in flight always finishes.
pub const FREE_BUILD_MINUTES_PER_DAY: u64 = 30;
/// Build minutes per UTC day: Free 30, Pro 300. Charged from the deploy
/// pipeline's install+build wall time; a build in flight always finishes.
pub const PRO_BUILD_MINUTES_PER_DAY: u64 = 300;

pub fn app_limit(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_APPS
    } else {
        FREE_APPS
    }
}

pub fn change_limit(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_CHANGES_PER_DAY
    } else {
        FREE_CHANGES_PER_DAY
    }
}

pub fn build_minutes_limit(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_BUILD_MINUTES_PER_DAY
    } else {
        FREE_BUILD_MINUTES_PER_DAY
    }
}

/// The build-minutes cap in ms, for comparing against `usage_day.build_ms`.
pub fn build_ms_limit(plan: &str) -> u64 {
    build_minutes_limit(plan) * 60_000
}

/// Free fleets sleep after 15 minutes idle (cold start on next request).
/// The sweep's startup guard stays on the host value, so a fleet younger
/// than that never sleeps whatever the plan says.
pub const FREE_SLEEP_AFTER: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Pro fleets keep the existing keep-warm behaviour; a Pro app without
/// keep-warm keeps the current host idle time (the `OUTER_SLEEP_AFTER_S`
/// default, 30 minutes), passed in by the caller.
pub fn sleep_after(plan: &str, pro_default: std::time::Duration) -> std::time::Duration {
    if is_pro(plan) {
        pro_default
    } else {
        FREE_SLEEP_AFTER
    }
}

/// Collaborators per app: Pro-only, up to 10 per app. Downgrade keeps the
/// rows; every collaborator pauses until upgrade.
pub const FREE_COLLABORATORS: u64 = 0;
/// Collaborators per app: Pro-only, up to 10 per app. Downgrade keeps the
/// rows; every collaborator pauses until upgrade.
pub const PRO_COLLABORATORS: u64 = 10;

pub fn collaborator_limit(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_COLLABORATORS
    } else {
        FREE_COLLABORATORS
    }
}

/// Agent-action log, metrics and error history: Free 24 h, Pro 30 days.
pub const FREE_LOG_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
/// Agent-action log, metrics and error history: Free 24 h, Pro 30 days.
pub const PRO_LOG_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub fn log_retention_ms(plan: &str) -> i64 {
    if is_pro(plan) {
        PRO_LOG_RETENTION_MS
    } else {
        FREE_LOG_RETENTION_MS
    }
}

/// Daily D1 dumps kept: Free 3, Pro 30 (any-day restore from the kept set).
pub const FREE_BACKUPS_KEEP: i64 = 3;
/// Daily D1 dumps kept: Free 3, Pro 30 (any-day restore from the kept set).
pub const PRO_BACKUPS_KEEP: i64 = 30;

pub fn backups_keep(plan: &str) -> i64 {
    if is_pro(plan) {
        PRO_BACKUPS_KEEP
    } else {
        FREE_BACKUPS_KEEP
    }
}

/// D1 bytes per app: Free 100 MB, Pro 5 GB. Writes refused at the cap;
/// nothing is ever deleted.
pub const FREE_D1_BYTES: u64 = 100 * 1024 * 1024;
/// D1 bytes per app: Free 100 MB, Pro 5 GB. Writes refused at the cap;
/// nothing is ever deleted.
pub const PRO_D1_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// R2 bytes per app: Free 250 MB, Pro 25 GB. Writes refused at the cap;
/// nothing is ever deleted.
pub const FREE_R2_BYTES: u64 = 250 * 1024 * 1024;
/// R2 bytes per app: Free 250 MB, Pro 25 GB. Writes refused at the cap;
/// nothing is ever deleted.
pub const PRO_R2_BYTES: u64 = 25 * 1024 * 1024 * 1024;

pub fn d1_cap_bytes(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_D1_BYTES
    } else {
        FREE_D1_BYTES
    }
}

pub fn r2_cap_bytes(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_R2_BYTES
    } else {
        FREE_R2_BYTES
    }
}

/// Requests per calendar month: Free soft 100k, Pro soft 5M. At the cap the
/// owner gets one email per month with an upgrade ask; the app keeps
/// serving. No pausing.
pub const FREE_REQUESTS_PER_MONTH: u64 = 100_000;
/// Requests per calendar month: Free soft 100k, Pro soft 5M. At the cap the
/// owner gets one email per month with an upgrade ask; the app keeps
/// serving. No pausing.
pub const PRO_REQUESTS_PER_MONTH: u64 = 5_000_000;

/// Past this multiple of the monthly cap the operator reviews the app by
/// hand. Documented, never automatic.
pub const REQUESTS_ABUSE_MULTIPLE: u64 = 10;

pub fn requests_cap(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_REQUESTS_PER_MONTH
    } else {
        FREE_REQUESTS_PER_MONTH
    }
}

/// Notification emails per owner account per UTC day, counted per delivered
/// recipient email (feature F3): Free 20, Pro 500. The app's owner and its
/// opted-in collaborators share the owner's budget; over the cap the
/// endpoint refuses with `notify_limit` linking the plans page.
pub const FREE_NOTIFY_PER_DAY: u64 = 20;
/// Notification emails per owner account per UTC day, counted per delivered
/// recipient email (feature F3): Free 20, Pro 500.
pub const PRO_NOTIFY_PER_DAY: u64 = 500;

pub fn notify_limit(plan: &str) -> u64 {
    if is_pro(plan) {
        PRO_NOTIFY_PER_DAY
    } else {
        FREE_NOTIFY_PER_DAY
    }
}

/// Share of the platform's monthly email budget (`EMAIL_MONTHLY_CAP`,
/// shared with sign-in codes) notify may consume before it stops to leave
/// room for sign-in: at half the cap the endpoint refuses with 503
/// `notify_unavailable` until the next UTC month.
pub const NOTIFY_SHARE_OF_EMAIL_BUDGET: f64 = 0.5;

// ---------------------------------------------------------------------------
// Quota admission predicates: the pure comparisons the async call sites
// decide on. `apps::create_inner` refuses when `used >= app_limit`,
// `check_build_quota` when `used_ms >= build_ms_limit`, and the storage
// sweep freezes when either usage exceeds its cap.
// ---------------------------------------------------------------------------

/// App-count quota: at or over the limit is refused, for all values.
pub fn app_quota_refuses(used: u64, limit: u64) -> bool {
    used >= limit
}

/// Build-minutes quota: at or over the limit (in ms) is refused, for all values.
pub fn build_quota_refuses(used_ms: u64, limit_ms: u64) -> bool {
    used_ms >= limit_ms
}

/// Storage freeze: over either cap freezes the app read-only, for all values.
/// At exactly the cap the app still serves; the sweep freezes past it.
pub fn storage_freezes(d1: u64, d1_cap: u64, r2: u64, r2_cap: u64) -> bool {
    d1 > d1_cap || r2 > r2_cap
}

// ---------------------------------------------------------------------------
// Deterministic unit tests (`cargo test -p outer-guards`).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_next_falls_back() {
        assert_eq!(safe_next(None), "/console");
        assert_eq!(safe_next(Some("//evil.com/x")), "/console");
        assert_eq!(safe_next(Some("https://evil.com/")), "/console");
        assert_eq!(safe_next(Some("/console?ok=1")), "/console?ok=1");
    }
    #[test]
    fn scheme_scan_matches_contains_on_boundaries() {
        for s in [
            "", ":", ":/", "://", "a://b", "/a://b", "http://x", "/:/", ":::",
        ] {
            assert_eq!(has_scheme_sep(s), s.contains("://"), "{s:?}");
        }
        assert_eq!(safe_next(Some("/a://b")), "/console");
        assert_eq!(safe_next(Some("/a:/b")), "/a:/b");
    }

    #[test]
    fn slug_shape_matches_documented_rule() {
        assert!(slug_shape_ok("a"));
        assert!(slug_shape_ok("my-app-2"));
        assert!(slug_shape_ok(&"a".repeat(48)));
        assert!(!slug_shape_ok(""));
        assert!(!slug_shape_ok("A"));
        assert!(!slug_shape_ok("-a"));
        assert!(!slug_shape_ok("a-"));
        assert!(!slug_shape_ok(&"a".repeat(49)));
        assert!(!slug_shape_ok("a.b"));
        assert!(!slug_shape_ok("é"));
        assert!(!slug_shape_ok("café"));
        assert!(slug_is_reserved("console"));
        assert!(slug_is_reserved("www"));
        assert!(slug_is_reserved("foo--preview"));
        assert!(slug_is_reserved("foo--artboard"));
        assert!(slug_is_reserved("s01--artboard"));
        assert!(!slug_is_reserved("my-app"));
        assert!(!slug_is_reserved("artboard"));
        assert!(!slug_is_reserved("my-artboard"));
    }

    #[test]
    fn quota_predicates_agree_with_call_sites() {
        assert!(app_quota_refuses(2, 2));
        assert!(!app_quota_refuses(1, 2));
        assert!(build_quota_refuses(1_800_000, 1_800_000));
        assert!(!storage_freezes(100, 100, 50, 50));
        assert!(storage_freezes(101, 100, 50, 50));
        assert_eq!(build_ms_limit("pro"), 18_000_000);
        assert_eq!(build_ms_limit("free"), 1_800_000);
    }

    #[test]
    fn non_ascii_inputs_behave() {
        // Non-ASCII bytes never form `/`, `\` or `://` (UTF-8 continuation
        // bytes are all ≥ 0x80), so non-ASCII paths stay local; but U+0080+
        // controls and DEL still refuse, exactly like ASCII controls.
        assert_eq!(safe_next(Some("/é")), "/é");
        assert_eq!(safe_next(Some("/\u{85}")), "/console");
        assert_eq!(safe_next(Some("/\u{7f}")), "/console");
        assert_eq!(safe_next(Some("é")), "/console");
        // Non-ASCII is outside every sanitizer alphabet; `to_lowercase`
        // expansions (`İ` → `i̇`) cannot smuggle a valid value through.
        assert_eq!(sanitize_tag("aé"), None);
        assert_eq!(sanitize_host("münchen.de"), None);
        assert_eq!(sanitize_host("İ.de"), None);
        assert!(!slug_shape_ok("ä"));
        // Non-ASCII whitespace still collapses; the host map lowercases.
        assert_eq!(sanitize_via("a\u{85}b"), Some("a b".to_string()));
        assert_eq!(sanitize_via("a b"), Some("a b".to_string()));
        assert_eq!(slug_for("A.outer.now", "outer.now"), Some("a".to_string()));
    }

    #[test]
    fn caps_reject_overlong_values() {
        assert_eq!(sanitize_tag(&"a".repeat(65)), Some("a".repeat(64)));
        assert_eq!(sanitize_tag(&"a".repeat(64)), Some("a".repeat(64)));
        assert_eq!(sanitize_host(&format!("{}.de", "a".repeat(62))), None);
        assert_eq!(
            sanitize_host(&format!("{}.de", "a".repeat(60))),
            Some(format!("{}.de", "a".repeat(60)))
        );
        assert!(!valid_well_known_rest(&"a".repeat(257)));
        assert!(valid_well_known_rest(&"a".repeat(256)));
        assert!(!slug_shape_ok(&"a".repeat(49)));
    }

    #[test]
    fn safe_next_results_are_local_or_fallback() {
        // Independent of the implementation: an accepted value must be a
        // same-origin local path, anything else must be the fallback.
        for raw in [
            None,
            Some(""),
            Some("/"),
            Some("/console"),
            Some("/a"),
            Some("/a/b?x=1#y"),
            Some("/%2f"),
            Some("/a:/b"),
            Some("//"),
            Some("///evil"),
            Some("//evil.com/x"),
            Some("https://evil.com/"),
            Some("http://x"),
            Some("/a://b"),
            Some("/a\\b"),
            Some("\\/a"),
            Some("a/b"),
            Some("/a\nb"),
            Some("/a\tb"),
            Some("/\u{7f}"),
        ] {
            let out = safe_next(raw);
            if out != "/console" {
                assert!(out.starts_with('/') && !out.starts_with("//"), "{raw:?}");
                assert!(!out.contains('\\'), "{raw:?}");
                assert!(!out.contains("://"), "{raw:?}");
                assert!(!out.chars().any(char::is_control), "{raw:?}");
            }
        }
        assert_eq!(safe_next(None), "/console");
        assert_eq!(safe_next(Some("/console")), "/console");
        assert_eq!(safe_next(Some("/a?next=/console")), "/a?next=/console");
        assert_eq!(safe_next(Some("///")), "/console");
    }

    #[test]
    fn well_known_rest_matches_char_level_rule() {
        // Independent oracle: a char-level split with the documented rule,
        // cross-checked against the byte-level production split.
        fn oracle(rest: &str) -> bool {
            if rest.is_empty() || rest.len() > WELL_KNOWN_MAX_REST_BYTES {
                return false;
            }
            let mut n = 0;
            for seg in rest.split('/') {
                n += 1;
                if n > WELL_KNOWN_MAX_SEGMENTS
                    || seg.is_empty()
                    || seg == "."
                    || seg == ".."
                    || !seg
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
                {
                    return false;
                }
            }
            true
        }
        let long_ok = "a".repeat(256);
        let long_bad = "a".repeat(257);
        let four = ["a"; 4].join("/");
        let five = ["a"; 5].join("/");
        for rest in [
            "",
            "/",
            "a",
            "A-0_.x",
            ".foo",
            "...",
            "a/",
            "/a",
            "a//b",
            ".",
            "..",
            "a/./b",
            "a/../b",
            "%2e%2e",
            "a%2fb",
            "a%b",
            "a b",
            "é",
            "a/é",
            long_ok.as_str(),
            long_bad.as_str(),
            four.as_str(),
            five.as_str(),
        ] {
            assert_eq!(valid_well_known_rest(rest), oracle(rest), "{rest:?}");
        }
        assert!(valid_well_known_rest("a/b/c/d"));
        assert!(!valid_well_known_rest("a/b/c/d/e"));
        assert!(!valid_well_known_rest("%2e%2e"));
    }

    #[test]
    fn slug_rules_match_independent_shape() {
        // Independent oracle for the shape half: char-based edges instead
        // of the production byte indexing.
        fn shape(s: &str) -> bool {
            if s.is_empty() || s.len() > 48 {
                return false;
            }
            let edge = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
            let mut chars = s.chars();
            if !chars.next().is_some_and(edge) {
                return false;
            }
            if s.chars().count() == 1 {
                return true;
            }
            if !chars.next_back().is_some_and(edge) {
                return false;
            }
            chars.all(|c| c == '-' || edge(c))
        }
        let max = "a".repeat(48);
        let max_bad_edge = format!("{}-", "a".repeat(47));
        for s in [
            "a",
            "0",
            "my-app-2",
            "a0",
            "0a",
            "A",
            "-a",
            "a-",
            "-",
            "a_b",
            "a.b",
            "a/b",
            "a b",
            "",
            "é",
            "aé",
            max.as_str(),
            max_bad_edge.as_str(),
        ] {
            assert_eq!(slug_shape_ok(s), shape(s), "{s:?}");
        }
        assert!(!slug_shape_ok(&"a".repeat(49)));
        // Reserved names refuse before the shape rule; ordinary names pass.
        for reserved in RESERVED_SLUGS {
            assert!(slug_is_reserved(reserved), "{reserved:?}");
        }
        assert!(!slug_is_reserved("my-app"));
        assert!(!slug_is_reserved(""));
        assert!(!slug_is_reserved("X--PREVIEW"));
        assert!(slug_is_reserved("x--preview"));
    }

    #[test]
    fn slug_for_maps_single_labels() {
        let domain = "apps.example";
        let max = "a".repeat(48);
        for slug in ["a", "my-app-2", "0", max.as_str()] {
            assert_eq!(
                slug_for(&format!("{slug}.{domain}"), domain),
                Some(slug.to_string()),
                "{slug:?}"
            );
        }
        // Apex, multi-label, empty and off-domain hosts map to nothing.
        assert_eq!(slug_for(domain, domain), None);
        assert_eq!(slug_for("", domain), None);
        assert_eq!(slug_for("a.b.apps.example", domain), None);
        assert_eq!(slug_for("a.other.example", domain), None);
        assert_eq!(slug_for("a.apps.example:443", domain), None);
        // Normalization is case-insensitive with dots trimmed.
        assert_eq!(slug_for("A.APPS.EXAMPLE", domain), Some("a".to_string()));
        assert_eq!(
            slug_for("a.apps.example.", ".apps.example."),
            Some("a".to_string())
        );
    }

    #[test]
    fn attribution_bounds_hold() {
        // Tags: whole-value validation runs before the 64-char cut, so a
        // bad char past the cap still drops the value.
        assert_eq!(sanitize_tag(&format!("{}!", "a".repeat(64))), None);
        assert_eq!(sanitize_tag("  abc  "), Some("abc".to_string()));
        assert_eq!(sanitize_tag("   "), None);
        assert_eq!(sanitize_tag("a/b"), None);
        assert_eq!(sanitize_tag("a~b.c-d_e0"), Some("a~b.c-d_e0".to_string()));
        // Hosts: fold case, strip one trailing dot, refuse the rest.
        assert_eq!(
            sanitize_host("Example.COM."),
            Some("example.com".to_string())
        );
        assert_eq!(sanitize_host("  a.de  "), Some("a.de".to_string()));
        assert_eq!(sanitize_host("localhost"), None);
        assert_eq!(sanitize_host("a.de:8080"), None);
        assert_eq!(sanitize_host("1.2.3.4"), None);
        assert_eq!(sanitize_host("a.123"), None);
        assert_eq!(sanitize_host("-a.de"), None);
        assert_eq!(sanitize_host("a-.de"), None);
        assert_eq!(sanitize_host(""), None);
        assert_eq!(sanitize_host(&format!("{}.de", "a".repeat(64))), None);
        // Langs: only the site locales survive, trimmed and folded.
        assert_eq!(sanitize_lang("EN"), Some("en".to_string()));
        assert_eq!(sanitize_lang(" es "), Some("es".to_string()));
        assert_eq!(sanitize_lang("de"), None);
        assert_eq!(sanitize_lang(""), None);
        // Via: markup and controls never survive, runs of whitespace
        // collapse, and the post-cut tail trims again.
        assert_eq!(sanitize_via("a<b>c&d\"e'f"), Some("abcdef".to_string()));
        assert_eq!(sanitize_via("a  b\tc"), Some("a b c".to_string()));
        assert_eq!(sanitize_via("<>"), None);
        assert_eq!(sanitize_via("   "), None);
        assert_eq!(
            sanitize_via(&format!("{} b", "a".repeat(64))),
            Some("a".repeat(64))
        );
        assert_eq!(
            sanitize_via(&format!("{}  b", "a".repeat(63))),
            Some("a".repeat(63))
        );
    }

    #[test]
    fn quota_edges_hold_at_extremes() {
        assert!(app_quota_refuses(0, 0));
        assert!(!app_quota_refuses(0, 1));
        assert!(app_quota_refuses(u64::MAX, u64::MAX));
        assert!(!app_quota_refuses(u64::MAX - 1, u64::MAX));
        assert!(build_quota_refuses(u64::MAX, u64::MAX));
        assert!(!build_quota_refuses(u64::MAX - 1, u64::MAX));
        assert!(!storage_freezes(u64::MAX, u64::MAX, u64::MAX, u64::MAX));
        assert!(storage_freezes(u64::MAX, u64::MAX - 1, 0, 0));
        assert!(storage_freezes(0, 0, 1, 0));
        // Unknown plans fall back to Free everywhere; `is_pro` is exact.
        for plan in ["", "free", "team", "enterprise", "Pro", "pro "] {
            assert!(!is_pro(plan), "{plan:?}");
            assert_eq!(app_limit(plan), FREE_APPS);
            assert_eq!(change_limit(plan), FREE_CHANGES_PER_DAY);
            assert_eq!(build_minutes_limit(plan), FREE_BUILD_MINUTES_PER_DAY);
            assert_eq!(collaborator_limit(plan), FREE_COLLABORATORS);
            assert_eq!(log_retention_ms(plan), FREE_LOG_RETENTION_MS);
            assert_eq!(backups_keep(plan), FREE_BACKUPS_KEEP);
            assert_eq!(d1_cap_bytes(plan), FREE_D1_BYTES);
            assert_eq!(r2_cap_bytes(plan), FREE_R2_BYTES);
            assert_eq!(requests_cap(plan), FREE_REQUESTS_PER_MONTH);
            assert_eq!(notify_limit(plan), FREE_NOTIFY_PER_DAY);
        }
        assert!(is_pro("pro"));
        let pro_default = std::time::Duration::from_secs(123);
        assert_eq!(sleep_after("free", pro_default), FREE_SLEEP_AFTER);
        assert_eq!(sleep_after("pro", pro_default), pro_default);
        // The approved 2026-10-26 table values; the ms conversion cannot
        // overflow.
        assert_eq!(build_ms_limit("pro"), PRO_BUILD_MINUTES_PER_DAY * 60_000);
        assert_eq!(build_ms_limit("team"), FREE_BUILD_MINUTES_PER_DAY * 60_000);
        assert_eq!(
            PRO_BUILD_MINUTES_PER_DAY.checked_mul(60_000),
            Some(18_000_000)
        );
        assert_eq!(
            FREE_BUILD_MINUTES_PER_DAY.checked_mul(60_000),
            Some(1_800_000)
        );
    }
}
