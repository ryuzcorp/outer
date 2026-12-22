//! Behaviour tests for the apply engine: the contract's formatting rules.
//!
//! `tests/fixtures/apply/` is a verbatim copy of vice's
//! `scripts/apply-fixtures/`, the cases the TypeScript engine is tested on;

use super::*;
use std::collections::BTreeMap;

fn tree(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect()
}

fn example(name: &str, template: &str, files: &[(&str, &str)]) -> ExampleInput {
    ExampleInput {
        name: name.to_string(),
        template: template.to_string(),
        requires: Vec::new(),
        nav: Vec::new(),
        bindings: BTreeMap::new(),
        packages: BTreeMap::new(),
        files: files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect(),
    }
}

const NAV_TS: &str = "import { House, Settings } from \"lucide\"; // vice:nav-icons\nimport type { LucideIcon } from \"lucide\";\n\nexport const NAV: readonly NavItem[] = [\n  { href: \"/\", label: \"Home\", icon: House },\n  // vice:nav-items — add_example inserts pages above this line\n  { href: \"/settings\", label: \"Settings\", icon: Settings },\n];\n";
const VOID_CONFIG: &str = "export default {\n  cloudflare: {\n    // vice:bindings — add_example inserts bindings above this line\n  },\n};\n";
const PACKAGE_JSON: &str = "{\n  \"name\": \"seed\",\n  \"private\": true,\n  \"dependencies\": {\n    \"ilha\": \"^0.17.4\",\n    \"@ilha/ui-sdk\": \"0.1.0-beta.3\",\n    \"coatx\": \"^0.1.0-beta.2\"\n  }\n}\n";

fn app_tree() -> BTreeMap<String, String> {
    tree(&[
        ("pages/_nav.ts", NAV_TS),
        ("void.config.ts", VOID_CONFIG),
        ("package.json", PACKAGE_JSON),
    ])
}

#[test]
fn copies_files_and_tracks_added() {
    let tree = app_tree();
    let example = example(
        "list-form",
        "app",
        &[("pages/list.tsx", "export default 1;\n")],
    );
    let plan = plan_apply(&tree, "app", &[example], &["list-form"]).unwrap();
    assert_eq!(plan.added, vec!["list-form".to_string()]);
    assert_eq!(plan.files, vec!["pages/list.tsx".to_string()]);
    assert!(plan.nav.is_empty());
    assert_eq!(
        plan.writes,
        vec![(
            "pages/list.tsx".to_string(),
            "export default 1;\n".to_string()
        )]
    );
}

#[test]
fn wrong_template_refuses() {
    let tree = app_tree();
    let example = example("blog", "website", &[("src/x.astro", "x\n")]);
    let err = plan_apply(&tree, "app", &[example], &["blog"]).unwrap_err();
    assert!(err.0.contains("website"), "unexpected: {}", err.0);
}

#[test]
fn conflicting_file_refuses_with_path() {
    let mut tree = app_tree();
    tree.insert("pages/list.tsx".to_string(), "different\n".to_string());
    let example = example(
        "list-form",
        "app",
        &[("pages/list.tsx", "export default 1;\n")],
    );
    let err = plan_apply(&tree, "app", &[example], &["list-form"]).unwrap_err();
    assert!(err.0.contains("pages/list.tsx"), "unexpected: {}", err.0);
}

#[test]
fn identical_files_count_as_applied() {
    let mut tree = app_tree();
    tree.insert(
        "pages/list.tsx".to_string(),
        "export default 1;\n".to_string(),
    );
    let example = example(
        "list-form",
        "app",
        &[("pages/list.tsx", "export default 1;\n")],
    );
    let err = plan_apply(&tree, "app", &[example], &["list-form"]).unwrap_err();
    assert!(err.0.contains("already applied"), "unexpected: {}", err.0);
}

