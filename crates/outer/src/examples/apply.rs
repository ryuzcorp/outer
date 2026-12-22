//! Plan an example apply onto an app tree: the pure half of `add_example`.
//!
//! [`plan_apply`] takes the app's head tree (path → full text), the app's
//! template id, the known examples, and the requested names, and returns the
//! file writes for one commit — or a refusal naming what to fix by hand.
//! No filesystem or git here, so the TypeScript apply engine (slice T,
//! `scripts/apply-example.ts`) and this one stay byte-identical on the same
//! inputs: every formatting rule is pinned below and by the shared golden
//! fixtures in `tests/fixtures/apply/` (a verbatim copy of vice's
//! `scripts/apply-fixtures/`), including every refusal message byte for byte.
//! Formatting rules (both engines must match exactly):
//!
//! - Nav items insert above the `// vice:nav-items` marker at the marker's
//!   own indentation, one per line:
//!   `{ href: "/photos", label: "Photos", icon: Camera },`.
//! - Nav icons merge into the braces on the `// vice:nav-icons` line,
//!   deduplicated and sorted byte-wise, joined with `", "`. An href already
//!   in the file is skipped. Nav is app-only: a website apply with nav
//!   refuses.
//! - Binding lines insert above the `// vice:bindings` marker at the
//!   marker's own indentation, one key per line:
//!   `r2_buckets: [{ binding: "PHOTOS", bucket_name: "photos" }],`.
//!   Object keys sort byte-wise; entries join with `", "`. A rendered line
//!   past 100 columns (with the marker's indentation) wraps oxfmt-style: one
//!   property per line with trailing commas. Keys insert in byte-wise order
//!   per example. A key already in the file skips when its normalised value
//!   is equal, refuses when it differs.
//!   `dependencies` is not supported: an `example.json` carrying it is
//!   rejected by the loader, and neither engine touches `package.json`
//!   (merging it needs order-preserving edits neither engine does, and
//!   re-serialising would reorder the user's file). `package.json` is still
//!   read: the tree must carry the `ilha`, `@ilha/ui-sdk`, and `coatx`
//!   dependencies (see [`LEGACY_APP_REFUSAL`]), or the apply refuses up front.
//! - `packages` declares minimum template-package versions
//!   (`{ coatx: ">=0.1.0-beta.3" }`): before writing anything, each
//!   resolved example's minimums are checked against the app's installed
//!   versions — authoritatively the resolved version from `bun.lock`
//!   (bun writes trailing commas, so the lock parses as JSONC), falling
//!   back to the `package.json` range's lower bound only when there is no
//!   usable lockfile (and saying so). A shortfall refuses with the
//!   package, the required and found versions, and how to upgrade.
//! - Migrations (`db/migrations/NNNN_*.sql`) renumber to the next free
//!   numbers after the app's highest existing migration number, keeping
//!   their relative (byte-wise path) order. Numbers pad to at least 4
//!   digits (`1` → `0001`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

/// One nav entry an example declares in `example.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavItem {
    pub href: String,
    pub label: String,
    pub icon: String,
}

/// One example as the apply engine sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExampleInput {
    pub name: String,
    /// `"app"` or `"website"`.
    pub template: String,
    /// Other examples, applied first when missing.
    pub requires: Vec<String>,
    /// App-only nav entries.
    pub nav: Vec<NavItem>,
    /// `d1_databases` / `r2_buckets`: key → entries of string pairs.
    pub bindings: BTreeMap<String, Vec<BTreeMap<String, String>>>,
    /// Minimum template-package versions, e.g. `{ coatx: ">=0.1.0-beta.3" }`.
    pub packages: BTreeMap<String, String>,
    /// App-relative path → full text, byte-wise sorted.
    pub files: Vec<(String, String)>,
}

/// What one successful apply writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPlan {
    /// Newly applied example names, requires first.
    pub added: Vec<String>,
    /// Every written path, byte-wise sorted.
    pub files: Vec<String>,
    /// Nav hrefs inserted by this apply.
    pub nav: Vec<String>,
    /// Path → new full text.
    pub writes: Vec<(String, String)>,
}

/// A refusal: invalid input or a tree the engine will not touch. The message
/// names the file and the manual step; tools surface it as `invalid_argument`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Refusal {}

fn refuse(message: impl Into<String>) -> Refusal {
    Refusal(message.into())
}

/// A tree that predates the VICE stack refuses every example, byte for byte
/// like the TypeScript engine: a tree without the mandatory stack
/// dependencies (`ilha`, `@ilha/ui-sdk`, `coatx`) in `package.json`
/// (missing or unparsable counts as without) predates the VICE stack and
/// refuses up front, before any other check — even file-only examples would
/// break its pre-stack build.
pub const LEGACY_APP_REFUSAL: &str = "this app predates the VICE stack: package.json does not list the mandatory ilha + @ilha/ui-sdk + coatx dependencies, so examples can't be applied. Copy the example's files by hand instead.";

