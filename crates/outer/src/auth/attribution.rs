//! First-touch signup attribution: where a new account came from.
//!
//! No cookies, no `localStorage`, no fingerprinting: the site script only
//! decorates links, and the server only reads query params. The six values
//! ride the sign-in flow's own state (hidden form fields on the console
//! sign-in, the `oauth_request` row on the OAuth authorize flow) up to the
//! moment the `user` row is first created, and are never updated after.
//!
//! Storage (`user.signupSource` … `user.signupVia`, all nullable):
//!
//! - `source`: `utm_source`, else the human-set `ref` tag, else the
//!   referring host, else null.
//! - `medium`: `utm_medium`. `campaign`: `utm_campaign`.
//! - `referrer`: the referring host (`src_ref`). `lang`: `en`/`pl`/`es`.
//! - `via`: the OAuth client's name, only when the account is created
//!   inside an `/oauth/authorize` flow; never taken from query params.
//!
//! Sanitizing is strict on the way in: tags keep `[A-Za-z0-9._~-]`
//! (anything else drops the value, not the sign-in), hosts must parse as a
//! dotted hostname, `via` is trimmed server-side text. Length caps at 64:
//! tags truncate, hosts and langs drop when longer (a cut host would be a
//! wrong host).

use std::collections::HashMap;

pub const PARAM_SOURCE: &str = "utm_source";
pub const PARAM_MEDIUM: &str = "utm_medium";
pub const PARAM_CAMPAIGN: &str = "utm_campaign";
pub const PARAM_REF: &str = "ref";
pub const PARAM_REFERRER: &str = "src_ref";
pub const PARAM_LANG: &str = "src_lang";

/// Longest value ever stored. Tags truncate here; hosts and langs drop past
/// it (see [`sanitize_host`]). Single source: [`outer_guards::MAX_LEN`].
pub use outer_guards::{sanitize_host, sanitize_lang, sanitize_tag, sanitize_via, MAX_LEN};

/// Where a new account came from. `None` means unknown, never empty string:
/// every constructor normalizes empties away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignupAttribution {
    pub source: Option<String>,
    pub medium: Option<String>,
    pub campaign: Option<String>,
    pub referrer: Option<String>,
    pub lang: Option<String>,
    pub via: Option<String>,
}

impl SignupAttribution {
    /// True when every field is unknown: nothing worth carrying or storing.
    pub fn is_empty(&self) -> bool {
        self.source.is_none()
            && self.medium.is_none()
            && self.campaign.is_none()
            && self.referrer.is_none()
            && self.lang.is_none()
            && self.via.is_none()
    }

    /// Build from sign-in query/form params (`utm_source`, `utm_medium`,
    /// `utm_campaign`, `ref`, `src_ref`, `src_lang`). `None` when nothing
    /// usable arrived. `via` is never read here: only the server names the
    /// OAuth client at account creation.
    pub fn from_query(query: &HashMap<String, String>) -> Option<Self> {
        let get = |key: &str| query.get(key).map(String::as_str).unwrap_or("");
        let referrer = sanitize_host(get(PARAM_REFERRER));
        let attr = SignupAttribution {
            source: sanitize_tag(get(PARAM_SOURCE))
                .or_else(|| sanitize_tag(get(PARAM_REF)))
                .or(referrer.clone()),
            medium: sanitize_tag(get(PARAM_MEDIUM)),
            campaign: sanitize_tag(get(PARAM_CAMPAIGN)),
            referrer,
            lang: sanitize_lang(get(PARAM_LANG)),
            via: None,
        };
        (!attr.is_empty()).then_some(attr)
    }

