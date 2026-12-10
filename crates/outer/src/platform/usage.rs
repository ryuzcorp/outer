//! Noite usage feed consumer (stack spec §4.7).
//!
//! One sweep owner pages `GET /v2/usage` with the persisted cursor and
//! applies each whole page in one transaction: the cursor advances only
//! after every record on the page is upserted, so a crash or restart
//! replays a page instead of losing it. Records are at-least-once; the
//! natural key `(app, kind, window)` makes a replay idempotent and never
//! charges a copy twice.
//!
//! Semantics by kind (Noite's own contract):
//! - counters (`requests`, `build_ms`, `cpu_ms`, `log_bytes`) are stable per
//!   key, so a duplicate keeps the larger value and can never regress;
//! - gauges (`r2_bytes`, `durable_bytes`, and a future `d1_bytes`) re-emit
//!   while their window is current and may shrink, so the latest value wins.
//!   A separate cursor-less two-hour tail refreshes those gauges even when
//!   the keyset cursor already passed their window.
//!
//! `durable_bytes` is NOT D1: it is every non-R2 byte under the fleet prefix,
//! including DO/engine state. The D1 cap needs a dedicated `d1_bytes` kind
//! (a complete, versioned logical D1 size per project); until that exists
//! Outer never uses `durable_bytes` as a substitute and never unfreezes a
//! hosted app from it.

use std::collections::HashMap;

use serde::Deserialize;
use sqlx::SqlitePool;

use super::noite::{check_ok, trim_transport, NoitePlatform};

const DEFAULT_LIMIT: usize = 1000;
const MAX_PAGES_PER_TICK: usize = 8;
const TAIL_HOURS: i64 = 2;
const RETAIN_DAYS: i64 = 35;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsagePage {
    #[serde(default)]
    records: Vec<UsageRecord>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageRecord {
    project: String,
    kind: String,
    window: String,
    value: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub records: usize,
    pub pages: usize,
    pub mapped: usize,
    pub unknown_project: usize,
}

/// Consume the feed once. Bounded so one tick cannot page forever; the
/// cursor makes the remainder the next tick's work.
pub async fn consume(
    pool: &SqlitePool,
    noite: Option<&NoitePlatform>,
    now_ms: i64,
) -> anyhow::Result<Counts> {
    let Some(noite) = noite else {
        return Ok(Counts::default());
    };
    let mut counts = Counts::default();
    let persisted: Option<Option<String>> =
        sqlx::query_scalar("SELECT cursor FROM noite_usage_cursor WHERE id = 'noite'")
            .fetch_optional(pool)
            .await?;
    let mut cursor = persisted.flatten();
    for _ in 0..MAX_PAGES_PER_TICK {
        let page = fetch_page(noite, cursor.as_deref(), None).await?;
        counts.pages += 1;
        if page.records.is_empty() {
            break;
        }
        counts.records += page.records.len();
        // Prefer the server's next cursor. On the last page, synthesize the
        // keyset position from the last record when it is a stable counter
        // key. `build_ms` is the one kind with several rows per
        // `(window, project, kind)`, so its last row cannot be named by a
        // bare key; leave the previous cursor and let the next tick replay
        // that page (dedupe makes it free).
        let next = page.next_cursor.clone().or_else(|| {
            page.records
                .last()
                .filter(|record| record.kind != "build_ms")
                .map(|record| format!("{}|{}|{}", record.window, record.project, record.kind))
        });
        let advance = next.clone().or_else(|| cursor.clone());
        let (mapped, unknown) = apply_page(pool, &page.records, now_ms, Some(advance)).await?;
        counts.mapped += mapped;
        counts.unknown_project += unknown;
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
        if page.next_cursor.is_none() {
            break;
        }
    }

    // Gauges for the current hour re-emit under the same key. Refresh the
    // tail without moving the cursor; the dedupe above makes it safe.
    let since = iso(now_ms.saturating_sub(TAIL_HOURS * 3_600_000));
    let tail = fetch_page(noite, None, Some(&since)).await?;
    counts.pages += 1;
    if !tail.records.is_empty() {
        counts.records += tail.records.len();
        let (mapped, unknown) = apply_page(pool, &tail.records, now_ms, None).await?;
        counts.mapped += mapped;
        counts.unknown_project += unknown;
    }
    Ok(counts)
}

async fn fetch_page(
    noite: &NoitePlatform,
    cursor: Option<&str>,
    since: Option<&str>,
) -> anyhow::Result<UsagePage> {
    let mut url = format!("{}/v2/usage?limit={}", noite.api_base(), DEFAULT_LIMIT);
    if let Some(cursor) = cursor {
        url.push_str("&cursor=");
        url.push_str(&encode(cursor));
    }
    if let Some(since) = since {
        url.push_str("&since=");
        url.push_str(&encode(since));
    }
    let res = noite
        .http()
        .get(&url)
        .bearer_auth(&noite.service_bearer)
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("usage feed request failed: {}", trim_transport(&err)))?;
    let res = check_ok(res)
        .await
        .map_err(|err| anyhow::anyhow!("usage feed refused: {err:#}"))?;
    res.json()
        .await
        .map_err(|err| anyhow::anyhow!("usage feed body: {}", trim_transport(&err)))
}