/// The mandatory VICE stack: every scaffolded app carries all three.
const STACK_DEPENDENCIES: [&str; 3] = ["ilha", "@ilha/ui-sdk", "coatx"];

/// Whether `tree` proves it is a VICE app: its `package.json` names every
/// stack dependency (`ilha`, `@ilha/ui-sdk`, `coatx`) in `dependencies` or
/// `devDependencies`. A missing or unparsable `package.json` proves nothing,
/// so it refuses too.
fn has_stack_dependencies(tree: &BTreeMap<String, String>) -> bool {
    let Some(package) = tree.get("package.json") else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(package) else {
        return false;
    };
    STACK_DEPENDENCIES.iter().all(|name| {
        ["dependencies", "devDependencies"].iter().any(|section| {
            parsed
                .get(section)
                .and_then(|deps| deps.get(name))
                .is_some()
        })
    })
}

/// Minimum versions (`example.json "packages"`): semver with prereleases,
/// shared byte-for-byte with the TypeScript engine. Supported requirements
/// are `>=`, `>`, `<=`, `<`, `=`, and a bare exact version.
#[derive(Debug, Clone, PartialEq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<PrereleaseId>,
}

/// One dot-separated prerelease identifier: numeric compares numerically
/// and below every alphanumeric identifier, like the TypeScript engine.
/// Numeric identifiers are `f64` because the canonical engine parses them
/// with `Number`: huge runs are accepted (possibly imprecise), never
/// rejected for overflowing `u64`.
#[derive(Debug, Clone, PartialEq)]
pub enum PrereleaseId {
    Numeric(f64),
    Alpha(String),
}

/// Largest core part the canonical engine accepts: `Number.isSafeInteger`.
const MAX_SAFE_INTEGER: u64 = 9007199254740991;

fn parse_core_part(part: &str) -> Option<u64> {
    if part.len() > 1 && part.starts_with('0') {
        return None;
    }
    // `u64` overflow implies a value above 2^53-1, which the canonical
    // engine rejects; anything that parses still faces the bound below.
    let n: u64 = part.parse().ok()?;
    (n <= MAX_SAFE_INTEGER).then_some(n)
}

fn valid_ids(text: &str) -> bool {
    !text.is_empty()
        && text
            .split('.')
            .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// `v1.2.3-rc.1`, `1.2.3+build`: the whole text must match, like the
/// canonical engine's anchored regex. Core parts reject leading zeros and
/// anything above 2^53-1; numeric prerelease identifiers accept any digit
/// run (parsed as `f64`, like `Number`); build metadata only shapes the
/// match and never affects precedence.
pub fn parse_version(text: &str) -> Option<SemVer> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    // Split off `+build` at the first `+`: valid iff non-empty
    // dot-separated identifiers, exactly like the regex's tail.
    let text = match text.split_once('+') {
        Some((core, build)) => {
            if !valid_ids(build) {
                return None;
            }
            core
        }
        None => text,
    };
    let (core, pre) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text, None),
    };
    let mut core = core.split('.');
    let (major, minor, patch) = match (core.next(), core.next(), core.next(), core.next()) {
        (Some(major), Some(minor), Some(patch), None) => (major, minor, patch),
        _ => return None,
    };
    // A `+` inside the prerelease was already split off as build above, so
    // any remaining `+` (after a `-`) is invalid, like the TypeScript engine.
    let prerelease = match pre {
        None => Vec::new(),
        Some(pre) => {
            if !valid_ids(pre) {
                return None;
            }
            let mut ids = Vec::new();
            for id in pre.split('.') {
                if id.bytes().all(|b| b.is_ascii_digit()) {
                    if id.len() > 1 && id.starts_with('0') {
                        return None;
                    }
                    // Digit runs always parse as `f64` (astronomical ones
                    // become `inf`, like `Number`); the all-digit check
                    // above guarantees success short of pathological length.
                    ids.push(PrereleaseId::Numeric(
                        id.parse::<f64>().unwrap_or(f64::INFINITY),
                    ));
                } else {
                    ids.push(PrereleaseId::Alpha(id.to_string()));
                }
            }
            ids
        }
    };
    Some(SemVer {
        major: parse_core_part(major)?,
        minor: parse_core_part(minor)?,
        patch: parse_core_part(patch)?,
        prerelease,
    })
}

