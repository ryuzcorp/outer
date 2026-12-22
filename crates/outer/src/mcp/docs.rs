//! The `docs` topics: Markdown embedded from `apps/website/docs/agents/**/*.md`.
//!
//! The agent pages carry Blume frontmatter (`title`/`description`) for the
//! website; the MCP tool serves them as plain Markdown with that block
//! stripped, so agents see exactly what the page says. Topics serve agent
//! pages only — never human Guide pages.

/// Topic name → Markdown, in `tools/list` order.
pub const TOPICS: &[(&str, &str)] = &[
    (
        "quickstart",
        include_str!("../../../../apps/website/docs/agents/start-here/quickstart.md"),
    ),
    (
        "templates",
        include_str!("../../../../apps/website/docs/agents/start-here/templates.md"),
    ),
    (
        "ilha",
        include_str!("../../../../apps/website/docs/agents/frontend/ilha.md"),
    ),
    (
        "void",
        include_str!("../../../../apps/website/docs/agents/frontend/void.md"),
    ),
    (
        "website",
        include_str!("../../../../apps/website/docs/agents/frontend/website.md"),
    ),
    (
        "cello",
        include_str!("../../../../apps/website/docs/agents/platform/cello.md"),
    ),
    (
        "d1",
        include_str!("../../../../apps/website/docs/agents/backend/database.md"),
    ),
    (
        "storage",
        include_str!("../../../../apps/website/docs/agents/backend/files.md"),
    ),
    (
        "backups",
        include_str!("../../../../apps/website/docs/agents/backend/backups.md"),
    ),
    (
        "limits",
        include_str!("../../../../apps/website/docs/agents/platform/limits.md"),
    ),
    (
        "moderation",
        include_str!("../../../../apps/website/docs/agents/security/moderation.md"),
    ),
    (
        "deploy",
        include_str!("../../../../apps/website/docs/agents/deploy/pipeline.md"),
    ),
    (
        "custom-domains",
        include_str!("../../../../apps/website/docs/agents/deploy/custom-domains.md"),
    ),
    (
        "export",
        include_str!("../../../../apps/website/docs/agents/deploy/export.md"),
    ),
    (
        "auth",
        include_str!("../../../../apps/website/docs/agents/backend/auth.md"),
    ),
    (
        "cron",
        include_str!("../../../../apps/website/docs/agents/backend/cron.md"),
    ),
    (
        "queues",
        include_str!("../../../../apps/website/docs/agents/backend/queues.md"),
    ),
    (
        "websockets",
        include_str!("../../../../apps/website/docs/agents/backend/websockets.md"),
    ),
    (
        "sse",
        include_str!("../../../../apps/website/docs/agents/backend/sse.md"),
    ),
    (
        "kv",
        include_str!("../../../../apps/website/docs/agents/backend/kv.md"),
    ),
    (
        "email",
        include_str!("../../../../apps/website/docs/agents/backend/email.md"),
    ),
    (
        "sandboxes",
        include_str!("../../../../apps/website/docs/agents/backend/sandboxes.md"),
    ),
    (
        "look",
        include_str!("../../../../apps/website/docs/agents/testing/look.md"),
    ),
    (
        "previews",
        include_str!("../../../../apps/website/docs/agents/testing/previews.md"),
    ),
];

/// Strip one leading `---` YAML frontmatter block, if present. Anything else
/// (including a body that starts with `---`) passes through untouched.
pub fn strip_frontmatter(md: &'static str) -> &'static str {
    let Some(body) = md
        .strip_prefix("---\n")
        .or_else(|| md.strip_prefix("---\r\n"))
    else {
        return md;
    };
    let (crlf, nl) = ("\r\n---\r\n", "\n---\n");
    if let Some(end) = body.find(nl) {
        return body[end + nl.len()..].trim_start_matches('\n');
    }
    if let Some(end) = body.find(crlf) {
        return body[end + crlf.len()..].trim_start_matches('\n');
    }
    md
}

/// The Markdown for `topic`, frontmatter stripped, or `None` when it names
/// no guide.
pub fn get(topic: &str) -> Option<&'static str> {
    TOPICS
        .iter()
        .find(|(name, _)| *name == topic)
        .map(|(_, md)| strip_frontmatter(md))
}

/// Every topic name, for the `docs` description and error messages.
pub fn topic_list() -> Vec<&'static str> {
    TOPICS.iter().map(|(name, _)| *name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_topic_is_nonempty() {
        assert_eq!(TOPICS.len(), 24);
        for (name, md) in TOPICS {
            let stripped = strip_frontmatter(md);
            assert!(stripped.trim().len() > 200, "{name} is suspiciously short");
            assert!(
                !stripped.starts_with("---\n"),
                "{name} still carries frontmatter"
            );
        }
    }

    #[test]
    fn frontmatter_strips_once() {
        let md: &'static str = "---\ntitle: T\ndescription: D\n---\n\n# T\n\nBody.\n";
        assert_eq!(strip_frontmatter(md), "# T\n\nBody.\n");
    }

    #[test]
    fn no_frontmatter_passes_through() {
        let md: &'static str = "# T\n\n---\n\nBody.\n";
        assert_eq!(strip_frontmatter(md), md);
    }

    #[test]
    fn unterminated_frontmatter_passes_through() {
        let md: &'static str = "---\ntitle: T\n";
        assert_eq!(strip_frontmatter(md), md);
    }
}