#[test]
fn requires_resolve_depth_first_and_deduped() {
    let tree = app_tree();
    let passkeys = example("passkeys", "app", &[("pages/sign-in.tsx", "s\n")]);
    let mut photos = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    photos.requires = vec!["passkeys".to_string()];
    let plan = plan_apply(&tree, "app", &[passkeys, photos], &["photos"]).unwrap();
    assert_eq!(
        plan.added,
        vec!["passkeys".to_string(), "photos".to_string()]
    );
    // Requesting both keeps one copy, requires first.
    let passkeys = example("passkeys", "app", &[("pages/sign-in.tsx", "s\n")]);
    let mut photos = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    photos.requires = vec!["passkeys".to_string()];
    let plan = plan_apply(&tree, "app", &[passkeys, photos], &["photos", "passkeys"]).unwrap();
    assert_eq!(
        plan.added,
        vec!["passkeys".to_string(), "photos".to_string()]
    );
}

#[test]
fn requires_cycle_refuses() {
    let tree = app_tree();
    let mut one = example("one", "app", &[("a.txt", "a\n")]);
    let mut two = example("two", "app", &[("b.txt", "b\n")]);
    one.requires = vec!["two".to_string()];
    two.requires = vec!["one".to_string()];
    let err = plan_apply(&tree, "app", &[one, two], &["one"]).unwrap_err();
    assert!(err.0.contains("cycle"), "unexpected: {}", err.0);
}

#[test]
fn requires_chain_past_depth_3_refuses() {
    let tree = app_tree();
    let mk = |name: &str, dep: Option<&str>| {
        let mut example = example(name, "app", &[(name, "x\n")]);
        example.requires = dep.map(|dep| vec![dep.to_string()]).unwrap_or_default();
        example
    };
    let examples = vec![
        mk("e0", Some("e1")),
        mk("e1", Some("e2")),
        mk("e2", Some("e3")),
        mk("e3", Some("e4")),
        mk("e4", None),
    ];
    let err = plan_apply(&tree, "app", &examples, &["e0"]).unwrap_err();
    assert!(err.0.contains("deeper than 3"), "unexpected: {}", err.0);
}

#[test]
fn unknown_example_names_valid_choice() {
    let tree = app_tree();
    let example = example("passkeys", "app", &[("a.txt", "a\n")]);
    let err = plan_apply(&tree, "app", &[example], &["nope"]).unwrap_err();
    assert!(err.0.contains("passkeys"), "unexpected: {}", err.0);
}

#[test]
fn migrations_renumber_after_highest() {
    let mut tree = app_tree();
    tree.insert(
        "db/migrations/0002_first.sql".to_string(),
        "CREATE TABLE t (id);\n".to_string(),
    );
    tree.insert(
        "db/migrations/0005_second.sql".to_string(),
        "ALTER TABLE t;\n".to_string(),
    );
    let example = example(
        "newsletter",
        "app",
        &[
            ("db/migrations/0001_sub.sql", "A\n"),
            ("db/migrations/0003_unsub.sql", "B\n"),
            ("src/sub.ts", "s\n"),
        ],
    );
    let plan = plan_apply(&tree, "app", &[example], &["newsletter"]).unwrap();
    let writes: HashMap<String, String> = plan.writes.into_iter().collect();
    assert_eq!(
        writes.get("db/migrations/0006_sub.sql").map(String::as_str),
        Some("A\n")
    );
    assert_eq!(
        writes
            .get("db/migrations/0007_unsub.sql")
            .map(String::as_str),
        Some("B\n")
    );
    assert_eq!(writes.get("src/sub.ts").map(String::as_str), Some("s\n"));
}

#[test]
fn nav_inserts_items_and_merges_icons() {
    let tree = app_tree();
    let mut example = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    example.nav = vec![NavItem {
        href: "/photos".to_string(),
        label: "Photos".to_string(),
        icon: "Camera".to_string(),
    }];
    let plan = plan_apply(&tree, "app", &[example], &["photos"]).unwrap();
    assert_eq!(plan.nav, vec!["/photos".to_string()]);
    let nav = plan
        .writes
        .iter()
        .find(|(path, _)| path == "pages/_nav.ts")
        .expect("nav write")
        .1
        .clone();
    assert!(
        nav.contains("import { Camera, House, Settings }"),
        "icons: {nav}"
    );
    assert!(
        nav.contains(
            "  { href: \"/photos\", label: \"Photos\", icon: Camera },\n  // vice:nav-items"
        ),
        "items: {nav}"
    );
}

