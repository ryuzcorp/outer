//! The native platform: today's implementation against the local
//! database and bare git mirrors. Zero behaviour change for unflagged
//! apps — these are the same primitives the existing call sites already
//! use, moved behind the [`Platform`](super::Platform) trait so later
//! slices can switch on [`PlatformKind`](super::PlatformKind).

use sqlx::SqlitePool;

use super::{
    ArchiveInfo, ChangedFile, CommitDetail, CommitResult, CommitSummary, CreateProject,
    DeploymentInfo, DiffResult, FileContent, FormatSkipped, HistoryPage, PendingCommit, Platform,
    PlatformError, ProjectGrant, ProjectRef, RollbackResult, SearchHit, SearchOptions,
    SearchResults, TreeEntry, TreeListing,
};

/// Native backend state: the pool, the uid/port allocation ranges, and the
/// git mirror handles the read methods resolve through — the same
/// `ensure_synced` + `local::` path the MCP tools and console use today.
/// The plan cap is read per owner at create time, exactly like
/// [`crate::apps::create`] callers do today.
pub struct NativePlatform {
    pool: SqlitePool,
    alloc: crate::apps::Allocation,
    store: crate::store::Store,
    git: crate::git::manifest::GitConfig,
    sync: crate::git::manifest::GitSync,
}

impl NativePlatform {
    pub fn new(
        pool: SqlitePool,
        alloc: crate::apps::Allocation,
        store: crate::store::Store,
        git: crate::git::manifest::GitConfig,
        sync: crate::git::manifest::GitSync,
    ) -> Self {
        Self {
            pool,
            alloc,
            store,
            git,
            sync,
        }
    }

    /// The synced bare mirror for `slug`, the same call the MCP tools and
    /// console used before the backend split. Callers map the failure with
    pub(crate) async fn mirror_for(&self, slug: &str) -> Result<std::path::PathBuf, PlatformError> {
        crate::git::manifest::ensure_synced(&self.store, &self.git, &self.sync, slug)
            .await
            .map_err(PlatformError::Internal)
    }

    /// One deploy row for `app`, the same read `deploy_status` serves.
    /// `None` when the id names no run of that kind.
    pub(crate) async fn deploy_row(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        preview: bool,
    ) -> Result<Option<crate::mcp::tools::DeployRow>, PlatformError> {
        let kind = if preview {
            crate::deploy::DeployKind::Preview
        } else {
            crate::deploy::DeployKind::Main
        };
        crate::mcp::tools::deploy_by(&self.pool, &project.app_id, Some(deploy_id), kind)
            .await
            .map_err(|err| PlatformError::Internal(err.into()))
    }
}

/// Flatten per-file grep hits to the caller's limit: the hits in order,
/// plus whether matches remain past the limit. A count landing exactly on
/// the limit is not truncated — nothing was cut.
fn flatten_search(files: &[crate::git::local::FileHits], limit: usize) -> (Vec<SearchHit>, bool) {
    let mut hits = Vec::new();
    let mut cut = false;
    'files: for file in files {
        for hit in &file.matches {
            if hits.len() >= limit {
                cut = true;
                break 'files;
            }
            hits.push(SearchHit {
                path: file.path.clone(),
                line: hit.line,
                text: hit.text.clone(),
                before: hit.before.clone(),
                after: hit.after.clone(),
            });
        }
    }
    (hits, cut)
}

impl Platform for NativePlatform {
    async fn create_project(&self, req: CreateProject<'_>) -> Result<ProjectRef, PlatformError> {
        let plan: Option<String> = sqlx::query_scalar("SELECT plan FROM user WHERE id = ?1")
            .bind(req.owner_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| PlatformError::Internal(err.into()))?;
        let app = crate::apps::create(
            &self.pool,
            req.owner_id,
            req.slug,
            req.name,
            &self.alloc,
            crate::limits::app_limit(&plan.unwrap_or_default()),
        )
        .await
        .map_err(|err| PlatformError::Internal(err.into()))?;
        Ok(ProjectRef {
            app_id: app.id,
            slug: app.slug,
            noite_project_id: None,
        })
    }