/// Apply one complete page and (when `advance` is `Some`, including `None`
/// meaning "keep no cursor") advance it in the same transaction.
async fn apply_page(
    pool: &SqlitePool,
    records: &[UsageRecord],
    now_ms: i64,
    advance: Option<Option<String>>,
) -> anyhow::Result<(usize, usize)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, noite_project_id FROM app \
         WHERE platform = 'noite' AND noite_project_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mapping: HashMap<&str, &str> = rows
        .iter()
        .map(|(id, project)| (project.as_str(), id.as_str()))
        .collect();
    let mut mapped = 0usize;
    let mut unknown = 0usize;
    let mut tx = pool.begin().await?;
    for record in records {
        let Some(app_id) = mapping.get(record.project.as_str()) else {
            unknown += 1;
            continue;
        };
        let value = record.value.max(0);
        sqlx::query(
            "INSERT INTO app_usage_window \
               (app_id, project_id, kind, window, value, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(app_id, kind, window) DO UPDATE SET \
               value = CASE WHEN excluded.kind IN ('requests','build_ms','cpu_ms','log_bytes') \
                            THEN MAX(app_usage_window.value, excluded.value) \
                            ELSE excluded.value END, \
               project_id = excluded.project_id, \
               updated_at = excluded.updated_at",
        )
        .bind(app_id)
        .bind(&record.project)
        .bind(&record.kind)
        .bind(&record.window)
        .bind(value)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        mapped += 1;
    }
    if let Some(cursor) = advance {
        sqlx::query(
            "INSERT INTO noite_usage_cursor (id, cursor, updated_at) VALUES ('noite', ?1, ?2) \
             ON CONFLICT(id) DO UPDATE SET cursor = excluded.cursor, updated_at = excluded.updated_at",
        )
        .bind(cursor)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
    }
    let cutoff = iso(now_ms.saturating_sub(RETAIN_DAYS * 86_400_000));
    sqlx::query("DELETE FROM app_usage_window WHERE window < ?1")
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((mapped, unknown))
}

/// The latest gauge for one app and kind. `None` is genuinely unknown (no
/// complete sample has landed), never zero.
pub async fn latest_gauge(
    pool: &SqlitePool,
    app_id: &str,
    kind: &str,
) -> anyhow::Result<Option<u64>> {
    let value: Option<i64> = sqlx::query_scalar(
        "SELECT value FROM app_usage_window \
         WHERE app_id = ?1 AND kind = ?2 ORDER BY window DESC LIMIT 1",
    )
    .bind(app_id)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(value.map(|v| v.max(0) as u64))
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("usage.sqlite"))
            .await
            .unwrap();
        (dir, pool)
    }

    async fn seed_hosted(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO user (id, email, plan, lastActiveAt, createdAt, updatedAt) \
             VALUES ('u1','u1@example.com','free',0,0,0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, \
             created_at, platform, noite_project_id) \
             VALUES ('a1','app','u1',1,10001,10002,0,0,'noite','hosted-a1')",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    fn record(kind: &str, window: &str, value: i64) -> UsageRecord {
        UsageRecord {
            project: "hosted-a1".to_string(),
            kind: kind.to_string(),
            window: window.to_string(),
            value,
        }
    }

    #[tokio::test]
    async fn counters_never_regress_and_gauges_take_the_latest() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let first = vec![
            record("requests", "2026-12-10T01:00:00Z", 10),
            record("r2_bytes", "2026-12-10T01:00:00Z", 900),
        ];
        apply_page(&pool, &first, 1, None).await.unwrap();
        let replay = vec![
            record("requests", "2026-12-10T01:00:00Z", 10),
            record("r2_bytes", "2026-12-10T01:00:00Z", 700),
        ];
        apply_page(&pool, &replay, 2, None).await.unwrap();
        assert_eq!(
            latest_gauge(&pool, "a1", "requests").await.unwrap(),
            Some(10)
        );
        assert_eq!(
            latest_gauge(&pool, "a1", "r2_bytes").await.unwrap(),
            Some(700)
        );
        // A late lower counter never replaces the larger observation.
        let lower = vec![record("requests", "2026-12-10T01:00:00Z", 3)];
        apply_page(&pool, &lower, 3, None).await.unwrap();
        assert_eq!(
            latest_gauge(&pool, "a1", "requests").await.unwrap(),
            Some(10)
        );
    }

    #[tokio::test]
    async fn duplicate_page_and_restart_do_not_charge_twice() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let page = vec![record("build_ms", "2026-12-10T01:00:00Z", 500)];
        apply_page(&pool, &page, 1, None).await.unwrap();
        apply_page(&pool, &page, 2, None).await.unwrap();
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(value),0) FROM app_usage_window WHERE kind = 'build_ms'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(total, 500, "the window row is the charge, not an increment");
    }

    #[tokio::test]
    async fn unknown_projects_are_skipped_without_failing_the_page() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        let page = vec![
            record("requests", "2026-12-10T01:00:00Z", 1),
            UsageRecord {
                project: "foreign".to_string(),
                kind: "requests".to_string(),
                window: "2026-12-10T01:00:00Z".to_string(),
                value: 99,
            },
        ];
        let (mapped, unknown) = apply_page(&pool, &page, 1, None).await.unwrap();
        assert_eq!((mapped, unknown), (1, 1));
    }

    #[tokio::test]
    async fn cursor_advances_only_with_the_page() {
        let (_dir, pool) = pool().await;
        seed_hosted(&pool).await;
        apply_page(
            &pool,
            &[record("requests", "2026-12-10T01:00:00Z", 1)],
            1,
            Some(Some("next".to_string())),
        )
        .await
        .unwrap();
        let cursor: Option<String> =
            sqlx::query_scalar("SELECT cursor FROM noite_usage_cursor WHERE id = 'noite'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(cursor.as_deref(), Some("next"));
    }
}