#[test]
fn nav_skips_hrefs_already_present() {
    let mut tree = app_tree();
    tree.insert(
        "pages/_nav.ts".to_string(),
        NAV_TS.replace(
            "  // vice:nav-items",
            "  { href: \"/photos\", label: \"Pics\", icon: Camera },\n  // vice:nav-items",
        ),
    );
    let mut example = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    example.nav = vec![NavItem {
        href: "/photos".to_string(),
        label: "Photos".to_string(),
        icon: "Camera".to_string(),
    }];
    let plan = plan_apply(&tree, "app", &[example], &["photos"]).unwrap();
    assert!(plan.nav.is_empty());
    assert!(!plan.writes.iter().any(|(path, _)| path == "pages/_nav.ts"));
}

#[test]
fn nav_missing_marker_refuses_with_file_and_manual_step() {
    let mut tree = app_tree();
    tree.insert(
        "pages/_nav.ts".to_string(),
        "export const NAV = [];\n".to_string(),
    );
    let mut example = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    example.nav = vec![NavItem {
        href: "/photos".to_string(),
        label: "Photos".to_string(),
        icon: "Camera".to_string(),
    }];
    let err = plan_apply(&tree, "app", &[example], &["photos"]).unwrap_err();
    assert!(err.0.contains("pages/_nav.ts"), "unexpected: {}", err.0);
    assert!(
        err.0.contains("Without add_example"),
        "unexpected: {}",
        err.0
    );
}

#[test]
fn bindings_insert_skip_and_refuse() {
    let tree = app_tree();
    let mut example = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    example.bindings = BTreeMap::from([(
        "r2_buckets".to_string(),
        vec![BTreeMap::from([
            ("binding".to_string(), "PHOTOS".to_string()),
            ("bucket_name".to_string(), "photos".to_string()),
        ])],
    )]);
    let plan = plan_apply(&tree, "app", &[example.clone()], &["photos"]).unwrap();
    let config = plan
        .writes
        .iter()
        .find(|(path, _)| path == "void.config.ts")
        .expect("bindings write")
        .1
        .clone();
    assert!(
        config.contains("    r2_buckets: [{ binding: \"PHOTOS\", bucket_name: \"photos\" }],\n    // vice:bindings"),
        "bindings: {config}"
    );
    // Applying onto the updated tree skips the equal key (files still fresh here, so force via tree).
    let mut tree2 = tree.clone();
    tree2.insert("void.config.ts".to_string(), config.clone());
    let plan2 = plan_apply(&tree2, "app", &[example.clone()], &["photos"]).unwrap();
    assert!(plan2
        .writes
        .iter()
        .any(|(path, _)| path == "pages/photos.tsx"));
    // A different value for the same key refuses.
    let mut tree3 = tree.clone();
    tree3.insert(
        "void.config.ts".to_string(),
        VOID_CONFIG.replace(
            "    // vice:bindings",
            "    r2_buckets: [{ binding: \"OTHER\", bucket_name: \"other\" }],\n    // vice:bindings",
        ),
    );
    let err = plan_apply(&tree3, "app", &[example], &["photos"]).unwrap_err();
    assert!(err.0.contains("r2_buckets"), "unexpected: {}", err.0);
}

