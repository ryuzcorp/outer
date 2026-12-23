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

/// Every topic name, for the `docs` description and error messages: the
/// embedded agent guides plus the two `reference/` scopes the `docs` tool
/// serves from the vendored VICE bundle.
pub fn topic_list() -> Vec<&'static str> {
    TOPICS
        .iter()
        .map(|(name, _)| *name)
        .chain(crate::examples::REFERENCE_SCOPES.iter().copied())
        .collect()
}

/// The `studio` topic's Markdown, served only to `studio_exec`-allowed
/// callers (see `super::tools::studio::studio_visible`). It lives beside
/// the code, not on the website: no public page may mention a tool nobody
/// else can use yet. It stays out of `TOPICS` on purpose: the overview
/// and the unknown-topic refusal list exactly `topic_list()`, so ordinary
/// callers never see the name.
pub const STUDIO_MARKDOWN: &str = include_str!("studio.md");

/// Split a `docs` topic into a `reference/` scope and optional entry: bare
/// `coatx`/`ui-sdk` is the scope index, `coatx/<name>` one component page.
/// Anything else is not a reference topic.
pub fn reference_parts(topic: &str) -> Option<(&str, Option<&str>)> {
    match topic.split_once('/') {
        None if crate::examples::REFERENCE_SCOPES.contains(&topic) => Some((topic, None)),
        Some((scope, name))
            if crate::examples::REFERENCE_SCOPES.contains(&scope) && !name.is_empty() =>
        {
            Some((scope, Some(name)))
        }
        _ => None,
    }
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

    /// The app-creation guides name the stack in the served text itself:
    /// the templates topic (the `create_app` companion) must name ilha,
    /// @ilha/ui-sdk and coatx as mandatory, so the mandate survives
    /// frontmatter stripping and reaches the agent verbatim.
    #[test]
    fn creation_topics_mandate_the_stack() {
        for topic in ["templates", "quickstart"] {
            let md = get(topic).unwrap_or_else(|| panic!("missing docs topic {topic}"));
            let stripped = strip_frontmatter(md);
            for required in ["ilha", "@ilha/ui-sdk", "coatx", "mandatory"] {
                assert!(
                    stripped.contains(required),
                    "docs topic {topic} lacks {required:?}"
                );
            }
        }
    }

    #[test]
    fn topic_list_names_the_reference_scopes() {
        let topics = topic_list();
        assert_eq!(topics.len(), TOPICS.len() + 2);
        assert!(topics.contains(&"coatx"));
        assert!(topics.contains(&"ui-sdk"));
    }

    #[test]
    fn reference_parts_splits_scope_and_entry() {
        assert_eq!(reference_parts("coatx"), Some(("coatx", None)));
        assert_eq!(reference_parts("ui-sdk"), Some(("ui-sdk", None)));
        assert_eq!(
            reference_parts("coatx/button"),
            Some(("coatx", Some("button")))
        );
        assert_eq!(
            reference_parts("ui-sdk/dialog"),
            Some(("ui-sdk", Some("dialog")))
        );
        assert_eq!(reference_parts("ilha"), None);
        assert_eq!(reference_parts("coatx/"), None);
        assert_eq!(reference_parts("coatx/a/b"), Some(("coatx", Some("a/b"))));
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