fn compare_versions(a: &SemVer, b: &SemVer) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for (x, y) in [(a.major, b.major), (a.minor, b.minor), (a.patch, b.patch)] {
        if x != y {
            return x.cmp(&y);
        }
    }
    match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let len = a.prerelease.len().max(b.prerelease.len());
            for i in 0..len {
                match (a.prerelease.get(i), b.prerelease.get(i)) {
                    (None, _) => return Ordering::Less,
                    (_, None) => return Ordering::Greater,
                    (Some(x), Some(y)) => match (x, y) {
                        (PrereleaseId::Numeric(x), PrereleaseId::Numeric(y)) => {
                            if x != y {
                                // `total_cmp`: no NaN can arise from digit
                                // runs, so this matches `<`/`>` exactly.
                                return x.total_cmp(y);
                            }
                        }
                        (PrereleaseId::Numeric(_), PrereleaseId::Alpha(_)) => {
                            return Ordering::Less;
                        }
                        (PrereleaseId::Alpha(_), PrereleaseId::Numeric(_)) => {
                            return Ordering::Greater;
                        }
                        (PrereleaseId::Alpha(x), PrereleaseId::Alpha(y)) => {
                            if x != y {
                                return x.cmp(y);
                            }
                        }
                    },
                }
            }
            Ordering::Equal
        }
    }
}

/// A `packages` requirement: one of `>=`, `>`, `<=`, `<`, `=` (a bare
/// version means `=`), plus the version it guards.
#[derive(Debug, Clone, PartialEq)]
pub struct Requirement {
    pub op: RequirementOp,
    pub version: SemVer,
}

/// The requirement operators `example.json "packages"` values may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementOp {
    AtLeast,
    Above,
    AtMost,
    Below,
    Exact,
}

pub fn parse_requirement(text: &str) -> Option<Requirement> {
    let trimmed = text.trim();
    let (op, rest) = if let Some(rest) = trimmed.strip_prefix(">=") {
        (RequirementOp::AtLeast, rest)
    } else if let Some(rest) = trimmed.strip_prefix("<=") {
        (RequirementOp::AtMost, rest)
    } else if let Some(rest) = trimmed.strip_prefix('>') {
        (RequirementOp::Above, rest)
    } else if let Some(rest) = trimmed.strip_prefix('<') {
        (RequirementOp::Below, rest)
    } else if let Some(rest) = trimmed.strip_prefix('=') {
        (RequirementOp::Exact, rest)
    } else {
        (RequirementOp::Exact, trimmed)
    };
    let version = parse_version(rest.trim())?;
    Some(Requirement { op, version })
}

fn requirement_satisfied(installed: &SemVer, req: &Requirement) -> bool {
    use std::cmp::Ordering;
    let ord = compare_versions(installed, &req.version);
    match req.op {
        RequirementOp::AtLeast => ord != Ordering::Less,
        RequirementOp::Above => ord == Ordering::Greater,
        RequirementOp::AtMost => ord != Ordering::Greater,
        RequirementOp::Below => ord == Ordering::Less,
        RequirementOp::Exact => ord == Ordering::Equal,
    }
}

/// The range's lower bound: the first `X.Y.Z[-pre]` in the string, so
/// `^0.1.0-beta.2` and `>=0.1.0-beta.2 <0.2.0` both yield `0.1.0-beta.2`.
/// Exactly the canonical engine's unanchored match: the leftmost core wins,
/// the prerelease extends greedily over complete identifiers only (a
/// trailing dot is dropped), and the single candidate parses once — a
/// failed parse returns `None` instead of scanning on.
pub fn lower_bound(range: &str) -> Option<SemVer> {
    let bytes = range.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            let mut ok = true;
            for part in 0..3 {
                if part > 0 {
                    if bytes.get(j) != Some(&b'.') {
                        ok = false;
                        break;
                    }
                    j += 1;
                }
                let start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j == start {
                    ok = false;
                    break;
                }
            }
            if ok {
                let mut end = j;
                if bytes.get(j) == Some(&b'-') {
                    let mut k = j + 1;
                    loop {
                        let start = k;
                        while k < bytes.len()
                            && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'-')
                        {
                            k += 1;
                        }
                        if k == start {
                            break;
                        }
                        // A dot only continues the prerelease when an
                        // identifier follows it; `1.2.3-beta.` ends at
                        // `beta`, like the canonical match.
                        if bytes.get(k) == Some(&b'.')
                            && k + 1 < bytes.len()
                            && (bytes[k + 1].is_ascii_alphanumeric() || bytes[k + 1] == b'-')
                        {
                            k += 1;
                            continue;
                        }
                        break;
                    }
                    if k > j + 1 {
                        end = k;
                    }
                }
                return parse_version(&range[i..end]);
            }
        }
        i += 1;
    }
    None
}

