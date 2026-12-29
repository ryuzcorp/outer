//! Slice-1 contract probes against a cloud Noite instance (stack spec §7
//! phase 3).
//!
//! These tests are `#[ignore]`d: they need a live Noite with
//! `NOITE_TENANCY=cloud` and `NOITE_INGRESS=external`. The `noite-contract`
//! CI job boots one from the pinned image, bootstraps a service principal
//! plus an instance grant through the runner admin CLI, and runs this file
//! with the two env vars below set. Run locally with:
//!
//! ```sh
//! OUTER_NOITE_API=http://127.0.0.1:8080 OUTER_NOITE_GRANT_FILE=/path/to/bearer \
//!   cargo test --locked --test noite_contract -- --ignored
//! ```
//!
//! Without `OUTER_NOITE_GRANT_FILE` every test returns early: the default
//! `cargo test` suite never dials Noite.

use outer::config::NoiteConfig;
use outer::platform::{CreateProject, NoitePlatform, Platform, PlatformError, ProjectRef, Reader};
use std::path::PathBuf;

/// The client when the contract environment is present, else `None` (the
/// caller returns `Ok(())` early: unconfigured means skip, not failure).
/// A set `OUTER_NOITE_GRANT_FILE` that does not build a client panics: the
/// contract job configured Noite and must fail, never pass without a
/// single Noite request.
fn contract_client() -> Option<NoitePlatform> {
    let grant_file = std::env::var("OUTER_NOITE_GRANT_FILE").ok()?;
    let cfg = NoiteConfig {
        api_base: std::env::var("OUTER_NOITE_API")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string()),
        grant_file: PathBuf::from(grant_file),
        object_endpoint: std::env::var("OUTER_NOITE_OBJECT_ENDPOINT").ok(),
        cname_target: std::env::var("OUTER_NOITE_CNAME_TARGET").ok(),
        edge_base: std::env::var("OUTER_NOITE_EDGE").ok(),
        edge_trusted_uid: std::env::var("OUTER_NOITE_EDGE_TRUSTED_UID")
            .ok()
            .and_then(|raw| raw.parse().ok()),
        edge_socket: std::env::var("OUTER_NOITE_EDGE_SOCKET")
            .ok()
            .map(std::path::PathBuf::from),
    };
    Some(
        NoitePlatform::new(&cfg)
            .expect("OUTER_NOITE_GRANT_FILE is set but the Noite client failed to build"),
    )
}

/// Unique slug per test run: restarts never collide with earlier projects.
fn unique_slug(tag: &str) -> String {
    format!(
        "outer-ci-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock before epoch")
            .as_millis()
    )
}

async fn create(client: &NoitePlatform, owner: &str, slug: &str) -> ProjectRef {
    client
        .create_project(CreateProject {
            owner_id: owner,
            slug,
            name: None,
        })
        .await
        .unwrap_or_else(|err| panic!("create_project({slug}) failed: {err}"))
}

fn project_id(project: &ProjectRef) -> &str {
    project
        .noite_project_id
        .as_deref()
        .expect("hosted project must carry its Noite id")
}

/// The live instance must be on the `cloud` profile: `/ready` reports
/// cloud tenancy with the external owner-match proof and no legacy
/// `hosted` refusal block (which the profile removed).
#[tokio::test]
#[ignore]
async fn ready_reports_cloud_profile() {
    let Some(_client) = contract_client() else {
        return;
    };
    let api =
        std::env::var("OUTER_NOITE_API").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let res = reqwest::Client::new()
        .get(format!("{api}/ready"))
        .send()
        .await
        .expect("GET /ready failed");
    assert_eq!(res.status().as_u16(), 200, "Noite /ready must be 200");
    let body: serde_json::Value = res.json().await.expect("Noite /ready is not JSON");
    assert_eq!(body["ok"], true, "/ready not ok: {body}");
    assert_eq!(body["tenancy"], "cloud", "/ready tenancy: {body}");
    assert!(
        body.get("hosted").is_none(),
        "cloud profile must not report a hosted block: {body}"
    );
    assert_eq!(
        body["edge_ingress"]["mode"], "external",
        "/ready edge_ingress: {body}"
    );
    assert_eq!(
        body["edge_ingress"]["policy"], "owner-match",
        "/ready edge_ingress: {body}"
    );
}

/// Full lifecycle through the `Platform` trait: create, owner-label list,
/// label patch, idempotent create retry, delete, list-after-delete.
#[tokio::test]
#[ignore]
async fn lifecycle_create_list_delete_round_trip() {
    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-lifecycle";
    let slug = unique_slug("life");

    let project = create(&client, owner, &slug).await;
    assert_eq!(project.slug, slug);
    assert!(!project_id(&project).is_empty());

    // The owner-label filter finds it; a label it does not carry finds nothing.
    let listed = client
        .list_projects(owner)
        .await
        .expect("list_projects failed");
    assert!(
        listed.iter().any(|p| p.slug == slug),
        "created project {slug} missing from owner listing"
    );

    // Record the Outer app id, then resolve by it the way the adapter does.
    client
        .set_labels(
            project_id(&project),
            [("outer.app".to_string(), "app-1".to_string())].into(),
        )
        .await
        .expect("set_labels(outer.app) failed");

    // Idempotent retry: the same owner+slug replays the same project
    // instead of creating a second one (same deterministic idempotency key).
    let replay = create(&client, owner, &slug).await;
    assert_eq!(
        project_id(&replay),
        project_id(&project),
        "idempotent create retry created a second project"
    );

    client
        .delete_project(&project)
        .await
        .expect("delete_project failed");
    let after = client
        .list_projects(owner)
        .await
        .expect("list_projects after delete failed");
    assert!(
        after.iter().all(|p| p.slug != slug),
        "deleted project {slug} still listed"
    );
}

/// The grant cache mints once per project/scope-set/label: the second
/// cached call returns the first bearer, while the raw mint (what the
/// probes that must observe the server use) hands out a fresh one.
#[tokio::test]
#[ignore]
async fn grant_cache_mints_once_per_action() {
    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-grants";
    let slug = unique_slug("grant");
    let project = create(&client, owner, &slug).await;
    let id = project_id(&project).to_string();

    let first = client
        .mint_grant(&project, &["project:read"], "mcp:commit")
        .await
        .expect("first mint failed");
    let second = client
        .mint_grant(&project, &["project:read"], "mcp:commit")
        .await
        .expect("second mint failed");
    assert_eq!(
        first.bearer, second.bearer,
        "grant cache minted twice for one action"
    );

    let raw = client
        .mint_grant_uncached(&id, &["project:read"], "mcp:commit")
        .await
        .expect("uncached mint failed");
    assert_ne!(
        raw.bearer, first.bearer,
        "uncached mint returned the cached bearer"
    );

    // The minted project grant authenticates: it carries project:read on
    // this project (used below for the refusal probes too).
    let api =
        std::env::var("OUTER_NOITE_API").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let res = reqwest::Client::new()
        .get(format!("{api}/api/v1/projects/{id}"))
        .bearer_auth(&raw.bearer)
        .send()
        .await
        .expect("project:read GET failed to send");
    assert!(
        res.status().is_success(),
        "minted project:read grant refused: {}",
        res.status()
    );

    client.delete_project(&project).await.ok();
}

/// Scope refusals, fail-before style: `project:sandbox` is never mintable
/// (400, on the cloud profile too), and a project-scoped bearer cannot mint
/// further grants (minting needs `instance:grants`, which only the service
/// grant holds).
#[tokio::test]
#[ignore]
async fn scope_refusals_sandbox_and_grant_mint() {
    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-refusals";
    let slug = unique_slug("refuse");
    let project = create(&client, owner, &slug).await;
    let id = project_id(&project).to_string();

    let sandbox = client
        .mint_grant_uncached(&id, &["project:sandbox"], "probe:sandbox")
        .await;
    match sandbox {
        Err(PlatformError::Api { status, .. }) => assert_eq!(
            status, 400,
            "project:sandbox mint refused with {status}, expected 400"
        ),
        Err(err) => panic!("project:sandbox mint failed with transport error: {err}"),
        Ok(_) => panic!("project:sandbox mint unexpectedly succeeded"),
    }

    let scoped = client
        .mint_grant_uncached(&id, &["project:read"], "probe:refusal")
        .await
        .expect("setup mint failed");
    let api =
        std::env::var("OUTER_NOITE_API").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let res = reqwest::Client::new()
        .post(format!("{api}/api/v1/grants"))
        .bearer_auth(&scoped.bearer)
        .json(&serde_json::json!({
            "projectId": id,
            "scopes": ["project:read"],
            "label": "probe:escalation",
        }))
        .send()
        .await
        .expect("escalation probe failed to send");
    assert_eq!(
        res.status().as_u16(),
        403,
        "project grant minting a grant was not refused with 403"
    );

    client.delete_project(&project).await.ok();
}

/// Delete then re-create the same slug: the second create must hand back a
/// fresh live project (listed exactly once), never a replay of the deleted
/// one. If Noite replays the deleted project or 409s here, that is a Noite
/// bug — report it to Main, do not work around it in the adapter.
#[tokio::test]
#[ignore]
async fn recreate_after_delete_mints_a_fresh_project() {
    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-recreate";
    let slug = unique_slug("recreate");

    let first = create(&client, owner, &slug).await;
    let first_id = project_id(&first).to_string();
    client
        .delete_project(&first)
        .await
        .expect("delete_project failed");
    let listed = client
        .list_projects(owner)
        .await
        .expect("list_projects after delete failed");
    assert!(
        listed.iter().all(|p| p.slug != slug),
        "deleted project {slug} still listed"
    );

    let second = match client
        .create_project(CreateProject {
            owner_id: owner,
            slug: &slug,
            name: None,
        })
        .await
    {
        Ok(project) => project,
        Err(PlatformError::Api { status: 409, .. }) => {
            panic!("REPORT TO MAIN: Noite 409s the re-create after delete for slug {slug}")
        }
        Err(err) => panic!("re-create of {slug} failed: {err}"),
    };
    let second_id = project_id(&second).to_string();
    assert_ne!(
        first_id, second_id,
        "REPORT TO MAIN: Noite replayed the deleted project {first_id} for slug {slug}"
    );
    // The fresh project is live and listed exactly once.
    let api =
        std::env::var("OUTER_NOITE_API").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
    let res = reqwest::Client::new()
        .get(format!("{api}/api/v1/projects/{second_id}"))
        .bearer_auth(
            std::fs::read_to_string(
                std::env::var("OUTER_NOITE_GRANT_FILE").expect("grant file env"),
            )
            .expect("grant file")
            .trim()
            .to_string(),
        )
        .send()
        .await
        .expect("project read failed to send");
    assert!(
        res.status().is_success(),
        "re-created project {second_id} is not live: {}",
        res.status()
    );
    let listed = client
        .list_projects(owner)
        .await
        .expect("list_projects after re-create failed");
    assert_eq!(
        listed.iter().filter(|p| p.slug == slug).count(),
        1,
        "re-created slug {slug} must list exactly once"
    );

    client.delete_project(&second).await.ok();
}