#[test]
fn bindings_wrap_long_lines_and_skip_wrapped() {
    let tree = app_tree();
    let mut example = example("db", "app", &[("pages/db.ts", "p\n")]);
    example.bindings = BTreeMap::from([(
        "d1_databases".to_string(),
        vec![BTreeMap::from([
            ("binding".to_string(), "DB".to_string()),
            ("database_id".to_string(), "local".to_string()),
            ("database_name".to_string(), "app-db".to_string()),
            ("migrations_dir".to_string(), "db/migrations".to_string()),
        ])],
    )]);
    let plan = plan_apply(&tree, "app", &[example.clone()], &["db"]).unwrap();
    let config = plan
        .writes
        .iter()
        .find(|(path, _)| path == "void.config.ts")
        .expect("bindings write")
        .1
        .clone();
    assert!(
        config.contains("    d1_databases: [\n      {\n        binding: \"DB\",\n        database_id: \"local\",\n        database_name: \"app-db\",\n        migrations_dir: \"db/migrations\",\n      },\n    ],\n    // vice:bindings"),
        "wrapped bindings: {config}"
    );
    // Re-applying onto the wrapped output is a no-op, not a refusal: the
    // equal key compares whitespace-insensitively across the wrapped lines.
    let mut tree2 = tree.clone();
    tree2.insert("void.config.ts".to_string(), config.clone());
    let plan2 = plan_apply(&tree2, "app", &[example], &["db"]).unwrap();
    assert_eq!(
        plan2
            .writes
            .iter()
            .find(|(path, _)| path == "void.config.ts")
            .map(|(_, text)| text),
        Some(&config),
    );
}

#[test]
fn bindings_missing_marker_refuses() {
    let mut tree = app_tree();
    tree.insert(
        "void.config.ts".to_string(),
        "export default {};\n".to_string(),
    );
    let mut ex = example("photos", "app", &[("pages/photos.tsx", "p\n")]);
    ex.bindings = BTreeMap::from([(
        "r2_buckets".to_string(),
        vec![BTreeMap::from([(
            "binding".to_string(),
            "PHOTOS".to_string(),
        )])],
    )]);
    let err = plan_apply(&tree, "app", &[ex], &["photos"]).unwrap_err();
    assert!(err.0.contains("void.config.ts"), "unexpected: {}", err.0);
}

#[test]
fn icon_names_validate() {
    assert!(is_valid_icon("Camera"));
    assert!(is_valid_icon("A1"));
    assert!(!is_valid_icon("camera"));
    assert!(!is_valid_icon("C"));
    assert!(!is_valid_icon("Has-Dash"));
    assert!(!is_valid_icon("Has Space"));
}

#[test]
fn legacy_app_without_coatx_refuses_even_file_only_examples() {
    let mut tree = app_tree();
    tree.insert(
        "package.json".to_string(),
        "{\n  \"name\": \"legacy\",\n  \"dependencies\": {\n    \"tailwindcss\": \"^4.3.5\"\n  }\n}\n".to_string(),
    );
    let example = example(
        "list-form",
        "app",
        &[("pages/list.tsx", "export default 1;\n")],
    );
    let err = plan_apply(&tree, "app", &[example], &["list-form"]).unwrap_err();
    assert_eq!(err.0, super::LEGACY_APP_REFUSAL);
}

#[test]
fn legacy_gate_covers_website_trees_and_missing_package_json() {
    let file_only = || example("hello", "website", &[("src/pages/hello.astro", "x\n")]);
    let mut tree = app_tree();
    tree.insert(
        "package.json".to_string(),
        "{\n  \"name\": \"legacy-site\",\n  \"dependencies\": {}\n}\n".to_string(),
    );
    let err = plan_apply(&tree, "website", &[file_only()], &["hello"]).unwrap_err();
    assert_eq!(err.0, super::LEGACY_APP_REFUSAL);
    // A tree with no package.json at all proves nothing either.
    let mut bare = app_tree();
    bare.remove("package.json");
    let err = plan_apply(&bare, "app", &[file_only()], &["hello"]).unwrap_err();
    assert_eq!(err.0, super::LEGACY_APP_REFUSAL);
}

#[test]
fn partial_stack_still_refuses() {
    let file_only = || example("hello", "website", &[("src/pages/hello.astro", "x\n")]);
    // Only ilha: still refuses.
    let mut tree = app_tree();
    tree.insert(
        "package.json".to_string(),
        "{\n  \"name\": \"t\",\n  \"dependencies\": {\n    \"ilha\": \"^0.17.2\"\n  }\n}\n"
            .to_string(),
    );
    let err = plan_apply(&tree, "website", &[file_only()], &["hello"]).unwrap_err();
    assert_eq!(err.0, super::LEGACY_APP_REFUSAL);
    // Two of three still refuses.
    tree.insert(
        "package.json".to_string(),
        "{\n  \"name\": \"t\",\n  \"dependencies\": {\n    \"ilha\": \"^0.17.4\",\n    \"coatx\": \"^0.1.0-beta.2\"\n  }\n}\n".to_string(),
    );
    let err = plan_apply(&tree, "website", &[file_only()], &["hello"]).unwrap_err();
    assert_eq!(err.0, super::LEGACY_APP_REFUSAL);
}