    async fn list_projects(&self, owner_id: &str) -> Result<Vec<ProjectRef>, PlatformError> {
        let apps = crate::apps::list(&self.pool)
            .await
            .map_err(PlatformError::Internal)?;
        Ok(apps
            .into_iter()
            .filter(|app| app.owner_id == owner_id)
            .map(|app| ProjectRef {
                app_id: app.id,
                slug: app.slug,
                noite_project_id: None,
            })
            .collect())
    }

    async fn delete_project(&self, project: &ProjectRef) -> Result<(), PlatformError> {
        let removed = crate::apps::delete_row(&self.pool, &project.app_id)
            .await
            .map_err(PlatformError::Internal)?;
        if removed {
            Ok(())
        } else {
            Err(PlatformError::Internal(anyhow::anyhow!(
                "native project {} is gone",
                project.slug
            )))
        }
    }

    async fn mint_grant(
        &self,
        _project: &ProjectRef,
        _scopes: &[&str],
        _label: &str,
    ) -> Result<ProjectGrant, PlatformError> {
        Ok(ProjectGrant::local())
    }
    async fn read_tree(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        prefix: Option<&str>,
        _label: &str,
    ) -> Result<TreeListing, PlatformError> {
        use crate::git::local;
        let bare = self.mirror_for(&project.slug).await?;
        let (sha, files, truncated) = local::list_files(&bare, rev, prefix, 5000)
            .await
            .map_err(PlatformError::Internal)?;
        Ok(TreeListing {
            sha,
            files: files
                .into_iter()
                .map(|f| TreeEntry {
                    path: f.path,
                    size: f.size,
                })
                .collect(),
            truncated,
        })
    }

    async fn read_file(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        path: &str,
        _label: &str,
    ) -> Result<FileContent, PlatformError> {
        use crate::git::local;
        let bare = self.mirror_for(&project.slug).await?;
        let (sha, bytes) = local::read_blob(&bare, rev, path)
            .await
            .map_err(PlatformError::Internal)?;
        // `blob_sha` failing after a successful read is unexpected (a race
        // with a concurrent rewrite at most): keep the file, pin or no pin,
        // like the pre-Platform reader did.
        let blob = local::blob_sha(&bare, Some(&sha), path)
            .await
            .map(|(_, blob)| blob)
            .unwrap_or_default();
        Ok(FileContent {
            sha,
            blob,
            size: bytes.len() as u64,
            truncated: false,
            // Native leaves binary detection to the callers' NUL scan, as
            // today; Noite sets it from the server side.
            binary: false,
            bytes,
        })
    }

    async fn search(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        query: &str,
        opts: &SearchOptions,
        _label: &str,
    ) -> Result<SearchResults, PlatformError> {
        use crate::git::local;
        let bare = self.mirror_for(&project.slug).await?;
        let grep = local::GrepOptions {
            regex: opts.regex,
            case_insensitive: opts.case_insensitive,
            word: opts.word,
            paths: opts.paths.clone(),
            include_generated: opts.include_generated,
            context: opts.context,
        };
        let (sha, files, truncated) = local::grep_search(&bare, rev, query, &grep)
            .await
            .map_err(PlatformError::Internal)?;
        let (hits, cut) = flatten_search(&files, opts.limit);
        let truncated = truncated || cut;
        let git_ref = rev.unwrap_or(&sha).to_string();
        Ok(SearchResults {
            sha,
            git_ref,
            hits,
            truncated,
        })
    }

    async fn history(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        path: Option<&str>,
        skip: usize,
        limit: usize,
        _label: &str,
    ) -> Result<HistoryPage, PlatformError> {
        use crate::git::local;
        let bare = self.mirror_for(&project.slug).await?;
        // `local::log` resolves `rev` (default: `main`): an explicit sha
        // fails loudly instead of paging the wrong tip, and pages its own
        // history rather than `main`'s.
        let (head, entries, next_skip) = local::log(&bare, rev, path, skip, limit)
            .await
            .map_err(PlatformError::Internal)?;
        Ok(HistoryPage {
            head,
            commits: entries
                .into_iter()
                .map(|e| CommitSummary {
                    sha: e.sha,
                    author_name: e.author_name,
                    author_email: e.author_email,
                    at: e.at,
                    message: e.message,
                })
                .collect(),
            next_skip,
        })
    }

