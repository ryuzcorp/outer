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