#[test]
fn dev_dependencies_pass_the_gate() {
    let mut tree = app_tree();
    tree.insert(
        "package.json".to_string(),
        "{\n  \"name\": \"seed\",\n  \"devDependencies\": {\n    \"ilha\": \"^0.17.4\",\n    \"@ilha/ui-sdk\": \"0.1.0-beta.3\",\n    \"coatx\": \"^0.1.0-beta.2\"\n  }\n}\n".to_string(),
    );
    let example = example(
        "list-form",
        "app",
        &[("pages/list.tsx", "export default 1;\n")],
    );
    let plan = plan_apply(&tree, "app", &[example], &["list-form"]).unwrap();
    assert_eq!(plan.added, vec!["list-form".to_string()]);
}

/// Every file under `dir` as app-relative path → text, byte-wise sorted.
fn read_tree(dir: &std::path::Path) -> BTreeMap<String, String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if dir.is_dir() {
        walk(dir, dir, &mut out);
    }
    out
}

/// The golden cases shared with the TypeScript engine in vice
/// (`scripts/apply-fixtures/`, vendored verbatim into
/// `tests/fixtures/apply/`): each case is `tree/` + `examples/<name>/` +
/// `request.json` → `expected/` (exactly the written files) or
/// `expected-error.txt` (the refusal, byte for byte). Examples load through
/// the real `example.json` loader, so both engines read the same inputs.
#[test]
fn shared_golden_cases_match_the_typescript_engine() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/apply");
    let mut cases: Vec<_> = std::fs::read_dir(&root)
        .unwrap_or_else(|_| panic!("missing golden fixtures at {}", root.display()))
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    cases.sort();
    assert!(cases.len() >= 5, "golden cases in {}", root.display());
    for case in cases {
        let request: serde_json::Value =
            serde_json::from_slice(&std::fs::read(case.join("request.json")).unwrap()).unwrap();
        let template = request["template"].as_str().unwrap();
        let names: Vec<&str> = request["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let examples: Vec<ExampleInput> = std::fs::read_dir(case.join("examples"))
            .unwrap()
            .flatten()
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                crate::examples::load_example(&entry.path(), &name)
                    .unwrap_or_else(|| panic!("{}: example {name} fails to load", case.display()))
                    .apply_input()
            })
            .collect();
        let tree = read_tree(&case.join("tree"));
        let result = plan_apply(&tree, template, &examples, &names);
        let error_file = case.join("expected-error.txt");
        if error_file.is_file() {
            let want = std::fs::read_to_string(&error_file).unwrap();
            let got = result.expect_err(&format!("{}: expected a refusal", case.display()));
            assert_eq!(got.0.trim_end(), want.trim_end(), "{}", case.display());
        } else {
            let plan = result.unwrap_or_else(|e| panic!("{}: {e}", case.display()));
            let got: BTreeMap<String, String> = plan.writes.into_iter().collect();
            assert_eq!(got, read_tree(&case.join("expected")), "{}", case.display());
        }
    }
}

/// Minimum-version (`packages`) gates, mirroring the TypeScript engine's
/// `packages` and `bun.lock tolerance` suites. The shared golden cases
/// above prove the refusal strings byte for byte; these pin the semver
/// edges directly: numeric prerelease ordering, release-beats-prerelease,
/// stale locks, bad versions, bad metadata, and bun's trailing commas.
fn packaged(name: &str, packages: &[(&str, &str)]) -> ExampleInput {
    let mut example = example(
        name,
        "app",
        &[("pages/need.ts", "export const need = 1;\n")],
    );
    for (pkg, req) in packages {
        example
            .packages
            .insert((*pkg).to_string(), (*req).to_string());
    }
    example
}