/// API base for the raw seeding calls below (the client hides it).
fn api_base() -> String {
    std::env::var("OUTER_NOITE_API").unwrap_or_else(|_| "http://127.0.0.1:8080".to_string())
}

/// One direct commit through the Noite commits API: the probe needs
/// content before the reads have anything to return. Returns the new sha.
async fn post_seed_commit(
    client: &NoitePlatform,
    project: &ProjectRef,
    tag: &str,
    message: &str,
    mut body: serde_json::Value,
) -> String {
    use outer::platform::Platform as _;
    let grant = client
        .mint_grant(project, &["project:deploy"], "contract:seed")
        .await
        .unwrap_or_else(|err| panic!("seed mint failed: {err}"));
    body["message"] = serde_json::json!(message);
    body["author"] = serde_json::json!({"name": "contract", "email": "contract@outer.now"});
    body["idempotencyKey"] = serde_json::json!(format!("outer-ci-seed-{tag}"));
    let res = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/projects/{}/commits",
            api_base(),
            project_id(project)
        ))
        .bearer_auth(grant.bearer)
        .json(&body)
        .send()
        .await
        .expect("seed commit failed to send");
    assert!(
        res.status().is_success(),
        "seed commit refused: {}",
        res.status()
    );
    res.json::<serde_json::Value>()
        .await
        .expect("seed commit body")
        .get("sha")
        .and_then(serde_json::Value::as_str)
        .expect("seed commit sha")
        .to_string()
}

async fn seed_commit(
    client: &NoitePlatform,
    project: &ProjectRef,
    tag: &str,
    files: &[(&str, &str)],
    message: &str,
) -> String {
    let puts: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, content)| serde_json::json!({"path": path, "content": content}))
        .collect();
    post_seed_commit(
        client,
        project,
        tag,
        message,
        serde_json::json!({"puts": puts}),
    )
    .await
}

async fn seed_draft_commit(
    client: &NoitePlatform,
    project: &ProjectRef,
    tag: &str,
    files: &[(&str, &str)],
    message: &str,
    parent: &str,
    draft: &str,
) -> String {
    let puts: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, content)| serde_json::json!({"path": path, "content": content}))
        .collect();
    post_seed_commit(
        client,
        project,
        tag,
        message,
        serde_json::json!({
            "puts": puts,
            "mode": "draft",
            "draft": draft,
            "parent": parent,
        }),
    )
    .await
}

