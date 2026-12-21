//! Preview deploys (Pro): try a change at a temporary URL before it goes live.
//!
//! Previews live on Noite: `commit {preview: true}` lands on the
//! per-(app, account) preview draft ref and Noite builds a preview target
//! for its tip (flat `<slug-prefix>-p-<hash8>` hosts resolved through
//! Noite's API, not through this process). Promote fast-forwards `main` to
//! the draft tip; discard deletes the draft ref. See
//! `crate::mcp::tools::preview` for the shared promote/discard path.
//!
//! The four preview columns on the app row are legacy native-fleet state
//! (preview commit, touch timestamp, two loopback ports). No production
//! path writes them any more — the native preview fleet is gone — but the
//! columns stay so status surfaces can keep reading them and delete can
//! keep clearing them. [`preview_key`] still names the legacy bucket prefix
//! (`fleets/{slug}--preview/`) the delete path sweeps.

use sqlx::SqlitePool;

use crate::apps::App;

/// The host suffix marking a preview: `<slug>--preview.<apps_domain>`.
/// One DNS label, so `*.outer.now` covers `<slug>--preview.outer.now`.
/// (`preview.<slug>.outer.now` would be two labels and is NOT covered.)
/// Single source: [`outer_guards::PREVIEW_HOST_SUFFIX`].
pub use outer_guards::PREVIEW_HOST_SUFFIX;

/// One app's active preview, resolved from its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub sha: String,
    pub updated_at_ms: i64,
    pub port: u16,
    pub internal_port: u16,
}

/// The app's preview, if one is active. All four columns are set or cleared
/// together; a partially-set row (only possible after a crashed write)
/// reads as no preview rather than a broken one.
pub fn preview_of(app: &App) -> Option<Preview> {
    Some(Preview {
        sha: app.preview_sha.clone()?,
        updated_at_ms: app.preview_updated_at?,
        port: app.preview_port?,
        internal_port: app.preview_internal_port?,
    })
}

/// The fleet/bucket/workdir identity for `slug`'s preview. Distinct from the
/// live slug in every namespaced surface (bucket prefix, state dir, cgroup
/// leaf, fleet map key) while sharing the app uid (same trust domain).
pub fn preview_key(slug: &str) -> String {
    format!("{slug}{PREVIEW_HOST_SUFFIX}")
}

/// The public URL of `slug`'s preview.
pub fn preview_url(scheme: &str, slug: &str, apps_domain: &str, port_suffix: &str) -> String {
    format!("{scheme}://{slug}{PREVIEW_HOST_SUFFIX}.{apps_domain}{port_suffix}")
}

/// Clear the preview columns (delete path; Noite draft/target cleanup is the
/// preview tool's own, through Noite's API).
pub async fn clear_preview_row(pool: &SqlitePool, app_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE app SET preview_sha = NULL, preview_updated_at = NULL, \
         preview_port = NULL, preview_internal_port = NULL WHERE id = ?1",
    )
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_shapes_are_single_label() {
        assert_eq!(preview_key("grocery"), "grocery--preview");
        assert_eq!(
            preview_url("https", "grocery", "outer.now", ""),
            "https://grocery--preview.outer.now"
        );
    }
}