    async fn commit_detail(
        &self,
        project: &ProjectRef,
        sha: &str,
        paths: &[String],
        _label: &str,
    ) -> Result<CommitDetail, PlatformError> {
        use crate::git::local;
        let bare = self.mirror_for(&project.slug).await?;
        // `paths` rides the git pathspec, the exact pre-Platform call:
        // stats still name every file, only the patch narrows.
        let shown = local::show(&bare, sha, paths)
            .await
            .map_err(PlatformError::Internal)?;
        // The local reader reports root-ness but not the parent sha; read
        // it the same way the console diff route does.
        let parents = if shown.root {
            Vec::new()
        } else {
            local::parent_of(&bare, &shown.commit.sha)
                .await
                .map_err(PlatformError::Internal)?
                .into_iter()
                .collect()
        };
        Ok(CommitDetail {
            commit: CommitSummary {
                sha: shown.commit.sha,
                author_name: shown.commit.author_name,
                author_email: shown.commit.author_email,
                at: shown.commit.at,
                message: shown.commit.message,
            },
            files: shown
                .stats
                .into_iter()
                .map(|s| ChangedFile {
                    path: s.path,
                    status: s.status,
                    added: s.added,
                    removed: s.removed,
                    binary: s.binary,
                })
                .collect(),
            patch: shown.patch,
            truncated: shown.truncated,
            root: shown.root,
            parents,
        })
    }

    async fn diff(
        &self,
        project: &ProjectRef,
        base: &str,
        head: &str,
        _label: &str,
    ) -> Result<DiffResult, PlatformError> {
        use crate::git::local;
        let bare = self.mirror_for(&project.slug).await?;
        let (base_sha, head_sha, stats, patch, truncated) = local::diff_range(&bare, base, head)
            .await
            .map_err(PlatformError::Internal)?;
        Ok(DiffResult {
            base_sha,
            head_sha,
            files: stats
                .into_iter()
                .map(|s| ChangedFile {
                    path: s.path,
                    status: s.status,
                    added: s.added,
                    removed: s.removed,
                    binary: s.binary,
                })
                .collect(),
            patch,
            truncated,
        })
    }

    async fn archive(
        &self,
        project: &ProjectRef,
        rev: Option<&str>,
        _label: &str,
    ) -> Result<ArchiveInfo, PlatformError> {
        // Today's export path zips locally and uploads to the store; the
        // presigned-URL shape below is what both the MCP tool and the
        // console endpoint already return, so native adapts through it.
        let outcome = crate::git::export::export_app(
            &crate::git::export::ExportDeps {
                pool: &self.pool,
                store: &self.store,
                git: &self.git,
                sync: &self.sync,
            },
            crate::git::export::ExportParams {
                slug: &project.slug,
                app_id: &project.app_id,
                rev,
                caps: &crate::git::export::ExportCaps::default(),
                now: chrono::Utc::now(),
            },
        )
        .await
        .map_err(|err| PlatformError::Internal(err.into()))?;
        Ok(ArchiveInfo {
            sha: outcome.sha,
            url: outcome.url,
            size_bytes: outcome.bytes,
            expires_at: outcome.expires_at,
        })
    }

    async fn commit_direct(
        &self,
        project: &ProjectRef,
        req: PendingCommit,
        _label: &str,
    ) -> Result<CommitResult, PlatformError> {
        // Today's commit path, moved verbatim: validate, apply, format and
        // publish through the manifest WAL. Failures travel as the commit
        // error itself, so callers map both backends with `from_commit`.
        // Admission is taken here, before any ref effect, and held through
        // the publish and its repair.
        let admitted = self
            .sync
            .admit(&self.pool, &project.app_id, "platform-commit")
            .await
            .map_err(|denied| PlatformError::Invalid(denied.to_string()))?;
        let outcome = crate::git::commit::commit_with_outcome(
            &self.store,
            &self.git,
            &admitted,
            &project.slug,
            crate::git::commit::CommitRequest {
                message: req.message,
                base: req.base,
                changes: req.changes,
                author: crate::git::commit::Author {
                    name: req.author_name,
                    email: req.author_email,
                },
            },
        )
        .await
        .map_err(|err| PlatformError::Commit(Box::new(err)))?;
        Ok(CommitResult {
            sha: outcome.sha,
            formatted: outcome.formatted,
            format_skipped: outcome
                .format_skipped
                .into_iter()
                .map(|s| FormatSkipped {
                    path: s.path,
                    reason: s.reason,
                })
                .collect(),
        })
    }