/// Every read-cluster method against one seeded project: tree (full and
/// prefixed), file, search, history (list, paging, path filter), commit
/// detail and diff. Fails before the adapter routes these tools.
#[tokio::test]
#[ignore]
async fn reads_tree_file_search_history_detail_diff_round_trip() {
    use outer::platform::{Platform as _, SearchOptions};
    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-reads";
    let slug = unique_slug("reads");
    let project = create(&client, owner, &slug).await;

    let sha1 = seed_commit(
        &client,
        &project,
        &slug,
        &[
            (
                "pages/index.tsx",
                "export default function Page() {\n  return \"hello\";\n}\n",
            ),
            ("AGENTS.md", "# rules\n\nBe kind.\n"),
        ],
        "seed two files",
    )
    .await;
    let sha2 = seed_commit(
        &client,
        &project,
        &format!("{slug}-2"),
        &[(
            "pages/index.tsx",
            "export default function Page() {\n  return \"hello world\";\n}\n",
        )],
        "seed second commit\n\nwhy it changed",
    )
    .await;

    // Tree: full listing, then the prefix slice.
    let tree = client
        .read_tree(&project, None, None, "contract:read")
        .await
        .expect("read_tree failed");
    assert_eq!(tree.sha, sha2, "tree must resolve to the tip");
    assert_eq!(tree.files.len(), 2, "tree must name both files");
    assert!(!tree.truncated);
    let index = tree
        .files
        .iter()
        .find(|f| f.path == "pages/index.tsx")
        .expect("page in tree");
    assert_eq!(index.lines, Some(3), "read_tree must request line counts");
    let sub = client
        .read_tree(&project, Some(&sha2), Some("pages"), "contract:read")
        .await
        .expect("prefixed read_tree failed");
    assert_eq!(sub.files.len(), 1);
    assert_eq!(sub.files[0].path, "pages/index.tsx");
    assert_eq!(sub.files[0].lines, Some(3));

    // File: bytes, blob pin and size at both tips.
    let file = client
        .read_file(&project, Some(&sha1), "pages/index.tsx", "contract:read")
        .await
        .expect("read_file failed");
    assert_eq!(file.sha, sha1);
    assert!(!file.blob.is_empty(), "read must report the blob pin");
    assert!(String::from_utf8(file.bytes.clone())
        .expect("utf8")
        .contains("hello"));
    assert!(!file.binary && !file.truncated);

    // Search: the word at the tip.
    let results = client
        .search(
            &project,
            None,
            "hello world",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: false,
                paths: Vec::new(),
                include_generated: false,
                context: 1,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("search failed");
    assert_eq!(results.sha, sha2);
    assert!(
        results
            .hits
            .iter()
            .any(|h| h.path == "pages/index.tsx" && h.line == 2),
        "search must hit the seeded line"
    );

    // Context mapping: matches at lines 10 and 20 with radius 1. The
    // line before a distant match belongs to it (`hit2.before=[19]`),
    // and lines between the windows belong to neither. Lines 30 and 31
    // are adjacent matches: each carries the other on its facing side,
    // mirroring the adjacent_matches_borrow_each_other unit case.
    let probe_text = (1..=33)
        .map(|n| match n {
            10 => "needle ten".to_string(),
            20 => "needle twenty".to_string(),
            30 => "needle thirty".to_string(),
            31 => "needle thirty-one".to_string(),
            _ => format!("filler {n}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    seed_commit(
        &client,
        &project,
        &format!("{slug}-3"),
        &[("context.txt", probe_text.as_str())],
        "seed context probe",
    )
    .await;
    let ctx = client
        .search(
            &project,
            None,
            "needle",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: false,
                paths: Vec::new(),
                include_generated: false,
                context: 1,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("context search failed");
    let hit10 = ctx
        .hits
        .iter()
        .find(|h| h.path == "context.txt" && h.line == 10)
        .expect("search must hit line 10");
    assert_eq!(hit10.before, vec!["filler 9".to_string()]);
    assert_eq!(hit10.after, vec!["filler 11".to_string()]);
    let hit20 = ctx
        .hits
        .iter()
        .find(|h| h.path == "context.txt" && h.line == 20)
        .expect("search must hit line 20");
    assert_eq!(hit20.before, vec!["filler 19".to_string()]);
    assert_eq!(hit20.after, vec!["filler 21".to_string()]);
    let hit30 = ctx
        .hits
        .iter()
        .find(|h| h.path == "context.txt" && h.line == 30)
        .expect("search must hit line 30");
    assert_eq!(hit30.before, vec!["filler 29".to_string()]);
    assert_eq!(hit30.after, vec!["needle thirty-one".to_string()]);
    let hit31 = ctx
        .hits
        .iter()
        .find(|h| h.path == "context.txt" && h.line == 31)
        .expect("search must hit line 31");
    assert_eq!(hit31.before, vec!["needle thirty".to_string()]);
    assert_eq!(hit31.after, vec!["filler 32".to_string()]);

    // History: three commits, newest first; skip pages past the first.
    let page = client
        .history(&project, None, None, 0, 50, "contract:read")
        .await
        .expect("history failed");
    assert_eq!(page.commits.len(), 3);
    assert_eq!(page.commits[0].message, "seed context probe");
    assert_eq!(
        page.commits[1].message, "seed second commit\n\nwhy it changed",
        "history joins the subject and body"
    );
    assert_eq!(page.next_skip, 3);
    let page2 = client
        .history(&project, None, None, 1, 50, "contract:read")
        .await
        .expect("paged history failed");
    assert_eq!(page2.commits.len(), 2, "skip must page past the tip");
    let touched = client
        .history(&project, None, Some("AGENTS.md"), 0, 50, "contract:read")
        .await
        .expect("path history failed");
    assert_eq!(
        touched.commits.len(),
        1,
        "only the first commit touches AGENTS.md"
    );

    // Detail: the tip names its file with +/- counts and a patch.
    let detail = client
        .commit_detail(&project, &sha2, &[], "contract:read")
        .await
        .expect("commit_detail failed");
    assert_eq!(detail.commit.sha, sha2);
    assert_eq!(
        detail.commit.message,
        "seed second commit\n\nwhy it changed"
    );
    assert_eq!(detail.files.len(), 1);
    assert_eq!(detail.files[0].status, 'M');
    assert!(!detail.patch.is_empty());

    // Diff: the second commit modifies exactly one file.
    let compared = client
        .diff(&project, &sha1, &sha2, "contract:read")
        .await
        .expect("diff failed");
    assert_eq!(
        (compared.base_sha.as_str(), compared.head_sha.as_str()),
        (sha1.as_str(), sha2.as_str())
    );
    assert_eq!(compared.files.len(), 1);
    assert_eq!(compared.files[0].path, "pages/index.tsx");

    // Divergent two-dot diff: a draft forks off sha1 while main moved to
    // sha2. Three-dot would only show the draft's addition; two-dot also
    // shows main's modification reversed.
    let draft = "contract-draft";
    seed_draft_commit(
        &client,
        &project,
        &format!("{slug}-draft"),
        &[("src/draft.ts", "export const draft = 1;\n")],
        "draft addition",
        &sha1,
        draft,
    )
    .await;
    let divergent = client
        .diff(
            &project,
            &sha2,
            &format!("refs/drafts/{draft}"),
            "contract:read",
        )
        .await
        .expect("divergent diff failed");
    let mut paths: Vec<(String, char)> = divergent
        .files
        .into_iter()
        .map(|f| (f.path, f.status))
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            ("pages/index.tsx".to_string(), 'M'),
            ("src/draft.ts".to_string(), 'A'),
        ],
        "diff must request two-dot mode"
    );

    // Line-count budgets and search options pass through to the server. A
    // fourth commit adds a binary file and a generated bundle carrying the
    // same query term. Binary rides base64 puts (text puts refuse NUL
    // content); files past the 256 KB commit cap refuse at commit time,
    // so the tree cap path has no live probe.
    post_seed_commit(
        &client,
        &project,
        &format!("{slug}-4"),
        "seed caps probe",
        serde_json::json!({"puts": [
            {"path": "bin.dat", "contentBase64": "YQBiCg=="},
            {"path": "dist/bundle.js", "content": "console.log(\"hello world\");\n"},
        ]}),
    )
    .await;
    let capped = client
        .read_tree(&project, None, None, "contract:read")
        .await
        .expect("capped read_tree failed");
    let capped_entry = |path: &str| {
        capped
            .files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("{path} missing from the tip tree"))
    };
    let bin = capped_entry("bin.dat");
    assert_eq!(bin.lines, None, "binary reports no line count");
    let binfile = client
        .read_file(&project, None, "bin.dat", "contract:read")
        .await
        .expect("binary read_file failed");
    assert!(binfile.binary, "binary content flags binary");

    // The generated bundle stays out of default search but answers when
    // the gate opens; regex, whole words, case folding and path globs
    // reach the server unchanged.
    let plain = client
        .search(
            &project,
            None,
            "hello world",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: false,
                paths: Vec::new(),
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("plain search failed");
    assert!(
        plain
            .hits
            .iter()
            .any(|h| h.path == "pages/index.tsx" && h.line == 2),
        "the tip still carries the seeded line"
    );
    assert!(
        plain.hits.iter().all(|h| h.path != "dist/bundle.js"),
        "generated files stay out by default: {:?}",
        plain.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    let generated = client
        .search(
            &project,
            None,
            "hello world",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: false,
                paths: Vec::new(),
                include_generated: true,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("generated search failed");
    assert!(
        generated.hits.iter().any(|h| h.path == "dist/bundle.js"),
        "include_generated opts back in: {:?}",
        generated.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    let regexed = client
        .search(
            &project,
            None,
            "hell. world",
            &SearchOptions {
                regex: true,
                case_insensitive: false,
                word: false,
                paths: Vec::new(),
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("regex search failed");
    assert!(
        regexed
            .hits
            .iter()
            .any(|h| h.path == "pages/index.tsx" && h.line == 2),
        "regex reaches the server"
    );
    let worded = client
        .search(
            &project,
            None,
            "hell",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: true,
                paths: Vec::new(),
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("word search failed");
    assert!(
        worded.hits.is_empty(),
        "whole words must not match inside hello: {:?}",
        worded.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );
    let folded = client
        .search(
            &project,
            None,
            "HELLO WORLD",
            &SearchOptions {
                regex: false,
                case_insensitive: true,
                word: false,
                paths: Vec::new(),
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("case-insensitive search failed");
    assert!(
        folded
            .hits
            .iter()
            .any(|h| h.path == "pages/index.tsx" && h.line == 2),
        "case folding reaches the server"
    );
    let globbed = client
        .search(
            &project,
            None,
            "hello world",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: false,
                paths: vec!["pages/*.tsx".to_string()],
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await
        .expect("glob search failed");
    assert!(
        !globbed.hits.is_empty() && globbed.hits.iter().all(|h| h.path.starts_with("pages/")),
        "path globs narrow the search: {:?}",
        globbed.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
    );

    // Shape validation is the server's: an uncompilable regex and a `..`
    // glob both refuse with a 400.
    let bad_regex = client
        .search(
            &project,
            None,
            "(unclosed",
            &SearchOptions {
                regex: true,
                case_insensitive: false,
                word: false,
                paths: Vec::new(),
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await;
    match bad_regex {
        Err(PlatformError::Api {
            status: 400,
            message,
            ..
        }) => assert!(
            message.contains("regular expression"),
            "the refusal names the regex: {message}"
        ),
        other => panic!("an uncompilable regex must refuse with a 400, got: {other:?}"),
    }
    let bad_glob = client
        .search(
            &project,
            None,
            "hello world",
            &SearchOptions {
                regex: false,
                case_insensitive: false,
                word: false,
                paths: vec!["../x".to_string()],
                include_generated: false,
                context: 0,
                limit: 200,
            },
            "contract:read",
        )
        .await;
    match bad_glob {
        Err(PlatformError::Api {
            status: 400,
            message,
            ..
        }) => assert_eq!(
            message, "Invalid request",
            "the `..` glob refusal message is the server's exact wording"
        ),
        other => panic!("a `..` glob must refuse with a 400, got: {other:?}"),
    }

    client.delete_project(&project).await.ok();
}

/// Archives mint `project:read` and answer a presigned URL, and a direct
/// `project:read` grant gets 200; the legacy `project:deploy` grant stays
/// accepted during rollout. Fails before the adapter stops borrowing the
/// deploy scope for exports.
#[tokio::test]
#[ignore]
async fn archive_mints_read_and_answers_presigned_url() {
    use outer::platform::Platform as _;
    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-archive";
    let slug = unique_slug("archive");
    let project = create(&client, owner, &slug).await;
    let sha = seed_commit(
        &client,
        &project,
        &slug,
        &[("pages/index.tsx", "export default 1;\n")],
        "seed archive",
    )
    .await;

    let info = client
        .archive(&project, None, "contract:export")
        .await
        .expect("archive failed");
    assert_eq!(info.sha, sha, "archive must pin the tip");
    assert!(
        info.url.starts_with("http"),
        "archive must answer a download URL"
    );
    assert!(info.size_bytes > 0);
    assert!(!info.expires_at.is_empty());

    // A read-scoped grant archives on its own (Noite's new contract).
    let read_grant = client
        .mint_grant(&project, &["project:read"], "contract:read")
        .await
        .expect("read mint failed");
    let res = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/projects/{}/archives",
            api_base(),
            project_id(&project)
        ))
        .bearer_auth(&read_grant.bearer)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("archive with read grant failed to send");
    assert_eq!(
        res.status(),
        reqwest::StatusCode::OK,
        "archives with project:read must succeed"
    );
    let archived: serde_json::Value = res.json().await.expect("archive body");
    assert!(
        archived["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("http")),
        "read grant must answer a download URL"
    );

    // A deploy-only grant cannot export source: archives require project:read.
    let deploy_grant = client
        .mint_grant(&project, &["project:deploy"], "contract:deploy-only")
        .await
        .expect("deploy-only mint failed");
    let res = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/projects/{}/archives",
            api_base(),
            project_id(&project)
        ))
        .bearer_auth(&deploy_grant.bearer)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("archive with legacy deploy grant failed to send");
    assert_eq!(
        res.status(),
        reqwest::StatusCode::FORBIDDEN,
        "archives with a deploy-only grant must be refused"
    );

    client.delete_project(&project).await.ok();
}

// ---------------------------------------------------------------------------
// Data cluster (stack spec §4.7): scope separation and a live round trip
// ---------------------------------------------------------------------------

async fn raw_get(path: &str, bearer: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{}{path}", api_base()))
        .bearer_auth(bearer)
        .send()
        .await
        .expect("raw GET failed to send")
}

async fn raw_post(path: &str, bearer: &str, body: serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}{path}", api_base()))
        .bearer_auth(bearer)
        .header("idempotency-key", "contract:data")
        .json(&body)
        .send()
        .await
        .expect("raw POST failed to send")
}

/// Fail-before probes for the data plane's scope split and project scoping:
/// reads need `project:data:read`, every mutation (and the raw query, which
/// Noite gates as a write) needs `project:data:write`, and a grant for one
/// project cannot address another. Runs without a deploy.
#[tokio::test]
#[ignore]
async fn data_scopes_gate_reads_writes_and_cross_project() {
    let Some(client) = contract_client() else {
        return;
    };
    let a = create(&client, "outer-ci-owner-data-a", &unique_slug("data-a")).await;
    let b = create(&client, "outer-ci-owner-data-b", &unique_slug("data-b")).await;
    let id_a = project_id(&a).to_string();
    let id_b = project_id(&b).to_string();

    let read_a = client
        .mint_grant_uncached(&id_a, &["project:data:read"], "contract:data")
        .await
        .expect("read grant mint failed");
    let write_a = client
        .mint_grant_uncached(&id_a, &["project:data:write"], "contract:data")
        .await
        .expect("write grant mint failed");
    let read_b = client
        .mint_grant_uncached(&id_b, &["project:data:read"], "contract:data")
        .await
        .expect("second read grant mint failed");

    // Read route: the read grant passes and an undeployed project answers an
    // empty list (never a 404 oracle).
    let res = raw_get(&format!("/api/v1/projects/{id_a}/data/d1"), &read_a.bearer).await;
    assert_eq!(res.status().as_u16(), 200, "data/d1 read refused");
    let body: serde_json::Value = res.json().await.expect("data/d1 body");
    assert_eq!(
        body.get("databases"),
        Some(&serde_json::json!([])),
        "undeployed project should list zero databases"
    );

    // A write-only grant cannot read.
    let res = raw_get(&format!("/api/v1/projects/{id_a}/data/d1"), &write_a.bearer).await;
    assert_eq!(res.status().as_u16(), 403, "write grant read was not 403");

    // A read-only grant cannot mutate: snapshot create is the cheapest write.
    let res = raw_post(
        &format!("/api/v1/projects/{id_a}/data/d1/demo/snapshots"),
        &read_a.bearer,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        res.status().as_u16(),
        403,
        "read grant snapshot create was not 403"
    );

    // The raw query is a write in Noite's table: 403 for a read grant...
    let res = raw_post(
        &format!("/api/v1/projects/{id_a}/data/d1/demo/query"),
        &read_a.bearer,
        serde_json::json!({"sql": "SELECT 1 AS n", "maxRows": 5}),
    )
    .await;
    assert_eq!(
        res.status().as_u16(),
        403,
        "read grant raw query was not 403"
    );
    // ...and a write grant reaches the route (404: the project has no deploy).
    let res = raw_post(
        &format!("/api/v1/projects/{id_a}/data/d1/demo/query"),
        &write_a.bearer,
        serde_json::json!({"sql": "SELECT 1 AS n", "maxRows": 5}),
    )
    .await;
    assert_eq!(
        res.status().as_u16(),
        404,
        "write grant raw query did not reach the data plane"
    );

    // Project scoping: a grant for B cannot address A's data.
    let res = raw_get(&format!("/api/v1/projects/{id_a}/data/d1"), &read_b.bearer).await;
    assert_eq!(
        res.status().as_u16(),
        403,
        "cross-project read grant was not 403"
    );

    client.delete_project(&a).await.ok();
    client.delete_project(&b).await.ok();
}

/// Full data round trip through the adapter against a project the live job
/// provisioned and deployed from `e2e/noite-data-fixture`:
/// `OUTER_NOITE_DATA_PROJECT=<project id>` (+ optional slug) and
/// `OUTER_NOITE_OBJECT_ENDPOINT` for the snapshot download. With
/// `OUTER_NOITE_DATA_REQUIRED` set, missing setup fails instead of skipping.
#[tokio::test]
#[ignore]
async fn data_round_trip_on_a_deployed_project() {
    use outer::platform::data;
    let required = std::env::var("OUTER_NOITE_DATA_REQUIRED").is_ok();
    let Some(client) = contract_client() else {
        assert!(
            !required,
            "OUTER_NOITE_DATA_REQUIRED is set but the Noite client is not configured"
        );
        return;
    };
    let project_id = match std::env::var("OUTER_NOITE_DATA_PROJECT") {
        Ok(id) => id,
        Err(_) => {
            assert!(
                !required,
                "OUTER_NOITE_DATA_REQUIRED is set but OUTER_NOITE_DATA_PROJECT is missing"
            );
            return;
        }
    };
    if required {
        assert!(
            std::env::var("OUTER_NOITE_OBJECT_ENDPOINT").is_ok(),
            "OUTER_NOITE_DATA_REQUIRED needs OUTER_NOITE_OBJECT_ENDPOINT for the snapshot download"
        );
    }
    let project = ProjectRef {
        app_id: "contract".to_string(),
        slug: std::env::var("OUTER_NOITE_DATA_SLUG").unwrap_or_else(|_| "contract".to_string()),
        noite_project_id: Some(project_id),
    };
    let label = "contract:data";
    eprintln!(
        "contract: project {} ({})",
        project.noite_project_id.as_deref().unwrap_or("?"),
        project.slug
    );

    let dbs = data::d1_databases(&client, &project, label)
        .await
        .expect("d1_databases failed");
    assert!(
        dbs.iter().any(|db| db == "demo"),
        "deployed fixture must bind D1 demo, got {dbs:?}"
    );

    // Fail before the destructive part when the deploy did not apply the
    // fixture migration (a build that dropped D1 must not look like a skip).
    let tables = data::d1_tables(&client, &project, "demo", label)
        .await
        .expect("d1_tables failed");
    assert!(
        tables.1.iter().any(|t| t.name == "data_probe"),
        "deploy did not apply the fixture D1 migration: {:?}",
        tables.1
    );

    // A clean table makes the restore assertion deterministic across reruns
    // against the same fixture project.
    data::d1_query(
        &client,
        &project,
        "demo",
        "DROP TABLE IF EXISTS outer_contract_probe",
        10,
        label,
    )
    .await
    .expect("drop stale probe table failed");
    data::d1_query(
        &client,
        &project,
        "demo",
        "CREATE TABLE outer_contract_probe (id INTEGER PRIMARY KEY, note TEXT NOT NULL)",
        10,
        label,
    )
    .await
    .expect("create probe table failed");
    let schema = data::d1_schema(&client, &project, "demo", "outer_contract_probe", label)
        .await
        .expect("d1_schema failed");
    assert!(schema.columns.iter().any(|c| c.name == "note"));

    // Curated insert: the row the snapshot must later restore.
    let insert = |note: &str| data::D1WriteBody {
        op: "insert".to_string(),
        table: "outer_contract_probe".to_string(),
        key: serde_json::Map::new(),
        values: serde_json::Map::from_iter([(
            "note".to_string(),
            serde_json::Value::String(note.to_string()),
        )]),
    };
    data::d1_write(&client, &project, "demo", &insert("before-snapshot"), label)
        .await
        .expect("d1_write before-snapshot failed");

    let snap = data::snapshot_create(&client, &project, "demo", Some("contract probe"), label)
        .await
        .expect("snapshot_create failed");
    let listed = data::snapshot_list(&client, &project, "demo", label)
        .await
        .expect("snapshot_list failed");
    assert!(listed.iter().any(|s| s.id == snap.id));

    // Destructive change after the snapshot: insert an extra row and delete
    // the snapshot's row through the curated path.
    data::d1_write(&client, &project, "demo", &insert("after-snapshot"), label)
        .await
        .expect("d1_write after-snapshot failed");
    let page = data::d1_rows(
        &client,
        &project,
        "demo",
        "outer_contract_probe",
        &data::D1RowsQuery {
            page: 0,
            page_size: 10,
            sort: None,
            filters: vec![data::D1FilterQuery {
                column: "note".to_string(),
                op: "eq".to_string(),
                value: "before-snapshot".to_string(),
            }],
            search: String::new(),
        },
        label,
    )
    .await
    .expect("d1_rows before delete failed");
    let id_column = page
        .columns
        .iter()
        .position(|c| c == "id")
        .expect("id column");
    let keys: Vec<serde_json::Map<String, serde_json::Value>> = page
        .rows
        .iter()
        .map(|row| {
            serde_json::Map::from_iter([(
                "id".to_string(),
                serde_json::Value::String(row[id_column].clone().unwrap_or_default()),
            )])
        })
        .collect();
    assert_eq!(keys.len(), 1, "expected exactly the snapshot row");
    // Sort and search ride the same rows endpoint: both probe rows match
    // "snapshot", newest id first.
    let ordered = data::d1_rows(
        &client,
        &project,
        "demo",
        "outer_contract_probe",
        &data::D1RowsQuery {
            page: 0,
            page_size: 10,
            sort: Some(data::D1SortQuery {
                column: "id".to_string(),
                desc: true,
            }),
            filters: Vec::new(),
            search: "snapshot".to_string(),
        },
        label,
    )
    .await
    .expect("sorted rows failed");
    assert_eq!(ordered.total, 2, "both probe rows match the search");
    let note_column = ordered
        .columns
        .iter()
        .position(|c| c == "note")
        .expect("note column");
    let ordered_notes: Vec<String> = ordered
        .rows
        .iter()
        .map(|row| row[note_column].clone().unwrap_or_default())
        .collect();
    assert_eq!(
        ordered_notes,
        vec!["after-snapshot".to_string(), "before-snapshot".to_string()],
        "sort desc puts the later insert first"
    );
    let deleted = data::d1_delete_rows(
        &client,
        &project,
        "demo",
        &data::D1DeleteRowsBody {
            table: "outer_contract_probe".to_string(),
            keys,
        },
        label,
    )
    .await
    .expect("d1_delete_rows failed");
    assert_eq!(deleted, 1, "expected one deleted probe row");
    let before_restore = probe_notes(&client, &project, label).await;
    eprintln!("contract: notes after destructive change = {before_restore:?}");
    assert_eq!(
        before_restore,
        vec!["after-snapshot".to_string()],
        "the destructive delete/insert must be visible before the restore"
    );

    // Restore, then re-query: the snapshot's row is back and the later insert
    // is gone (the whole table is rewound, not just the deleted row).
    let restored = data::snapshot_restore(&client, &project, "demo", &snap.id, label)
        .await
        .expect("snapshot_restore failed");
    assert_eq!(restored.restored.id, snap.id);
    assert_ne!(restored.pre_restore.id, snap.id);
    let after_restore = probe_notes(&client, &project, label).await;
    eprintln!(
        "contract: restore of {} (safety net {}) -> notes {after_restore:?}",
        restored.restored.id, restored.pre_restore.id
    );
    assert_eq!(
        after_restore,
        vec!["before-snapshot".to_string()],
        "restore did not put the pre-snapshot rows back"
    );

    // Download the dump through Outer's validated, unauthenticated client:
    // bytes arrive and match the stored size.
    let download = data::snapshot_download(&client, &project, "demo", &snap.id, label)
        .await
        .expect("snapshot_download failed");
    assert!(!download.download_url.is_empty());
    let bytes = data::snapshot_bytes(&client, &download)
        .await
        .expect("snapshot_bytes failed");
    assert!(!bytes.is_empty(), "snapshot dump came back empty");
    assert_eq!(
        bytes.len() as i64,
        download.snapshot.size_bytes,
        "snapshot size disagrees with the downloaded bytes"
    );
    assert!(
        bytes
            .windows(b"before-snapshot".len())
            .any(|window| window == b"before-snapshot"),
        "downloaded dump does not contain the snapshot's row"
    );
    eprintln!(
        "contract: dump {} bytes (advertised {}), contains the snapshot row",
        bytes.len(),
        download.snapshot.size_bytes
    );

    // Raw query still works after the restore and rewinds the table.
    let raw = data::d1_query(
        &client,
        &project,
        "demo",
        "SELECT COUNT(*) AS n FROM outer_contract_probe",
        10,
        label,
    )
    .await
    .expect("raw query failed");
    assert_eq!(raw.columns, vec!["n"]);
    assert_eq!(raw.rows, vec![vec![Some("1".to_string())]]);

    // R2: upload, list with a prefix, preview, raw bytes, delete.
    let key = "outer-contract/probe.txt";
    let uploaded = data::r2_upload(
        &client,
        &project,
        "uploads",
        key,
        Some("text/plain"),
        b"hello contract".to_vec(),
        label,
    )
    .await
    .expect("r2_upload failed");
    assert_eq!(uploaded, 14);
    let listing = data::r2_list(
        &client,
        &project,
        "uploads",
        Some("outer-contract"),
        None,
        label,
    )
    .await
    .expect("r2_list failed");
    assert!(listing.objects.iter().any(|o| o.key == key));
    let file = data::r2_file(&client, &project, "uploads", key, label)
        .await
        .expect("r2_file failed");
    assert_eq!(file.text.as_deref(), Some("hello contract"));
    let raw = data::r2_raw(&client, &project, "uploads", key, label)
        .await
        .expect("r2_raw failed");
    assert_eq!(raw.1, b"hello contract");
    let removed = data::r2_delete(&client, &project, "uploads", &[key.to_string()], label)
        .await
        .expect("r2_delete failed");
    assert_eq!(removed, 1);

    // Durable Objects: at least the declared class lists; inspect is
    // best-effort (a never-instantiated class has no rows).
    let classes = data::do_classes(&client, &project, label)
        .await
        .expect("do_classes failed");
    assert!(!classes.is_empty(), "fixture should declare a DO class");
    data::do_instances(&client, &project, &classes[0], label)
        .await
        .expect("do_instances failed");

    data::d1_query(
        &client,
        &project,
        "demo",
        "DROP TABLE IF EXISTS outer_contract_probe",
        10,
        label,
    )
    .await
    .ok();
}

/// The probe table's `note` column in insertion order.
async fn probe_notes(client: &NoitePlatform, project: &ProjectRef, label: &str) -> Vec<String> {
    let page = outer::platform::data::d1_query(
        client,
        project,
        "demo",
        "SELECT note FROM outer_contract_probe ORDER BY id",
        10,
        label,
    )
    .await
    .expect("re-query probe notes failed");
    page.rows
        .iter()
        .map(|row| row.first().cloned().flatten().unwrap_or_default())
        .collect()
}

/// Slice-4 config surface: limits reconcile, sealed env, project state and
/// the TXT-based custom-domain claim against the live pinned image.
///
/// Scope split proven by behaviour: env and the limit read mint project
/// grants, while domain/limit writes and state use the instance grant.
#[tokio::test]
#[ignore]
async fn config_surface_limits_env_state_and_domains_round_trip() {
    use futures::FutureExt;
    use outer::apps::Visibility;
    use outer::platform::settings::NoiteSettings;

    let Some(client) = contract_client() else {
        return;
    };
    let slug = unique_slug("config");
    let project = create(&client, "outer-ci-owner-config", &slug).await;
    let hosted = NoiteSettings::for_project(&client, project.clone());

    // Run the body under catch_unwind so a failed assertion still deletes
    // the project from a persistent manual instance; CI volumes are
    // destroyed anyway.
    let probe = std::panic::AssertUnwindSafe(async {
        // Initial policy: a full reconcile that renders the plan's values. A
        // second call is a read-only no-op (idempotent retry path).
        hosted
            .apply_plan_limits(
                "free",
                Visibility::Unlisted,
                false,
                Reader::Action("contract:limits"),
            )
            .await
            .expect("apply_plan_limits failed");
        hosted
            .apply_plan_limits(
                "free",
                Visibility::Unlisted,
                false,
                Reader::Action("contract:limits"),
            )
            .await
            .expect("the reconcile retry failed");
        let limits = hosted
            .get_limits(Reader::Action("mcp:open_app"))
            .await
            .expect("get_limits failed");
        assert_eq!(
            limits.monthly_cap,
            Some(0),
            "soft cap stays Outer-side; 0 = uncapped at Noite's hard edge"
        );
        assert_eq!(limits.log_retention_days, Some(1));
        assert_eq!(limits.backups_keep, Some(3));
        assert_eq!(limits.sleep_after_s, Some(900));
        assert_eq!(limits.index_policy.as_deref(), Some("noindex"));

        // configure_app's two Noite-mapped fields patch the same full body.
        hosted
            .set_visibility(Visibility::Public, "mcp:configure_app")
            .await
            .expect("index policy update failed");
        hosted
            .set_always_on("pro", true, "mcp:configure_app")
            .await
            .expect("keep-warm update failed");
        let limits = hosted
            .get_limits(Reader::Action("mcp:open_app"))
            .await
            .expect("get_limits after patch failed");
        assert_eq!(limits.index_policy.as_deref(), Some("index"));
        assert_eq!(limits.sleep_after_s, Some(0));

        // Sealed env: capped write, read back masked, replay the same write,
        // cap refusal, delete.
        let value = "s3cr3t-live-value";
        let row = hosted
            .set_secret_capped("OUTER_CI_KEY", value, 1, "mcp:set_secret")
            .await
            .expect("set_secret_capped failed")
            .expect("the first secret fits the cap");
        assert_eq!(row.name, "OUTER_CI_KEY");
        assert!(row.secret, "the stored row is sealed");
        let rows = hosted
            .list_env("mcp:open_app")
            .await
            .expect("list_env failed");
        let listed = rows
            .iter()
            .find(|row| row.name == "OUTER_CI_KEY")
            .expect("the secret is listed by name");
        assert!(listed.secret);
        let json = serde_json::to_string(&rows).expect("serialize env rows");
        assert!(!json.contains(value), "the value never comes back: {json}");
        hosted
            .set_secret("OUTER_CI_KEY", value, "mcp:set_secret")
            .await
            .expect("the idempotent secret rewrite failed");
        assert_eq!(
            hosted
                .list_env("mcp:open_app")
                .await
                .expect("list after rewrite failed")
                .len(),
            rows.len(),
            "an upsert by name does not duplicate the row"
        );
        assert!(
            hosted
                .set_secret_capped("OUTER_CI_KEY_2", "another", 1, "mcp:set_secret")
                .await
                .expect("capped second write failed")
                .is_none(),
            "the project cap refuses a second name"
        );
        hosted
            .delete_secret("OUTER_CI_KEY", "mcp:set_secret")
            .await
            .expect("delete_secret failed");
        assert!(
            !hosted
                .list_env("mcp:open_app")
                .await
                .expect("list after delete failed")
                .iter()
                .any(|row| row.name == "OUTER_CI_KEY"),
            "the deleted secret is gone"
        );
        assert!(
            hosted
                .set_secret_capped("OUTER_CI_KEY_2", "another", 1, "mcp:set_secret")
                .await
                .expect("capped write after delete failed")
                .is_some(),
            "the freed slot accepts the second name"
        );
        hosted
            .delete_secret("OUTER_CI_KEY_2", "mcp:set_secret")
            .await
            .expect("second delete failed");

        // Project state via instance:state, both directions.
        let held = hosted
            .set_state("held")
            .await
            .expect("set_state held failed");
        assert_eq!(held.state, "held");
        assert_eq!(
            hosted
                .get_state(Reader::Action("mcp:open_app"))
                .await
                .expect("get_state failed")
                .state,
            "held"
        );
        hosted
            .set_state("active")
            .await
            .expect("set_state active failed");

        // Custom domain: cloud tenancy starts pending with a TXT token; a
        // verify without the record fails with Noite's actionable hint.
        let host = format!("{slug}.example.com");
        let claims = hosted.add_domain(&host).await.expect("add_domain failed");
        let claim = claims
            .iter()
            .find(|claim| claim.hostname == host)
            .expect("the claimed hostname is returned");
        assert_eq!(claim.status, "pending", "cloud tenancy demands proof");
        assert!(
            claim
                .verification_token
                .as_deref()
                .is_some_and(|token| !token.is_empty()),
            "a pending claim carries its TXT token"
        );
        let view = claim.view(hosted.cname_target());
        assert_eq!(view.status, "pending");
        assert_eq!(view.txt_records.len(), 1);
        assert_eq!(view.txt_records[0].name, format!("_noite-challenge.{host}"));

        // The domain listing is manager-first against the pinned
        // 3493685 image: the service bearer's `instance:domains` read
        // carries the same pending token as the add plus the server
        // DNS hint. This is a strict requirement on the real pin —
        // the older-pin `project:read` fallback (no token) is proven
        // only in the settings stub tests, never against live Noite.
        let listed = hosted
            .list_domains("mcp:open_app")
            .await
            .expect("list_domains failed");
        let listed_claim = listed
            .iter()
            .find(|claim| claim.hostname == host)
            .expect("the pending claim is listed");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed_claim.verification_token, claim.verification_token,
            "the manager listing on the pinned Noite carries the pending token"
        );
        assert!(
            listed_claim
                .verification_token
                .as_deref()
                .is_some_and(|token| !token.is_empty()),
            "the listed pending token is non-empty"
        );
        assert_eq!(
            listed_claim.challenge_name.as_deref(),
            Some(format!("_noite-challenge.{host}").as_str()),
            "the pinned Noite serves the exact TXT name verify looks up"
        );
        let listed_view = listed_claim.view(hosted.cname_target());
        assert_eq!(listed_view.txt_records.len(), 1);
        assert_eq!(
            listed_view.txt_records[0].value,
            claim.verification_token.as_deref().unwrap_or_default()
        );
        let revealed = hosted.add_domain(&host).await.expect("re-claim failed");
        assert_eq!(revealed.len(), 1, "a re-claim never duplicates the domain");
        assert!(
            revealed[0]
                .verification_token
                .as_deref()
                .is_some_and(|token| !token.is_empty()),
            "the idempotent re-claim reveals the token"
        );

        match hosted.verify_domain(&host).await {
            Err(PlatformError::Api {
                status: 400,
                message,
                ..
            }) => {
                assert!(
                    message.contains("TXT") || message.contains("DNS"),
                    "Noite explains the missing proof: {message}"
                );
            }
            other => panic!("verify without the TXT record must answer a 400, got {other:?}"),
        }
        hosted
            .remove_domain(&host)
            .await
            .expect("remove_domain failed");
        assert!(
            hosted
                .list_domains("mcp:open_app")
                .await
                .expect("list_domains failed")
                .is_empty(),
            "the removed claim is gone"
        );
    })
    .catch_unwind()
    .await;
    let cleanup = client.delete_project(&project).await;
    if let Err(panic) = probe {
        std::panic::resume_unwind(panic);
    }
    cleanup.expect("delete_project failed");
}

/// The `script` build field (`POST …/builds` with `{"script": "verify"}`):
/// the create must be accepted and the receipt must decode, whether or not
/// the pin runs a script stage yet.
///
/// At the current pin (`0.3.0-beta.30`) Noite has no script stage: unknown
/// fields are ignored, so the create answers 200 and the receipt carries no
/// `script` object — Outer then maps the build to `build_only`. Once the
/// pin runs the script, the receipt carries
/// `script: {name: "verify", status}` with
/// `pending | passed | failed | missing`, and the assertions below pin that
/// shape. Either way the probe passes; it fails only when the field is
/// refused or the receipt stops decoding.
#[tokio::test]
#[ignore]
async fn build_script_field_tolerated() {
    use futures::FutureExt;
    use outer::platform::commit::{CommitChanges, FileWrite, WriteBody};
    use outer::platform::PendingCommit;

    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-script";
    let slug = unique_slug("script");
    let project = create(&client, owner, &slug).await;
    let seeded = client
        .commit_direct(
            &project,
            PendingCommit {
                message: "seed static site".to_string(),
                base: None,
                author_name: "contract".to_string(),
                author_email: "contract@outer.now".to_string(),
                changes: CommitChanges {
                    writes: vec![FileWrite {
                        path: "dist/index.html".to_string(),
                        body: WriteBody::Text("<h1>hi</h1>\n".to_string()),
                        expect_blob: None,
                    }],
                    ..Default::default()
                },
                idempotency_key: format!("outer-ci-script-seed-{slug}"),
            },
            "contract:seed",
        )
        .await
        .expect("seed commit failed")
        .sha;

    let probe = std::panic::AssertUnwindSafe(async {
        // Builds only accept a draft ref: stage the seed tree onto one
        // first, exactly like `stage` does.
        let draft = "ci-script";
        client
            .commit_draft(
                &project,
                draft,
                &PendingCommit {
                    message: "stage script probe".to_string(),
                    base: None,
                    author_name: "contract".to_string(),
                    author_email: "contract@outer.now".to_string(),
                    changes: CommitChanges {
                        writes: vec![FileWrite {
                            path: "dist/probe.html".to_string(),
                            body: WriteBody::Text("<h1>probe</h1>\n".to_string()),
                            expect_blob: None,
                        }],
                        ..Default::default()
                    },
                    idempotency_key: format!("outer-ci-script-stage-{slug}"),
                },
                Some(&seeded),
                None,
                "contract:stage",
            )
            .await
            .expect("draft stage failed");
        let receipt = client
            .build_create(
                &project,
                &format!("refs/drafts/{draft}"),
                &format!("outer-ci-script-{slug}"),
                "contract:script",
                Some("verify"),
            )
            .await
            .expect("build_create with script failed");
        match &receipt.script {
            None => eprintln!("pin without build script support: no script object"),
            Some(script) => {
                assert_eq!(script.name, "verify", "the receipt echoes the request");
                assert!(
                    ["pending", "passed", "failed", "missing"].contains(&script.status.as_str()),
                    "unknown script status: {}",
                    script.status
                );
            }
        }
        let deadline = tokio::time::Instant::now() + BUILD_TIMEOUT;
        let terminal = loop {
            let build = client
                .build(&project, &receipt.id, "contract:script")
                .await
                .expect("build poll failed");
            if ["success", "failed", "stale"].contains(&build.status.as_str())
                || tokio::time::Instant::now() >= deadline
            {
                break build;
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        };
        assert!(
            ["success", "failed", "stale"].contains(&terminal.status.as_str()),
            "scripted build never settled: {}",
            terminal.status
        );
    })
    .catch_unwind()
    .await;
    let cleanup = client.delete_project(&project).await;
    if let Err(panic) = probe {
        std::panic::resume_unwind(panic);
    }
    cleanup.expect("delete_project failed");
}

/// How long one build poll may run: hosted builds (install, bundle, stage)
/// take minutes, and the probe drives four of them.
const BUILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
/// Poll one deployment to a terminal status (or the deadline): the
/// writes below drive real builds on hosted Noite, which take minutes.
async fn poll_attempt(
    client: &NoitePlatform,
    project: &ProjectRef,
    deploy_id: &str,
    timeout: std::time::Duration,
) -> outer::platform::DeploymentInfo {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let info = client
            .deployment(project, deploy_id, "contract:poll")
            .await
            .unwrap_or_else(|err| panic!("status of {deploy_id} failed: {err}"));
        if outer::platform::is_terminal_deploy_status(&info.status)
            || tokio::time::Instant::now() >= deadline
        {
            return info;
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// Wait for the production attempt that Noite's own tip deploy queued for
/// `sha` (the promote path publishes main, which auto-deploys). A missing
/// attempt past the deadline is a contract failure: the ship path would
/// then trigger a deploy of its own, and this probe could no longer prove
/// the join.
async fn wait_for_production_attempt(
    client: &NoitePlatform,
    project: &ProjectRef,
    sha: &str,
) -> outer::platform::DeploymentInfo {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
    loop {
        let found = client
            .production_attempt_for(project, sha, "contract:await")
            .await
            .expect("production attempt read failed");
        if let Some(info) = found {
            return info;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "promote must auto-deploy the moved main tip: no production attempt for {sha} \
             appeared in 180s"
        );
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// Slice-3 write round trip through the platform: direct commit (CAS) →
/// identical-request replay → preview build → delete → promote → deploy →
/// terminal status → latest/list → rollback, with the CAS conflict codes
/// and the single-deploy invariant: a deploy that starts after Noite's own
/// tip deploy already finished still joins that attempt instead of queueing
/// a second build of the sha (in-flight coalescing alone cannot do that).
#[tokio::test]
#[ignore]
async fn writes_commit_preview_promote_ship_rollback_round_trip() {
    use outer::platform::commit::{CommitChanges, FileWrite, WriteBody};
    use outer::platform::{PendingCommit, Platform as _};

    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-writes";
    let slug = unique_slug("write");
    let project = create(&client, owner, &slug).await;
    let writes = |text: &str| CommitChanges {
        writes: vec![FileWrite {
            path: "dist/index.html".to_string(),
            body: WriteBody::Text(text.to_string()),
            expect_blob: None,
        }],
        ..Default::default()
    };
    let commit_req = |message: &str, base: Option<String>, text: &str, key: &str| PendingCommit {
        message: message.to_string(),
        base,
        author_name: "contract".to_string(),
        author_email: "contract@outer.now".to_string(),
        changes: writes(text),
        idempotency_key: key.to_string(),
    };

    // A servable static tree through the adapter's own commit path.
    let seeded = client
        .commit_direct(
            &project,
            commit_req(
                "seed static site",
                None,
                "<h1>hi</h1>\n",
                &format!("outer-ci-seed-{slug}"),
            ),
            "contract:seed",
        )
        .await
        .expect("seed commit failed")
        .sha;
    // `commit_direct` publishes main, which Noite auto-deploys; the commit
    // path joins that attempt and only triggers when there is none.
    let attempt = client
        .ensure_production_deploy(
            &project,
            &seeded,
            &format!("outer-ci-deploy-{slug}"),
            "contract:deploy",
        )
        .await
        .expect("seed deploy failed");
    let terminal = poll_attempt(&client, &project, &attempt.deploy_id, BUILD_TIMEOUT).await;
    assert!(
        outer::platform::is_terminal_deploy_status(&terminal.status),
        "seed deploy never settled: {}",
        terminal.status
    );
    // Asking again once the deploy finished must join the finished attempt:
    // Noite coalesces triggers only while one is in flight, so this is the
    // case a bare repeated trigger would double-deploy.
    let rejoined = client
        .ensure_production_deploy(
            &project,
            &seeded,
            &format!("outer-ci-deploy-again-{slug}"),
            "contract:deploy",
        )
        .await
        .expect("seed re-deploy failed");
    assert_eq!(
        rejoined.deploy_id, attempt.deploy_id,
        "a deploy asked for after the first finished must join it, not queue another"
    );

    // Latest and list see the one deploy of the seed sha.
    let latest = client
        .latest_deployment(&project, "contract:latest")
        .await
        .expect("latest failed")
        .expect("no latest after the seed trigger");
    assert_eq!(latest.sha, seeded);
    let listed = client
        .list_deployments(&project, 100, "contract:list")
        .await
        .expect("list failed");
    assert_eq!(
        listed.iter().filter(|info| info.sha == seeded).count(),
        1,
        "exactly one attempt must drive the seed sha"
    );

    // Advance main, then replay a stale base: a typed tip_moved refusal
    // naming the current tip.
    let advanced = client
        .commit_direct(
            &project,
            commit_req(
                "second page",
                Some(seeded.clone()),
                "<h1>hi again</h1>\n",
                &format!("outer-ci-advance-{slug}"),
            ),
            "contract:second",
        )
        .await
        .expect("second commit failed")
        .sha;
    let conflict = client
        .commit_direct(
            &project,
            commit_req(
                "stale page",
                Some(seeded.clone()),
                "<h1>stale</h1>\n",
                &format!("outer-ci-stale-{slug}"),
            ),
            "contract:stale",
        )
        .await
        .expect_err("a stale CAS base must conflict");
    match &conflict {
        PlatformError::Commit(err) => assert!(
            matches!(&**err, outer::platform::commit::CommitError::Conflict { current_sha } if *current_sha == advanced),
            "a stale base must name the current tip, got: {conflict}"
        ),
        other => panic!("a stale base must refuse with a typed conflict, got: {other}"),
    }

    // A stale blob pin is a coded blob_conflict (raw POST: the adapter's
    // materializer would refuse it locally first). The pin is the file's
    // real blob with one hex digit flipped: a pin of zeros is not an
    // "expect absent" sentinel, an absent file conflicts too.
    let real_blob = client
        .read_file(
            &project,
            Some(&advanced),
            "dist/index.html",
            "contract:read",
        )
        .await
        .expect("read of the advanced tip failed")
        .blob;
    let mut stale_pin = real_blob.clone().into_bytes();
    let last = stale_pin.len() - 1;
    stale_pin[last] = if stale_pin[last] == b'0' { b'1' } else { b'0' };
    let stale_pin = String::from_utf8(stale_pin).expect("hex stays utf8");
    let grant = client
        .mint_grant(&project, &["project:deploy"], "contract:pin")
        .await
        .expect("pin mint failed");
    let res = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/projects/{}/commits",
            api_base(),
            project_id(&project)
        ))
        .bearer_auth(grant.bearer)
        .json(&serde_json::json!({
            "message": "stale pin",
            "author": {"name": "contract", "email": "contract@outer.now"},
            "parent": advanced,
            "puts": [{"path": "dist/index.html", "content": "<h1>x</h1>\n",
                      "expectBlob": stale_pin}],
            "idempotencyKey": format!("outer-ci-pin-{slug}"),
        }))
        .send()
        .await
        .expect("stale pin commit failed to send");
    assert_eq!(
        res.status(),
        reqwest::StatusCode::CONFLICT,
        "a stale blob pin must 409"
    );
    let body: serde_json::Value = res.json().await.expect("conflict body");
    assert_eq!(
        body.get("code").and_then(serde_json::Value::as_str),
        Some("blob_conflict"),
        "a stale blob pin must code blob_conflict: {body}"
    );
    assert_eq!(
        body.pointer("/details/kind")
            .and_then(serde_json::Value::as_str),
        Some("blob_conflict"),
        "a stale blob pin must carry typed details: {body}"
    );
    assert_eq!(
        body.pointer("/details/path")
            .and_then(serde_json::Value::as_str),
        Some("dist/index.html"),
        "blob details must name the path: {body}"
    );
    assert_eq!(
        body.pointer("/details/expected")
            .and_then(serde_json::Value::as_str),
        Some(stale_pin.as_str()),
        "blob details must name the expected blob: {body}"
    );
    assert_eq!(
        body.pointer("/details/current")
            .and_then(serde_json::Value::as_str),
        Some(real_blob.as_str()),
        "blob details must name the current blob: {body}"
    );

    // Idempotency replays an identical request: the same direct commit
    // body under the same key returns the first sha instead of committing
    // again. (A draft commit's parent is the moving draft tip, so a draft
    // retry names a different request and Noite answers
    // `idempotency_key_mismatch` — the key's receipt hashes the body.)
    let replayed = client
        .commit_direct(
            &project,
            commit_req(
                "second page",
                Some(seeded.clone()),
                "<h1>hi again</h1>\n",
                &format!("outer-ci-advance-{slug}"),
            ),
            "contract:second",
        )
        .await
        .expect("identical request must replay")
        .sha;
    assert_eq!(
        replayed, advanced,
        "an identical request under the same key must replay the first sha"
    );

    // Patch commits fetch the old-side blobs the shared parser names: add,
    // rename-with-hunks and delete all land through the commits API.
    let patch_commit = |message: &str, base: String, patch: &str, key: &str| PendingCommit {
        message: message.to_string(),
        base: Some(base),
        author_name: "contract".to_string(),
        author_email: "contract@outer.now".to_string(),
        changes: CommitChanges {
            patch: Some(patch.to_string()),
            ..Default::default()
        },
        idempotency_key: key.to_string(),
    };
    let mut patch_base = advanced.clone();
    for (message, patch, key) in [
        (
            "patch add",
            "--- /dev/null\n+++ b/dist/new.txt\n@@ -0,0 +1 @@\n+hello\n",
            "patch-add",
        ),
        (
            "patch rename with hunks",
            "diff --git a/dist/new.txt b/dist/moved.txt\nrename from dist/new.txt\nrename to dist/moved.txt\n--- a/dist/new.txt\n+++ b/dist/moved.txt\n@@ -1 +1 @@\n-hello\n+hello world\n",
            "patch-move",
        ),
        (
            "patch delete",
            "--- a/dist/moved.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-hello world\n",
            "patch-del",
        ),
    ] {
        patch_base = client
            .commit_direct(
                &project,
                patch_commit(message, patch_base, patch, &format!("outer-ci-{key}-{slug}")),
                "contract:patch",
            )
            .await
            .unwrap_or_else(|err| panic!("{message} failed: {err}"))
            .sha;
    }
    // The rename moved content and the delete removed it; the original
    // page is untouched.
    assert!(client
        .read_file(
            &project,
            Some(&patch_base),
            "dist/moved.txt",
            "contract:patch"
        )
        .await
        .is_err_and(|err| err.is_not_found()));
    assert_eq!(
        client
            .read_file(
                &project,
                Some(&patch_base),
                "dist/index.html",
                "contract:patch"
            )
            .await
            .expect("index.html read failed")
            .bytes,
        b"<h1>hi again</h1>\n"
    );

    // Fresh server draft per stage; each stage replays the full local op
    // list onto the draft tip.
    let draft = format!("d-{slug}");
    let draft = draft
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect::<String>();
    let draft_sha = client
        .commit_draft(
            &project,
            &draft,
            &commit_req(
                "draft page",
                Some(patch_base.clone()),
                "<h1>draft</h1>\n",
                &format!("outer-ci-draft-{slug}"),
            ),
            Some(&patch_base),
            Some(&patch_base),
            "contract:draft",
        )
        .await
        .expect("draft commit failed")
        .sha;
    // Preview the draft tip, poll it to terminal, delete the target (twice:
    // a repeat delete reads as done).
    let launch = client
        .preview_create(
            &project,
            &format!("refs/drafts/{draft}"),
            "contract:preview",
        )
        .await
        .expect("preview create failed");
    let preview = poll_attempt(&client, &project, &launch.deploy_id, BUILD_TIMEOUT).await;
    assert!(
        outer::platform::is_terminal_deploy_status(&preview.status),
        "preview deploy never settled: {}",
        preview.status
    );
    // Production and preview are separate surfaces: the draft sha appears
    // only in the preview list, and the live latest is never that build.
    let preview_attempts = client
        .deployments_for(&project, true, 100, "contract:surface")
        .await
        .expect("preview deployments failed");
    assert!(
        preview_attempts.iter().any(|info| info.sha == draft_sha),
        "the preview attempt for {draft_sha} must list on the preview surface"
    );
    let live_attempts = client
        .deployments_for(&project, false, 100, "contract:surface")
        .await
        .expect("live deployments failed");
    assert!(
        live_attempts.iter().all(|info| info.sha != draft_sha),
        "a preview sha must never list as a live deploy"
    );
    assert_ne!(
        client
            .latest_deployment_for(&project, false, "contract:surface")
            .await
            .expect("live latest failed")
            .map(|info| info.sha),
        Some(draft_sha),
        "a preview build must not become the app's live latest"
    );
    client
        .preview_delete(&project, &launch.target_id, "contract:preview")
        .await
        .expect("preview delete failed");
    client
        .preview_delete(&project, &launch.target_id, "contract:preview")
        .await
        .expect("a repeat preview delete must read as done");

    // A promote against a stale parent refuses with typed `tip_moved`
    // naming the current main tip. Move main first, then promote the
    // draft against the old tip.
    let bumped = client
        .commit_direct(
            &project,
            commit_req(
                "bump before promote",
                Some(patch_base.clone()),
                "<h1>bumped</h1>\n",
                &format!("outer-ci-bump-{slug}"),
            ),
            "contract:bump",
        )
        .await
        .expect("bump commit failed")
        .sha;
    let stale = client
        .promote(
            &project,
            &draft,
            Some(&patch_base),
            &format!("outer-ci-promote-stale-{slug}"),
            "contract:ship",
        )
        .await
        .expect_err("a stale promote parent must conflict");
    match &stale {
        PlatformError::Commit(err) => assert!(
            matches!(&**err, outer::platform::commit::CommitError::Conflict { current_sha } if *current_sha == bumped),
            "a stale promote must name the current tip, got: {stale}"
        ),
        other => panic!("a stale promote must refuse with a typed conflict, got: {other}"),
    }

    // Noite promotes fast-forward only, so the draft must descend from the
    // tip it names: commit a second draft on top of `bumped` and promote
    // that one (the first draft is a sibling of main since the bump and
    // can never promote).
    let draft2 = format!("d2-{slug}");
    let draft2 = draft2
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect::<String>();
    client
        .commit_draft(
            &project,
            &draft2,
            &commit_req(
                "draft page on the new tip",
                Some(bumped.clone()),
                "<h1>draft on the new tip</h1>\n",
                &format!("outer-ci-draft2-{slug}"),
            ),
            Some(&bumped),
            Some(&bumped),
            "contract:draft2",
        )
        .await
        .expect("second draft commit failed");

    // Promote moves main, and Noite's normal deploy path deploys the moved
    // tip by itself: wait for that automatic attempt and let it settle.
    // The ship path must then join that finished attempt — that is the
    // ordering a trigger alone gets wrong, because `advance_desired`
    // coalesces only while an attempt is in flight.
    let promoted = client
        .promote(
            &project,
            &draft2,
            Some(&bumped),
            &format!("outer-ci-promote-{slug}"),
            "contract:ship",
        )
        .await
        .expect("promote failed");
    let auto = wait_for_production_attempt(&client, &project, &promoted).await;
    let auto = poll_attempt(&client, &project, &auto.deploy_id, BUILD_TIMEOUT).await;
    assert_eq!(
        auto.status, "success",
        "the promote's automatic deploy must serve the static site: {}",
        auto.status
    );
    let ship = client
        .ensure_production_deploy(
            &project,
            &promoted,
            &format!("outer-ci-ship-{slug}"),
            "contract:ship",
        )
        .await
        .expect("ship deploy failed");
    assert_eq!(
        ship.deploy_id, auto.deploy_id,
        "ship must join the finished automatic deploy instead of queueing a second one"
    );
    let settled = poll_attempt(&client, &project, &ship.deploy_id, BUILD_TIMEOUT).await;
    assert_eq!(
        settled.status, "success",
        "the ship's deploy must serve the static site: {}",
        settled.status
    );
    let listed = client
        .list_deployments(&project, 100, "contract:ship-list")
        .await
        .expect("ship list failed");
    assert_eq!(
        listed.iter().filter(|info| info.sha == promoted).count(),
        1,
        "promote plus ship must drive exactly one production deployment"
    );

    // Roll back to the seed once the ship serves; without a serving deploy
    // there is nothing to roll back from.
    if settled.status == "success" {
        let restored = client
            .rollback(
                &project,
                &seeded,
                "contract",
                "contract@outer.now",
                "contract:rollback",
            )
            .await
            .expect("rollback failed");
        let deploy_id = restored
            .deploy_id
            .clone()
            .expect("a rollback must drive a deployment");
        let done = poll_attempt(&client, &project, &deploy_id, BUILD_TIMEOUT).await;
        assert!(
            outer::platform::is_terminal_deploy_status(&done.status),
            "rollback deploy never settled: {}",
            done.status
        );
    }

    client.delete_project(&project).await.ok();
}

/// Server-side edit ops (spec §4.6): exact edits, line edits, inserts and
/// patches apply against the base tree, and a failing exact edit refuses
/// with a typed `edit_mismatch`.
#[tokio::test]
#[ignore]
async fn commit_ops_apply_and_mismatch_round_trip() {
    use outer::platform::commit::{CommitChanges, Edit, FileWrite, Insert, LineEdit, WriteBody};
    use outer::platform::{PendingCommit, Platform as _};

    let Some(client) = contract_client() else {
        return;
    };
    let owner = "outer-ci-owner-ops";
    let slug = unique_slug("ops");
    let project = create(&client, owner, &slug).await;

    let commit_req =
        |message: &str, base: Option<String>, changes: CommitChanges, key: &str| PendingCommit {
            message: message.to_string(),
            base,
            author_name: "contract".to_string(),
            author_email: "contract@outer.now".to_string(),
            changes,
            idempotency_key: key.to_string(),
        };
    let put = |path: &str, text: &str| FileWrite {
        path: path.to_string(),
        body: WriteBody::Text(text.to_string()),
        expect_blob: None,
    };

    // Seed a two-line page plus a scratch file.
    let mut base = client
        .commit_direct(
            &project,
            commit_req(
                "seed ops page",
                None,
                CommitChanges {
                    writes: vec![
                        put("page.txt", "<h1>Groceries</h1>\n<p>fresh</p>\n"),
                        put("scratch.txt", "one\ntwo\nthree\n"),
                    ],
                    ..Default::default()
                },
                &format!("outer-ci-ops-seed-{slug}"),
            ),
            "contract:ops",
        )
        .await
        .expect("seed commit failed")
        .sha;
    let client_ref = &client;
    let project_ref = &project;
    let read = |sha: &str, path: &str| {
        let sha = sha.to_string();
        let path = path.to_string();
        async move {
            client_ref
                .read_file(project_ref, Some(&sha), &path, "contract:ops")
                .await
                .unwrap_or_else(|err| panic!("read {path}@{sha} failed: {err}"))
                .bytes
        }
    };

    // An edit that matches nothing refuses with a typed mismatch.
    let probe = client
        .commit_direct(
            &project,
            commit_req(
                "probe edit semantics",
                Some(base.clone()),
                CommitChanges {
                    edits: vec![Edit {
                        path: "page.txt".to_string(),
                        old: "<h1>Potatoes</h1>".to_string(),
                        new: "<h1>Berries</h1>".to_string(),
                        replace_all: false,
                        expect_blob: None,
                    }],
                    ..Default::default()
                },
                &format!("outer-ci-ops-probe-{slug}"),
            ),
            "contract:ops",
        )
        .await;
    let mismatches = match probe {
        Err(PlatformError::Commit(err)) => match *err {
            outer::platform::commit::CommitError::EditMismatches(mismatches) => mismatches,
            other => panic!("zero-match edit must refuse with a mismatch, got {other}"),
        },
        outcome => panic!("zero-match edit must refuse with a mismatch, got {outcome:?}"),
    };
    assert_eq!(mismatches.0.len(), 1, "one probe edit must fail once");
    assert_eq!(mismatches.0[0].matches, 0);

    // An exact edit applies and reads back.
    base = client
        .commit_direct(
            &project,
            commit_req(
                "exact edit",
                Some(base.clone()),
                CommitChanges {
                    edits: vec![Edit {
                        path: "page.txt".to_string(),
                        old: "<h1>Groceries</h1>".to_string(),
                        new: "<h1>Berries</h1>".to_string(),
                        replace_all: false,
                        expect_blob: None,
                    }],
                    ..Default::default()
                },
                &format!("outer-ci-ops-edit-{slug}"),
            ),
            "contract:ops",
        )
        .await
        .expect("exact edit failed")
        .sha;
    assert_eq!(
        read(&base, "page.txt").await,
        b"<h1>Berries</h1>\n<p>fresh</p>\n"
    );

    // A line edit plus an insert in one commit apply and read back.
    base = client
        .commit_direct(
            &project,
            commit_req(
                "line edit and insert",
                Some(base.clone()),
                CommitChanges {
                    line_edits: vec![LineEdit {
                        path: "scratch.txt".to_string(),
                        start_line: 2,
                        end_line: 2,
                        new: "TWO".to_string(),
                        expect_blob: None,
                    }],
                    inserts: vec![Insert {
                        path: "scratch.txt".to_string(),
                        after_line: 3,
                        text: "four\n".to_string(),
                        expect_blob: None,
                    }],
                    ..Default::default()
                },
                &format!("outer-ci-ops-lines-{slug}"),
            ),
            "contract:ops",
        )
        .await
        .expect("line edit and insert failed")
        .sha;
    assert_eq!(read(&base, "scratch.txt").await, b"one\nTWO\nthree\nfour\n");

    // A unified patch applies and reads back.
    base = client
        .commit_direct(
            &project,
            commit_req(
                "patch the page",
                Some(base.clone()),
                CommitChanges {
                    patch: Some(
                        "--- a/page.txt\n+++ b/page.txt\n@@ -2 +2 @@\n-<p>fresh</p>\n+<p>ripe</p>\n"
                            .to_string(),
                    ),
                    ..Default::default()
                },
                &format!("outer-ci-ops-patch-{slug}"),
            ),
            "contract:ops",
        )
        .await
        .expect("patch commit failed")
        .sha;
    assert_eq!(
        read(&base, "page.txt").await,
        b"<h1>Berries</h1>\n<p>ripe</p>\n"
    );

    // A failing edit refuses with the typed shape: index, path, zero
    // matches and the closest window.
    let refused = client
        .commit_direct(
            &project,
            commit_req(
                "bad edit",
                Some(base.clone()),
                CommitChanges {
                    edits: vec![Edit {
                        path: "page.txt".to_string(),
                        old: "<h1>Potatoes</h1>".to_string(),
                        new: "x".to_string(),
                        replace_all: false,
                        expect_blob: None,
                    }],
                    ..Default::default()
                },
                &format!("outer-ci-ops-bad-{slug}"),
            ),
            "contract:ops",
        )
        .await
        .expect_err("a non-matching edit must fail");
    let PlatformError::Commit(err) = refused else {
        panic!("a bad edit must refuse with a typed commit error, got: {refused}");
    };
    let outer::platform::commit::CommitError::EditMismatches(mismatches) = *err else {
        panic!("a bad edit must refuse with mismatches, got: {err}");
    };
    assert_eq!(mismatches.0.len(), 1);
    assert_eq!(mismatches.0[0].index, 0);
    assert_eq!(mismatches.0[0].path, "page.txt");
    assert_eq!(mismatches.0[0].matches, 0);
    let closest = mismatches.0[0]
        .closest
        .as_ref()
        .expect("a zero-match failure carries the closest window");
    assert!(
        closest.text.contains("Berries"),
        "closest window: {}",
        closest.text
    );

    client.delete_project(&project).await.ok();
}

/// Instance mail against the contract Noite: the compose wires no SMTP
/// relay, so a well-formed send answers `mail_not_configured` — proving the
/// route exists, the bootstrap grant carries `instance:email`, and the
/// refusal is typed (not a 404, a scope denial, or an auth failure).
#[tokio::test]
#[ignore]
async fn instance_email_reports_mail_not_configured_without_smtp() {
    let Some(client) = contract_client() else {
        return;
    };
    let err = client
        .send_instance_email(&outer::platform::InstanceEmail {
            from_name: "Outer".to_string(),
            from_address: "hello@outer.now".to_string(),
            to: "ops@example.com".to_string(),
            subject: "contract probe".to_string(),
            text: "the contract compose has no SMTP relay".to_string(),
            headers: vec![],
        })
        .await
        .expect_err("no SMTP relay: the send must fail");
    assert!(
        matches!(err, outer::platform::InstanceEmailError::NotConfigured),
        "without SMTP the route answers mail_not_configured, got: {err:?}"
    );
}