fn version_text(version: &SemVer) -> String {
    let mut text = format!("{}.{}.{}", version.major, version.minor, version.patch);
    if !version.prerelease.is_empty() {
        text.push('-');
        let ids: Vec<String> = version
            .prerelease
            .iter()
            .map(|id| match id {
                PrereleaseId::Numeric(n) => n.to_string(),
                PrereleaseId::Alpha(s) => s.clone(),
            })
            .collect();
        text.push_str(&ids.join("."));
    }
    text
}

/// `bun.lock` with bun's trailing commas removed, so it parses as strict
/// JSON. String-aware: a comma inside a string value is kept.
pub fn strip_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

const REINSTALL_ADVICE: &str = "reinstall: \"bun install\" on the CLI, or commit the package.json change and ship on Outer (the deploy refreshes bun.lock)";

/// The app's installed version of `pkg`: authoritatively the resolved
/// version from `bun.lock`'s `packages` map (`"<name>": ["<name>@<version>",
/// ...]`), falling back to the `package.json` range's lower bound only
/// when there is no usable lockfile.
enum Installed {
    Found {
        version: SemVer,
        raw: String,
        from_lock: bool,
    },
    Missing,
    Bad {
        raw: String,
    },
}

fn installed_version(
    package_json: Option<&serde_json::Value>,
    bun_lock: Option<&serde_json::Value>,
    pkg: &str,
) -> Installed {
    let mut range: Option<&str> = None;
    if let Some(package) = package_json {
        for section in ["dependencies", "devDependencies"] {
            if let Some(text) = package
                .get(section)
                .and_then(|deps| deps.get(pkg))
                .and_then(|value| value.as_str())
            {
                range = Some(text);
            }
        }
    }
    if let Some(lock) = bun_lock {
        // Only an object `packages` map resolves versions; a missing or
        // misshapen one falls back to the package.json range, like the
        // canonical engine (a lock with `packages: []` does not mean the
        // package is missing).
        if let Some(packages) = lock
            .get("packages")
            .and_then(|packages| packages.as_object())
        {
            if let Some(entry) = packages.get(pkg) {
                if let Some(pinned) = entry.get(0).and_then(|first| first.as_str()) {
                    // A scoped key ("@ilha/ui-sdk") pins
                    // "@ilha/ui-sdk@<version>": the version follows the
                    // last "@", like the lookup key itself.
                    let raw = pinned.rsplit('@').next().unwrap_or(pinned);
                    return match parse_version(raw) {
                        Some(version) => Installed::Found {
                            raw: version_text(&version),
                            version,
                            from_lock: true,
                        },
                        None => Installed::Bad {
                            raw: raw.to_string(),
                        },
                    };
                }
            }
            // The lockfile exists but resolves nothing for this package:
            // the package.json range (if any) is not installed.
            return Installed::Missing;
        }
    }
    match range.and_then(lower_bound) {
        Some(bound) => Installed::Found {
            raw: version_text(&bound),
            version: bound,
            from_lock: false,
        },
        None => Installed::Missing,
    }
}