    /// Name the OAuth client that brought this account (`Some` only when the
    /// account is created inside that client's authorize flow).
    pub fn with_via(mut self, client_name: &str) -> Self {
        self.via = sanitize_via(client_name);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn tags_trim_truncate_and_drop_bad_charset() {
        assert_eq!(
            sanitize_tag("  x-launch_2.0~a "),
            Some("x-launch_2.0~a".to_string())
        );
        assert_eq!(sanitize_tag(""), None);
        assert_eq!(sanitize_tag("   "), None);
        // Quotes, slashes and spaces are never stored; the sign-in proceeds.
        assert_eq!(sanitize_tag("x\"><script"), None);
        assert_eq!(sanitize_tag("a/b"), None);
        assert_eq!(sanitize_tag("two words"), None);
        // Capped at 64 chars, on a char boundary.
        let long = "a".repeat(200);
        assert_eq!(sanitize_tag(&long).unwrap().len(), MAX_LEN);
        // The charset gate sees the whole value: a bad char past the cap
        // still drops the tag instead of truncating into a clean one.
        assert_eq!(sanitize_tag(&("a".repeat(64) + "<script>")), None);
    }

    #[test]
    fn hosts_lowercase_and_must_parse() {
        assert_eq!(
            sanitize_host("  News.Example.COM. "),
            Some("news.example.com".to_string())
        );
        assert_eq!(sanitize_host(""), None);
        assert_eq!(sanitize_host("localhost"), None);
        assert_eq!(sanitize_host("example com"), None);
        assert_eq!(sanitize_host("example.com:8080/x"), None);
        assert_eq!(sanitize_host("-bad.example.com"), None);
        assert_eq!(sanitize_host(&("a".repeat(70) + ".com")), None);
        // IPv4 and numeric TLDs are not referring sites.
        assert_eq!(sanitize_host("127.0.0.1"), None);
        assert_eq!(sanitize_host("203.0.113.9"), None);
        assert_eq!(sanitize_host("example.123"), None);
        assert_eq!(
            sanitize_host("3com.example.com"),
            Some("3com.example.com".to_string())
        );
    }

    #[test]
    fn langs_keep_only_site_locales() {
        assert_eq!(sanitize_lang("en"), Some("en".to_string()));
        assert_eq!(sanitize_lang(" PL "), Some("pl".to_string()));
        assert_eq!(sanitize_lang("ES"), Some("es".to_string()));
        assert_eq!(sanitize_lang("de"), None);
        assert_eq!(sanitize_lang(""), None);
    }

    #[test]
    fn via_keeps_server_text_trims_and_caps() {
        assert_eq!(sanitize_via("Claude"), Some("Claude".to_string()));
        assert_eq!(sanitize_via("  Flow App  "), Some("Flow App".to_string()));
        assert_eq!(sanitize_via(""), None);
        assert_eq!(sanitize_via(&"n".repeat(200)).unwrap().len(), MAX_LEN);
        // Markup-significant characters never survive; whitespace collapses.
        assert_eq!(sanitize_via("a<b"), Some("ab".to_string()));
        assert_eq!(
            sanitize_via("\"quoted\" & 'apos'"),
            Some("quoted apos".to_string())
        );
        assert_eq!(sanitize_via("a  b\tc"), Some("a b c".to_string()));
        assert_eq!(sanitize_via("a\u{0}b"), Some("ab".to_string()));
        // A cut landing on a collapsed space trims the tail again.
        assert_eq!(sanitize_via(&("a".repeat(63) + " b")), Some("a".repeat(63)));
        assert_eq!(sanitize_via("<>"), None);
        assert_eq!(sanitize_via("   "), None);
    }

    #[test]
    fn from_query_maps_source_medium_campaign_referrer_lang() {
        let attr = SignupAttribution::from_query(&query(&[
            ("utm_source", "x"),
            ("utm_campaign", "launch"),
            ("src_lang", "en"),
        ]))
        .unwrap();
        assert_eq!(attr.source.as_deref(), Some("x"));
        assert_eq!(attr.medium, None);
        assert_eq!(attr.campaign.as_deref(), Some("launch"));
        assert_eq!(attr.referrer, None);
        assert_eq!(attr.lang.as_deref(), Some("en"));
        assert_eq!(attr.via, None);
    }

    #[test]
    fn from_query_falls_back_to_ref_then_host_for_source() {
        let by_ref = SignupAttribution::from_query(&query(&[("ref", "newsletter")])).unwrap();
        assert_eq!(by_ref.source.as_deref(), Some("newsletter"));

        let by_host =
            SignupAttribution::from_query(&query(&[("src_ref", "news.example.com")])).unwrap();
        assert_eq!(by_host.source.as_deref(), Some("news.example.com"));
        assert_eq!(by_host.referrer.as_deref(), Some("news.example.com"));

        let utm_wins = SignupAttribution::from_query(&query(&[
            ("utm_source", "x"),
            ("ref", "newsletter"),
            ("src_ref", "news.example.com"),
        ]))
        .unwrap();
        assert_eq!(utm_wins.source.as_deref(), Some("x"));

        assert_eq!(SignupAttribution::from_query(&query(&[])), None);
        assert_eq!(
            SignupAttribution::from_query(&query(&[("utm_source", "a/b")])),
            None
        );
    }

    #[test]
    fn from_query_never_takes_via_from_params() {
        let attr = SignupAttribution::from_query(&query(&[
            ("utm_source", "x"),
            ("via", "Evil"),
            ("signupVia", "Evil"),
        ]))
        .unwrap();
        assert_eq!(attr.via, None);
        assert_eq!(attr.with_via("Claude").via.as_deref(), Some("Claude"));
    }
}