    async fn deployment_status(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        preview: bool,
        _label: &str,
    ) -> Result<DeploymentInfo, PlatformError> {
        // Today's deploy-row read: the same row `deploy_status` serves.
        let row = self
            .deploy_row(project, deploy_id, preview)
            .await?
            .ok_or_else(|| PlatformError::Invalid(format!("no deploy {deploy_id:?}")))?;
        Ok(DeploymentInfo {
            deploy_id: row.deploy_id,
            sha: row.sha,
            status: row.status,
            error: row.error,
            platform_status: None,
        })
    }

    async fn deployment_log(
        &self,
        project: &ProjectRef,
        deploy_id: &str,
        preview: bool,
        _label: &str,
    ) -> Result<String, PlatformError> {
        // The stored build tail, exactly what `deploy_status {log: true}`
        // merges into its answer.
        let row = self
            .deploy_row(project, deploy_id, preview)
            .await?
            .ok_or_else(|| PlatformError::Invalid(format!("no deploy {deploy_id:?}")))?;
        Ok(row.log_tail.unwrap_or_default())
    }

    async fn rollback(
        &self,
        project: &ProjectRef,
        sha: &str,
        author_name: &str,
        author_email: &str,
        _label: &str,
    ) -> Result<RollbackResult, PlatformError> {
        // Today's rollback commit (a new commit restoring the target tree);
        // the caller triggers the deploy itself, so no deployment yet.
        // Admission covers the rollback's ref publish only.
        let admitted = self
            .sync
            .admit(&self.pool, &project.app_id, "platform-rollback")
            .await
            .map_err(|denied| PlatformError::Invalid(denied.to_string()))?;
        let restored = crate::git::commit::rollback(
            &self.store,
            &self.git,
            &admitted,
            &project.slug,
            sha,
            &crate::git::commit::Author {
                name: author_name.to_string(),
                email: author_email.to_string(),
            },
        )
        .await
        .map_err(|err| PlatformError::Commit(Box::new(err)))?;
        Ok(RollbackResult {
            sha: restored,
            deploy_id: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> (
        tempfile::TempDir,
        SqlitePool,
        crate::apps::Allocation,
        crate::store::Store,
        crate::git::manifest::GitConfig,
        crate::git::manifest::GitSync,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let alloc = crate::apps::Allocation {
            uid_range: (210_000, 210_009),
            port_range: (18_000, 18_099),
        };
        let store = crate::store::Store::memory();
        let git = crate::git::manifest::GitConfig::new(dir.path().join("git"), None);
        let sync = crate::git::manifest::GitSync::default();
        (dir, pool, alloc, store, git, sync)
    }

    fn backend(
        pool: SqlitePool,
        alloc: crate::apps::Allocation,
        store: crate::store::Store,
        git: crate::git::manifest::GitConfig,
        sync: crate::git::manifest::GitSync,
    ) -> NativePlatform {
        NativePlatform::new(pool, alloc, store, git, sync)
    }

    #[tokio::test]
    async fn native_round_trips_create_list_delete() {
        let (_dir, pool, alloc, store, git, sync) = setup().await;
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let backend = backend(pool.clone(), alloc, store, git, sync);
        let created = backend
            .create_project(CreateProject {
                owner_id: &owner,
                slug: "groceries",
                name: Some("Groceries"),
            })
            .await
            .unwrap();
        assert_eq!(created.slug, "groceries");
        assert!(created.noite_project_id.is_none());
        // The new row reads back native with no hosted id: the migration
        // default covers every pre-existing row, and new native rows keep it.
        let row = crate::apps::get_by_slug(&pool, "groceries")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.platform, crate::platform::PlatformKind::Native);
        assert_eq!(row.noite_project_id, None);
        let listed = backend.list_projects(&owner).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].app_id, created.app_id);
        backend.delete_project(&created).await.unwrap();
        assert!(backend.list_projects(&owner).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn native_create_is_scoped_to_owner() {
        let (_dir, pool, alloc, store, git, sync) = setup().await;
        let ana = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let bob = crate::apps::ensure_account(&pool, "bob@example.com")
            .await
            .unwrap();
        let backend = backend(pool.clone(), alloc, store, git, sync);
        backend
            .create_project(CreateProject {
                owner_id: &ana,
                slug: "ana-app",
                name: None,
            })
            .await
            .unwrap();
        assert!(backend.list_projects(&bob).await.unwrap().is_empty());
        assert_eq!(backend.list_projects(&ana).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn native_mint_grant_is_local() {
        let (_dir, pool, alloc, store, git, sync) = setup().await;
        let backend = backend(pool, alloc, store, git, sync);
        let project = ProjectRef {
            app_id: "x".to_string(),
            slug: "x".to_string(),
            noite_project_id: None,
        };
        let grant = backend
            .mint_grant(&project, &["project:read"], "test")
            .await
            .unwrap();
        assert!(grant.bearer.is_empty());
    }

    #[test]
    fn flatten_search_exact_cap_is_not_truncated() {
        use crate::git::local::{FileHits, GrepHit};
        fn hit(n: u64) -> GrepHit {
            GrepHit {
                line: n,
                text: format!("m{n}"),
                before: Vec::new(),
                after: Vec::new(),
            }
        }
        // Exactly at the limit: a full page, never a cut.
        let files = vec![FileHits {
            path: "a.ts".to_string(),
            matches: (1..=200).map(hit).collect(),
        }];
        let (hits, cut) = flatten_search(&files, 200);
        assert_eq!(hits.len(), 200);
        assert!(!cut, "200 hits at limit 200 is exact, not truncated");
        // One past the limit: capped with the cut marked.
        let files = vec![FileHits {
            path: "a.ts".to_string(),
            matches: (1..=201).map(hit).collect(),
        }];
        let (hits, cut) = flatten_search(&files, 200);
        assert_eq!(hits.len(), 200);
        assert!(cut, "a 201st hit past the limit marks truncated");
        // Under the limit never cuts, across files in order.
        let files = vec![
            FileHits {
                path: "a.ts".to_string(),
                matches: vec![hit(1)],
            },
            FileHits {
                path: "b.ts".to_string(),
                matches: vec![hit(2)],
            },
        ];
        let (hits, cut) = flatten_search(&files, 200);
        assert_eq!(hits.len(), 2);
        assert!(!cut);
        assert_eq!(hits[1].path, "b.ts");
    }

    async fn seed_repo(
        store: &crate::store::Store,
        git: &crate::git::manifest::GitConfig,
        sync: &crate::git::manifest::GitSync,
    ) -> String {
        use crate::git::commit::{Author, CommitChanges, CommitRequest, FileWrite, WriteBody};
        use crate::git::{commit, manifest};
        manifest::init_repo(store, git, sync, "groceries")
            .await
            .unwrap();
        let write = |path: &str, body: &str| FileWrite {
            path: path.to_string(),
            body: WriteBody::Text(body.to_string()),
            expect_blob: None,
        };
        commit::commit(
            store,
            git,
            sync,
            "groceries",
            CommitRequest {
                message: "seed two dirs".to_string(),
                base: None,
                changes: CommitChanges {
                    writes: vec![
                        write("src/a.ts", "const a = 1;\n"),
                        write("other/b.ts", "const b = 2;\n"),
                    ],
                    ..Default::default()
                },
                author: Author {
                    name: "ana".to_string(),
                    email: "id@example.com".to_string(),
                },
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn native_show_narrows_patch_to_paths() {
        use crate::platform::Platform as _;
        let (_dir, pool, alloc, store, git, sync) = setup().await;
        let sha = seed_repo(&store, &git, &sync).await;
        let backend = backend(pool, alloc, store, git, sync);
        let project = ProjectRef {
            app_id: "x".to_string(),
            slug: "groceries".to_string(),
            noite_project_id: None,
        };
        let detail = backend
            .commit_detail(&project, &sha, &["src".to_string()], "test")
            .await
            .unwrap();
        assert!(
            detail.patch.contains("src/a.ts"),
            "paths must keep the src section"
        );
        assert!(
            !detail.patch.contains("other/b.ts"),
            "paths must drop the unfiltered section"
        );
        assert_eq!(detail.files.len(), 2, "stats still name every changed file");
    }
}