/// Refuse when any resolved example's `packages` minimums exceed the app's
/// installed versions. Checked for every resolved example (not just the
/// fresh ones), in resolution order with package names in byte-wise order
/// (`BTreeMap` iteration), so both engines refuse the same example and
/// package first.
fn check_packages(tree: &BTreeMap<String, String>, order: &[&ExampleInput]) -> Result<(), Refusal> {
    let package_json: Option<serde_json::Value> = tree
        .get("package.json")
        .and_then(|text| serde_json::from_str(text).ok());
    // bun.lock parses as JSONC: bun writes trailing commas throughout.
    let bun_lock: Option<serde_json::Value> = tree
        .get("bun.lock")
        .and_then(|text| serde_json::from_str(&strip_trailing_commas(text)).ok());
    for example in order {
        for (pkg, req_text) in &example.packages {
            let Some(req) = parse_requirement(req_text) else {
                return Err(refuse(format!(
                    "example {:?}: example.json \"packages.{pkg}\" must be a \">=\" range or exact version, got {req_text:?}",
                    example.name
                )));
            };
            match installed_version(package_json.as_ref(), bun_lock.as_ref(), pkg) {
                Installed::Missing => {
                    let in_package_json = package_json.as_ref().is_some_and(|package| {
                        ["dependencies", "devDependencies"].iter().any(|section| {
                            package
                                .get(section)
                                .and_then(|deps| deps.get(pkg))
                                .is_some_and(|value| value.is_string())
                        })
                    });
                    if in_package_json {
                        return Err(refuse(format!(
                            "example {:?} needs {pkg} {req_text} but bun.lock has no resolved version for {pkg} (package.json lists it, so the lockfile is stale). Regenerate the lockfile — \"bun install\" on the CLI, or ship on Outer (the deploy refreshes bun.lock) — then retry.",
                            example.name
                        )));
                    }
                    return Err(refuse(format!(
                        "example {:?} needs {pkg} {req_text} but this app does not list {pkg} in package.json dependencies. Add \"{pkg}\": \"{req_text}\" to package.json dependencies, then {REINSTALL_ADVICE}.",
                        example.name
                    )));
                }
                Installed::Bad { raw } => {
                    return Err(refuse(format!(
                        "example {:?} needs {pkg} {req_text} but this app's installed {pkg} version {raw:?} (from bun.lock) is not valid semver. Bump \"{pkg}\" in package.json, then {REINSTALL_ADVICE}.",
                        example.name
                    )));
                }
                Installed::Found {
                    version,
                    raw,
                    from_lock,
                } => {
                    if !requirement_satisfied(&version, &req) {
                        let source = if from_lock {
                            "(from bun.lock)"
                        } else {
                            "(from package.json: there is no bun.lock, so this is the range's lower bound)"
                        };
                        return Err(refuse(format!(
                            "example {:?} needs {pkg} {req_text} but this app has {pkg} {raw} {source}. Bump \"{pkg}\" in package.json, then {REINSTALL_ADVICE}.",
                            example.name
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn plan_apply(
    tree: &BTreeMap<String, String>,
    app_template: &str,
    examples: &[ExampleInput],
    requested: &[&str],
) -> Result<ApplyPlan, Refusal> {
    // The VICE gate first: a legacy tree refuses before any other check,
    // so even file-only examples name the hand-copy path.
    if !has_stack_dependencies(tree) {
        return Err(refuse(LEGACY_APP_REFUSAL));
    }
    let known: HashMap<&str, &ExampleInput> = examples
        .iter()
        .map(|example| (example.name.as_str(), example))
        .collect();
    for name in requested {
        if !known.contains_key(name) {
            let mut valid: Vec<&str> = known.keys().copied().collect();
            valid.sort_unstable();
            return Err(refuse(format!(
                "unknown example {name:?}; pick one of: {}",
                valid.join(", ")
            )));
        }
    }
    let order = resolve(requested, &known)?;
    for example in &order {
        if example.template != app_template {
            return Err(refuse(format!(
                "example {:?} is for the {} template and cannot apply to a {} app",
                example.name, example.template, app_template
            )));
        }
    }
    let fresh: Vec<&ExampleInput> = order
        .iter()
        .copied()
        .filter(|example| !is_applied(tree, example))
        .collect();
    if let Some(navved) = order.iter().find(|example| !example.nav.is_empty()) {
        if app_template != "app" {
            return Err(refuse(format!(
                "example {:?} declares nav but the {:?} template has no nav file",
                navved.name, app_template
            )));
        }
    }
    // Minimum versions next: every resolved example's `packages` minimums
    // against the lockfile (or the range's lower bound without one), before
    // anything is staged — the same position as the TypeScript engine.
    check_packages(tree, &order)?;
    if fresh.is_empty() {
        let names: Vec<&str> = order.iter().map(|example| example.name.as_str()).collect();
        return Err(refuse(format!(
            "{} {} already applied: every file matches, nothing to do",
            names.join(", "),
            if names.len() == 1 { "is" } else { "are" },
        )));
    }
    let mut writes: BTreeMap<String, String> = BTreeMap::new();
    let mut sources: HashMap<String, String> = HashMap::new();
    let mut nav: Vec<String> = Vec::new();
    // Migrations renumber against the app's highest existing number, shared
    // across every example in this apply.
    let mut next_migration = highest_migration(tree) + 1;
    for example in &fresh {
        copy_files(
            tree,
            example,
            &mut writes,
            &mut sources,
            &mut next_migration,
        )?;
    }
    // Nav first, then bindings: every fresh example reads the accumulated
    // writes, so shared hrefs insert once and shared keys compare equal.
    for example in &fresh {
        if example.nav.is_empty() {
            continue;
        }
        let current = writes
            .get("pages/_nav.ts")
            .or_else(|| tree.get("pages/_nav.ts"))
            .ok_or_else(|| {
                refuse(
                    "refusing to apply nav: pages/_nav.ts is missing (add the nav lines by hand — see the example README \"Without add_example\")",
                )
            })?;
        let (updated, inserted) = apply_nav(current, &example.nav)?;
        if !inserted.is_empty() {
            writes.insert("pages/_nav.ts".to_string(), updated);
            nav.extend(inserted);
        }
    }
    for example in &fresh {
        if example.bindings.is_empty() {
            continue;
        }
        let current = writes
            .get("void.config.ts")
            .or_else(|| tree.get("void.config.ts"))
            .ok_or_else(|| {
                refuse(
                    "refusing to apply bindings: void.config.ts is missing (add the bindings by hand — see the example README \"Without add_example\")",
                )
            })?;
        let updated = apply_bindings(current, &example.bindings, &example.name)?;
        writes.insert("void.config.ts".to_string(), updated);
    }
    let files: Vec<String> = writes.keys().cloned().collect();
    Ok(ApplyPlan {
        added: fresh.iter().map(|example| example.name.clone()).collect(),
        files,
        nav,
        writes: writes.into_iter().collect(),
    })
}

/// Depth-first `requires` resolution: requires first, de-duplicated,
/// request order kept. Refuses cycles and chains deeper than 3.
fn resolve<'a>(
    requested: &[&str],
    known: &HashMap<&str, &'a ExampleInput>,
) -> Result<Vec<&'a ExampleInput>, Refusal> {
    fn visit<'a>(
        name: &str,
        known: &HashMap<&str, &'a ExampleInput>,
        order: &mut Vec<&'a ExampleInput>,
        seen: &mut HashSet<String>,
        stack: &mut Vec<String>,
    ) -> Result<(), Refusal> {
        if seen.contains(name) {
            return Ok(());
        }
        if stack.contains(&name.to_string()) {
            let mut cycle = stack.clone();
            cycle.push(name.to_string());
            return Err(refuse(format!("requires cycle: {}", cycle.join(" -> "))));
        }
        if stack.len() >= 3 {
            let mut chain = stack.clone();
            chain.push(name.to_string());
            return Err(refuse(format!(
                "requires chain deeper than 3: {}",
                chain.join(" -> ")
            )));
        }
        let example = known.get(name).ok_or_else(|| {
            refuse(format!(
                "example {:?} requires unknown example {:?}",
                stack.last().map(String::as_str).unwrap_or(name),
                name
            ))
        })?;
        stack.push(name.to_string());
        for dep in &example.requires {
            visit(dep, known, order, seen, stack)?;
        }
        stack.pop();
        seen.insert(name.to_string());
        order.push(example);
        Ok(())
    }
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = Vec::new();
    for name in requested {
        visit(name, known, &mut order, &mut seen, &mut stack)?;
    }
    Ok(order)
}

/// An example counts as applied when every one of its non-migration files
/// already exists in the tree with identical content.
fn is_applied(tree: &BTreeMap<String, String>, example: &ExampleInput) -> bool {
    example
        .files
        .iter()
        .filter(|(path, _)| !is_migration_path(path))
        .all(|(path, text)| tree.get(path).is_some_and(|have| have == text))
}

fn is_migration_path(path: &str) -> bool {
    migration_number(path).is_some()
}

/// The leading number of a `db/migrations/NNNN_*.sql` path, if it is one.
fn migration_number(path: &str) -> Option<u64> {
    let rest = path.strip_prefix("db/migrations/")?;
    if rest.contains('/') || !rest.ends_with(".sql") {
        return None;
    }
    let stem = rest.strip_suffix(".sql")?;
    let (digits, _) = stem.split_once('_')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn highest_migration(tree: &BTreeMap<String, String>) -> u64 {
    tree.keys()
        .filter_map(|path| migration_number(path))
        .max()
        .unwrap_or(0)
}

/// Copy an example's files: migrations renumber, other paths must be new or
/// byte-identical. `sources` remembers which earlier example planned each
/// path, so a clash between two examples names both.
fn copy_files(
    tree: &BTreeMap<String, String>,
    example: &ExampleInput,
    writes: &mut BTreeMap<String, String>,
    sources: &mut HashMap<String, String>,
    next_migration: &mut u64,
) -> Result<(), Refusal> {
    let mut migrations: Vec<&(String, String)> = Vec::new();
    let mut plain: Vec<&(String, String)> = Vec::new();
    for file in &example.files {
        if is_migration_path(&file.0) {
            migrations.push(file);
        } else {
            plain.push(file);
        }
    }
    for (path, text) in plain {
        if let Some(have) = tree.get(path).or_else(|| writes.get(path)) {
            if have != text {
                if let Some(first) = sources.get(path) {
                    return Err(refuse(format!(
                        "refusing to apply {:?}: {path} is also shipped by {:?} with different content",
                        example.name, first
                    )));
                }
                return Err(refuse(format!(
                    "refusing to apply {:?}: {path} already exists with different content (delete or merge it by hand, then re-run)",
                    example.name
                )));
            }
        } else {
            writes.insert(path.clone(), text.clone());
            sources.insert(path.clone(), example.name.clone());
        }
    }
    migrations.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, text) in migrations {
        let suffix = path
            .strip_prefix("db/migrations/")
            .unwrap_or(path)
            .split_once('_')
            .map(|(_, rest)| rest)
            .unwrap_or(path.as_str());
        let dest = format!("db/migrations/{:04}_{suffix}", *next_migration);
        *next_migration += 1;
        if let Some(have) = writes.get(&dest) {
            if have != text {
                return Err(refuse(format!(
                    "refusing to apply {:?}: {dest} collides (also shipped by {:?})",
                    example.name,
                    sources.get(&dest).map(String::as_str).unwrap_or("?")
                )));
            }
        } else if let Some(have) = tree.get(&dest) {
            if have != text {
                return Err(refuse(format!(
                    "refusing to apply {:?}: {dest} already exists with different content (delete or merge it by hand, then re-run)",
                    example.name
                )));
            }
        } else {
            writes.insert(dest.clone(), text.clone());
            sources.insert(dest, example.name.clone());
        }
    }
    Ok(())
}

/// Is `name` a valid Lucide export for the nav-icons line.
pub fn is_valid_icon(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 2 || bytes.len() > 41 || !bytes[0].is_ascii_uppercase() {
        return false;
    }
    bytes.iter().all(|b| b.is_ascii_alphanumeric())
}

/// Merge `items` into `pages/_nav.ts` at its marker lines.
fn apply_nav(nav_ts: &str, items: &[NavItem]) -> Result<(String, Vec<String>), Refusal> {
    let manual = |marker: &str| {
        refuse(format!(
            "refusing to apply nav: pages/_nav.ts has no {marker} marker (the nav was restructured). Add the nav lines by hand — see the example README \"Without add_example\""
        ))
    };

    let icons_idx = nav_ts
        .lines()
        .position(|line| line.contains("vice:nav-icons"))
        .ok_or_else(|| manual("// vice:nav-icons"))?;
    let items_idx = nav_ts
        .lines()
        .position(|line| line.contains("vice:nav-items"))
        .ok_or_else(|| manual("// vice:nav-items"))?;
    let mut lines: Vec<String> = nav_ts.lines().map(str::to_string).collect();
    let trailing_newline = nav_ts.ends_with('\n');
    // Hrefs already in the file are skipped.
    let mut have_hrefs: HashSet<String> = HashSet::new();
    for line in &lines {
        for href in scan_hrefs(line) {
            have_hrefs.insert(href);
        }
    }
    let fresh: Vec<&NavItem> = items
        .iter()
        .filter(|item| !have_hrefs.contains(&item.href))
        .collect();
    if fresh.is_empty() {
        return Ok((nav_ts.to_string(), Vec::new()));
    }
    // Merge icons into the braces on the marker line, deduplicated + sorted.
    let icons_line = lines[icons_idx].clone();
    let (open, close) = (icons_line.find('{'), icons_line.find('}'));
    let (Some(open), Some(close)) = (open, close) else {
        return Err(manual("// vice:nav-icons"));
    };
    if open >= close {
        return Err(manual("// vice:nav-icons"));
    }
    let mut icons: HashSet<String> = icons_line[open + 1..close]
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    for item in &fresh {
        icons.insert(item.icon.clone());
    }
    let mut sorted: Vec<String> = icons.into_iter().collect();
    sorted.sort();
    lines[icons_idx] = format!(
        "{}{{ {} }}{}",
        &icons_line[..open],
        sorted.join(", "),
        &icons_line[close + 1..]
    );
    // Insert items above the marker at the marker's own indentation.
    let indent: String = lines[items_idx]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let mut inserted = Vec::with_capacity(fresh.len());
    for (i, item) in fresh.iter().enumerate() {
        lines.insert(
            items_idx + i,
            format!(
                "{indent}{{ href: \"{}\", label: \"{}\", icon: {} }},",
                item.href, item.label, item.icon
            ),
        );
        inserted.push(item.href.clone());
    }
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    Ok((out, inserted))
}

/// Scan a line for `href: "..."` values.
fn scan_hrefs(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(pos) = rest.find("href") {
        rest = &rest[pos + 4..];
        let value = rest.trim_start().strip_prefix(':');
        let Some(value) = value else { continue };
        let value = value.trim_start();
        if let Some(quoted) = value.strip_prefix('"') {
            if let Some(end) = quoted.find('"') {
                out.push(quoted[..end].to_string());
                rest = &quoted[end + 1..];
            } else {
                break;
            }
        }
    }
    out
}

/// Merge `bindings` into `void.config.ts` at its marker line. An existing
/// key wins: skipped when equal, refused when different.
fn apply_bindings(
    config: &str,
    bindings: &BTreeMap<String, Vec<BTreeMap<String, String>>>,
    example: &str,
) -> Result<String, Refusal> {
    let marker_idx = config
        .lines()
        .position(|line| line.contains("vice:bindings"))
        .ok_or_else(|| {
            refuse(
                "refusing to apply bindings: void.config.ts has no // vice:bindings marker (the config was restructured). Add the bindings by hand — see the example README \"Without add_example\"",
            )
        })?;
    let mut lines: Vec<String> = config.lines().map(str::to_string).collect();
    let trailing_newline = config.ends_with('\n');
    let indent: String = lines[marker_idx]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let mut fresh: Vec<(String, String)> = Vec::new();
    for (key, entries) in bindings {
        let rendered = render_binding(key, entries, &indent);
        match find_key_value(&lines, key) {
            None => fresh.push((key.clone(), rendered)),
            Some(have) => {
                // Compare bracket-to-bracket: the stored value against the
                // rendered entries, ignoring surrounding whitespace.
                let want = rendered.split_once('[').map(|(_, rest)| rest).unwrap_or("");
                let want = want.trim_end_matches(',');
                if normalize(&have) != normalize(&format!("[{want}")) {
                    return Err(refuse(format!(
                        "refusing to apply {example:?}: void.config.ts already declares {key} with a different value (existing entry wins: {})",
                        have.trim()
                    )));
                }
            }
        }
    }
    fresh.sort_by(|a, b| a.0.cmp(&b.0));
    for (i, (_, rendered)) in fresh.iter().enumerate() {
        lines.insert(marker_idx + i, format!("{indent}{rendered}"));
    }
    let mut out = lines.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    Ok(out)
}

/// oxfmt's print width: a binding line past this width is wrapped, so the
/// engine emits the wrapped form directly and applied trees stay fmt-clean.
/// Mirrors the TypeScript engine's `bindingValue` exactly: same width rule
/// over the indented line, same single-line form, same expansion (one
/// property per line, trailing commas throughout).
const BINDING_PRINT_WIDTH: usize = 100;

fn render_binding(key: &str, entries: &[BTreeMap<String, String>], indent: &str) -> String {
    let one = |entry: &BTreeMap<String, String>| {
        let fields: Vec<String> = entry.iter().map(|(k, v)| format!("{k}: \"{v}\"")).collect();
        format!("{{ {} }}", fields.join(", "))
    };
    let single = format!(
        "[{}]",
        entries.iter().map(one).collect::<Vec<_>>().join(", ")
    );
    // `.length` on the TypeScript side counts UTF-16 code units, so the
    // Rust side does too: identical for every BMP string, including all
    // realistic binding keys and values.
    if format!("{indent}{key}: {single},").encode_utf16().count() <= BINDING_PRINT_WIDTH {
        return format!("{key}: {single},");
    }
    let entry_indent = format!("{indent}  ");
    let prop_indent = format!("{entry_indent}  ");
    let expanded: Vec<String> = entries
        .iter()
        .map(|entry| {
            let props: Vec<String> = entry
                .iter()
                .map(|(k, v)| format!("{prop_indent}{k}: \"{v}\","))
                .collect();
            format!("{entry_indent}{{\n{}\n{entry_indent}}},", props.join("\n"))
        })
        .collect();
    format!("{key}: [\n{}\n{indent}],", expanded.join("\n"))
}

/// The value after `key:` in `lines`, from its `[` to the matching `]`,
/// if the key appears at all.
fn find_key_value(lines: &[String], key: &str) -> Option<String> {
    let mut start: Option<(usize, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some(pos) = find_key(line, key) {
            if line[pos..].contains('[') {
                start = Some((i, pos));
                break;
            }
        }
    }
    let (row, _) = start?;
    // Bracket-match from the first `[` on the key's line.
    let mut depth = 0;
    let mut begun = false;
    let mut value = String::new();
    for (offset, line) in lines[row..].iter().enumerate() {
        let from = if offset == 0 {
            lines[row].find('[').unwrap_or(0)
        } else {
            0
        };
        for c in line[from..].chars() {
            if c == '[' {
                depth += 1;
                begun = true;
            }
            if begun {
                value.push(c);
            }
            if c == ']' {
                depth -= 1;
                if begun && depth == 0 {
                    return Some(value);
                }
            }
        }
        if begun {
            value.push('\n');
        }
    }
    None
}

/// `key` as an object key on `line`: word-boundary match followed by `:`.
fn find_key(line: &str, key: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(pos) = line[from..].find(key) {
        let abs = from + pos;
        let before_ok = abs == 0
            || !line[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$');
        let after: Vec<char> = line[abs + key.len()..].chars().collect();
        let mut after = after.into_iter().skip_while(|c| c.is_whitespace());
        if before_ok && after.next() == Some(':') {
            return Some(abs);
        }
        from = abs + 1;
    }
    None
}

fn normalize(value: &str) -> String {
    value.chars().filter(|c| !c.is_whitespace()).collect()
}

#[cfg(test)]
mod tests;
