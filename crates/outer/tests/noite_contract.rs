//! Slice-1 contract probes against a hosted Noite (stack spec §7 phase 3).
//!
//! These tests are `#[ignore]`d: they need a live Noite with
//! `NOITE_TENANCY=hosted` and `NOITE_INGRESS=external`. The `noite-contract`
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
use outer::platform::{CreateProject, NoitePlatform, Platform, PlatformError, ProjectRef};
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
        dogfood_accounts: Vec::new(),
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
        .get(format!("{api}/v2/projects/{id}"))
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
/// (400), and a project-scoped bearer cannot mint further grants (minting
/// needs `instance:grants`, which only the service grant holds).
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
        .post(format!("{api}/v2/grants"))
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
        .get(format!("{api}/v2/projects/{second_id}"))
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
async fn seed_commit(
    client: &NoitePlatform,
    project: &ProjectRef,
    tag: &str,
    files: &[(&str, &str)],
    message: &str,
) -> String {
    use outer::platform::Platform as _;
    let grant = client
        .mint_grant(project, &["project:deploy"], "contract:seed")
        .await
        .unwrap_or_else(|err| panic!("seed mint failed: {err}"));
    let puts: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, content)| serde_json::json!({"path": path, "content": content}))
        .collect();
    let res = reqwest::Client::new()
        .post(format!(
            "{}/v2/projects/{}/commits",
            api_base(),
            project_id(project)
        ))
        .bearer_auth(grant.bearer)
        .json(&serde_json::json!({
            "message": message,
            "author": {"name": "contract", "email": "contract@outer.now"},
            "puts": puts,
            "idempotencyKey": format!("outer-ci-seed-{tag}"),
        }))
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
        "seed second commit",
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
    let sub = client
        .read_tree(&project, Some(&sha2), Some("pages"), "contract:read")
        .await
        .expect("prefixed read_tree failed");
    assert_eq!(sub.files.len(), 1);
    assert_eq!(sub.files[0].path, "pages/index.tsx");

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
    assert_eq!(detail.files.len(), 1);
    assert_eq!(detail.files[0].status, 'M');
    assert!(!detail.patch.is_empty());

    // Diff: the second commit modifies exactly one file.
    let compared = client
        .diff(&project, &sha1, &sha2, "contract:read")
        .await
        .expect("diff failed");
    assert_eq!((compared.base_sha, compared.head_sha), (sha1, sha2));
    assert_eq!(compared.files.len(), 1);
    assert_eq!(compared.files[0].path, "pages/index.tsx");

    client.delete_project(&project).await.ok();
}

/// Archives mint `project:deploy` and answer a presigned URL; a
/// `project:read` grant must be refused. Fails before the adapter mints
/// the right scope for exports.
#[tokio::test]
#[ignore]
async fn archive_mints_deploy_and_answers_presigned_url() {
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

    // A read-scoped grant must not mint an archive.
    let read_grant = client
        .mint_grant(&project, &["project:read"], "contract:read")
        .await
        .expect("read mint failed");
    let res = reqwest::Client::new()
        .post(format!(
            "{}/v2/projects/{}/archives",
            api_base(),
            project_id(&project)
        ))
        .bearer_auth(read_grant.bearer)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("archive with read grant failed to send");
    assert_eq!(
        res.status(),
        reqwest::StatusCode::FORBIDDEN,
        "archives with project:read must be refused"
    );

    client.delete_project(&project).await.ok();
}