fn pkg_tree(package_json: &str, bun_lock: Option<&str>) -> BTreeMap<String, String> {
    let mut out = tree(&[("package.json", package_json)]);
    if let Some(lock) = bun_lock {
        out.insert("bun.lock".to_string(), lock.to_string());
    }
    out
}

fn pinned_lock(pinned: &str) -> String {
    format!(
        "{{\"lockfileVersion\": 1, \"packages\": {{\"coatx\": [\"coatx@{pinned}\", \"\", {{}}, \"x\"]}}}}"
    )
}

const PKG_JSON_BETA2: &str =
    "{\"name\": \"t\", \"dependencies\": {\"ilha\": \"^0.17.4\", \"@ilha/ui-sdk\": \"0.1.0-beta.3\", \"coatx\": \"^0.1.0-beta.2\"}}\n";
const PKG_JSON_BETA3: &str =
    "{\"name\": \"t\", \"dependencies\": {\"ilha\": \"^0.17.4\", \"@ilha/ui-sdk\": \"0.1.0-beta.3\", \"coatx\": \"^0.1.0-beta.3\"}}\n";

#[test]
fn packages_prerelease_ordering_is_numeric() {
    // beta.11 > beta.3 numerically (not lexicographically): satisfied.
    let tree = pkg_tree(PKG_JSON_BETA2, Some(&pinned_lock("0.1.0-beta.11")));
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let plan = plan_apply(&tree, "app", &[need], &["need"]).unwrap();
    assert_eq!(plan.added, vec!["need".to_string()]);
}

#[test]
fn packages_release_satisfies_prerelease_minimum() {
    let tree = pkg_tree(PKG_JSON_BETA2, Some(&pinned_lock("0.1.0")));
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let plan = plan_apply(&tree, "app", &[need], &["need"]).unwrap();
    assert_eq!(plan.added, vec!["need".to_string()]);
}

#[test]
fn packages_unsatisfied_refuses_with_upgrade_path() {
    let tree = pkg_tree(PKG_JSON_BETA2, Some(&pinned_lock("0.1.0-beta.2")));
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let err = plan_apply(&tree, "app", &[need], &["need"]).unwrap_err();
    assert_eq!(
        err.0,
        "example \"need\" needs coatx >=0.1.0-beta.3 but this app has coatx 0.1.0-beta.2 (from bun.lock). Bump \"coatx\" in package.json, then reinstall: \"bun install\" on the CLI, or commit the package.json change and ship on Outer (the deploy refreshes bun.lock)."
    );
}

#[test]
fn packages_stale_lockfile_refuses_with_regeneration_fix() {
    // package.json lists the package but bun.lock resolves nothing for it.
    let tree = pkg_tree(
        PKG_JSON_BETA3,
        Some("{\"lockfileVersion\": 1, \"packages\": {}}"),
    );
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let err = plan_apply(&tree, "app", &[need], &["need"]).unwrap_err();
    assert!(
        err.0.contains(
            "but bun.lock has no resolved version for coatx (package.json lists it, so the lockfile is stale)"
        ),
        "unexpected: {}",
        err.0
    );
}

#[test]
fn packages_bad_installed_version_refuses() {
    let tree = pkg_tree(PKG_JSON_BETA3, Some(&pinned_lock("yesterday")));
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let err = plan_apply(&tree, "app", &[need], &["need"]).unwrap_err();
    assert!(
        err.0
            .contains("installed coatx version \"yesterday\" (from bun.lock) is not valid semver"),
        "unexpected: {}",
        err.0
    );
}

#[test]
fn packages_missing_lockfile_falls_back_to_range_lower_bound() {
    // No lockfile: the range's lower bound decides, and the message says so.
    let tree = pkg_tree(PKG_JSON_BETA2, None);
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let err = plan_apply(&tree, "app", &[need], &["need"]).unwrap_err();
    assert!(
        err.0.contains(
            "(from package.json: there is no bun.lock, so this is the range's lower bound)"
        ),
        "unexpected: {}",
        err.0
    );
    // A satisfying range applies without any lockfile.
    let tree = pkg_tree(PKG_JSON_BETA3, None);
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let plan = plan_apply(&tree, "app", &[need], &["need"]).unwrap();
    assert_eq!(plan.added, vec!["need".to_string()]);
}

#[test]
fn packages_bad_metadata_is_rejected() {
    // Only ">=" ranges and exact versions are requirements.
    assert!(parse_requirement("^0.1.0").is_none());
    assert!(parse_requirement(">=0.1.0-beta.3").is_some());
    assert!(parse_requirement("0.1.0-beta.3").is_some());
    // Package names follow npm rules, like the TypeScript engine.
    assert!(!crate::examples::is_valid_package("not a package"));
    assert!(crate::examples::is_valid_package("@ilha/ui-sdk"));
}

#[test]
fn packages_bun_lock_tolerates_trailing_commas() {
    // bun writes trailing commas (JSONC-ish) into bun.lock; commas inside
    // strings must survive the strip.
    let lock = "{\n  \"lockfileVersion\": 2,\n  \"packages\": {\n    \"coatx\": [\"coatx@0.1.0-beta.2\", \"\", {}, \"sha,},x\",],\n  },\n}\n";
    let tree = pkg_tree(PKG_JSON_BETA2, Some(lock));
    let need = packaged("need", &[("coatx", "<=0.1.0-beta.2")]);
    let plan = plan_apply(&tree, "app", &[need], &["need"]).unwrap();
    assert_eq!(plan.added, vec!["need".to_string()]);
}

/// The reviewer's parity table against the canonical TypeScript engine
/// (vice bba7075): every row must agree exactly.
#[test]
fn packages_lower_bound_matches_typescript_edges() {
    let text = |range: &str| lower_bound(range).map(|v| version_text(&v));
    // A trailing dot is dropped before the parse, like the regex.
    assert_eq!(text("^1.2.3-beta."), Some("1.2.3-beta".to_string()));
    assert_eq!(text("1.2.3-beta..1"), Some("1.2.3-beta".to_string()));
    // A leading-zero prerelease identifier fails the whole bound.
    assert_eq!(text("^1.2.3-01"), None);
    // The first match decides, even when it fails to parse: no scanning on.
    assert_eq!(text("^01.2.3 || 1.4.0"), None);
    // Ordinary bounds are unaffected.
    assert_eq!(
        text(">=0.1.0-beta.2 <0.2.0"),
        Some("0.1.0-beta.2".to_string())
    );
    assert_eq!(text("workspace:*"), None);
}

#[test]
fn packages_parse_version_matches_typescript_bounds() {
    // Numeric prerelease runs accept any length, like `Number`.
    assert!(parse_version("1.2.3-99999999999999999999").is_some());
    // Core parts reject leading zeros and anything above 2^53-1.
    assert!(parse_version("1.2.3-01").is_none());
    assert!(parse_version("01.2.3").is_none());
    assert!(parse_version("9007199254740993.0.0").is_none());
    assert!(parse_version("9007199254740991.0.0").is_some());
}

#[test]
fn packages_misshapen_lock_falls_back_to_the_range() {
    // A lock whose `packages` is not an object does not resolve: the
    // package.json range decides, like the canonical engine.
    let tree = pkg_tree(
        PKG_JSON_BETA3,
        Some("{\"lockfileVersion\": 1, \"packages\": []}"),
    );
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let plan = plan_apply(&tree, "app", &[need], &["need"]).unwrap();
    assert_eq!(plan.added, vec!["need".to_string()]);
    // ... and a shortfall refuses through the range path, not the lock.
    let tree = pkg_tree(
        PKG_JSON_BETA2,
        Some("{\"lockfileVersion\": 1, \"packages\": []}"),
    );
    let need = packaged("need", &[("coatx", ">=0.1.0-beta.3")]);
    let err = plan_apply(&tree, "app", &[need], &["need"]).unwrap_err();
    assert!(
        err.0.contains(
            "(from package.json: there is no bun.lock, so this is the range's lower bound)"
        ),
        "unexpected: {}",
        err.0
    );
}
