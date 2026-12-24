//! The one look of the pages Outer itself renders for an account holder:
//! sign-in, consent, API keys and email settings. Plain HTML without
//! scripts, in the console's colours, light or dark with the system.
//!
//! The style sheet is a single inline block, and the policy names it by its
//! hash, so nothing else on these pages can bring styles of its own.

use std::sync::LazyLock;

use maud::{html, Markup, PreEscaped};

const STYLE: &str = include_str!("shell.css");
const LOGO: &str = include_str!("logo.svg");

/// The policy of every page rendered by [`layout`].
pub static CSP: LazyLock<String> = LazyLock::new(|| {
    use base64::Engine as _;
    use sha2::{Digest as _, Sha256};
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(STYLE));
    format!(
        "default-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; \
         style-src 'sha256-{hash}'"
    )
});

/// One page: the logo, `title` as its heading, and `body` in a card.
pub fn layout(title: &str, body: Markup) -> Markup {
    page(title, None, body)
}

/// [`layout`] for a page that leaves for `url` by itself.
pub fn leaving_layout(title: &str, url: &str, body: Markup) -> Markup {
    page(title, Some(url), body)
}

fn page(title: &str, refresh: Option<&str>, body: Markup) -> Markup {
    html! {
        (maud::DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="robots" content="noindex, nofollow";
                @if let Some(url) = refresh {
                    meta http-equiv="refresh" content=(format!("0;url={url}"));
                }
                title { (title) " · Outer" }
                style { (PreEscaped(STYLE)) }
            }
            body {
                main {
                    a.brand href="/" { (PreEscaped(LOGO)) "Outer" }
                    h1 { (title) }
                    (body)
                }
            }
        }
    }
}

/// A refusal, read out by screen readers as the page opens.
pub fn error(id: &str, message: Option<&str>) -> Markup {
    html! {
        @if let Some(message) = message {
            p.error role="alert" id=(id) { (message) }
        }
    }
}

/// Where a sign-in step posts, and the hidden fields it carries.
pub struct Step<'a> {
    pub action: &'a str,
    /// The hidden fields for the named step (`email`, `code`, ...).
    pub hidden: &'a dyn Fn(&str) -> Markup,
}

/// Ask for the email address; review accounts can open the password form.
pub fn email_step(step: &Step<'_>, message: Option<&str>, password_error: Option<&str>) -> Markup {
    let described = message.map(|_| "email-error");
    let password_described = password_error.map(|_| "password-error");
    html! {
        (error("email-error", message))
        form method="post" action=(step.action) {
            ((step.hidden)("email"))
            label for="email" {
                "Email"
                input type="email" name="email" id="email" required autocomplete="email"
                    autofocus[password_error.is_none()]
                    aria-invalid=[described.map(|_| "true")] aria-describedby=[described];
            }
            button type="submit" { "Send code" }
        }
        details open[password_error.is_some()] {
            summary { "Review account? Sign in with a password" }
            (error("password-error", password_error))
            form method="post" action=(step.action) {
                ((step.hidden)("password"))
                label for="password-email" {
                    "Email"
                    input type="email" name="email" id="password-email" required
                        autocomplete="username" autofocus[password_error.is_some()]
                        aria-describedby=[password_described];
                }
                label for="password" {
                    "Password"
                    input type="password" name="password" id="password" required
                        autocomplete="current-password"
                        aria-invalid=[password_described.map(|_| "true")]
                        aria-describedby=[password_described];
                }
                button.plain type="submit" { "Sign in" }
            }
        }
    }
}

/// Ask for the code that was just emailed.
pub fn code_step(step: &Step<'_>, email: &str, message: Option<&str>) -> Markup {
    let described = message.map(|_| "code-error");
    html! {
        p.quiet { "Outer sent a 6-digit code to " strong { (email) } ". It expires in 10 minutes." }
        (error("code-error", message))
        form.code method="post" action=(step.action) {
            ((step.hidden)("code"))
            input type="hidden" name="email" value=(email);
            label for="code" {
                "Code"
                input type="text" name="code" id="code" required inputmode="numeric"
                    autocomplete="one-time-code" minlength="6" maxlength="6" autofocus
                    aria-invalid=[described.map(|_| "true")] aria-describedby=[described];
            }
            button type="submit" { "Continue" }
        }
    }
}

/// Ask for consent to the current terms, once per version.
pub fn terms_step(step: &Step<'_>, version: &str, message: Option<&str>) -> Markup {
    let described = message.map(|_| "terms-error");
    html! {
        p.quiet { "Accept the Terms (version " (version) ") and the Privacy Policy to continue." }
        (error("terms-error", message))
        form method="post" action=(step.action) {
            ((step.hidden)("terms"))
            label.check {
                input type="checkbox" name="accept" value="yes" required
                    aria-describedby=[described];
                span {
                    "I accept the "
                    a href="/terms" target="_blank" rel="noopener" { "Terms" }
                    " and "
                    a href="/privacy" target="_blank" rel="noopener" { "Privacy Policy" }
                }
            }
            button type="submit" { "Accept and continue" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The policy admits exactly the block on the page, and the page needs
    /// nothing else: a `style` attribute would be dropped by the browser.
    #[test]
    fn the_policy_covers_everything_on_the_page() {
        use base64::Engine as _;
        use sha2::{Digest as _, Sha256};
        let page = layout("Title", html! { p { "Body" } }).into_string();
        let block = page
            .split_once("<style>")
            .and_then(|(_, rest)| rest.split_once("</style>"))
            .expect("one style block")
            .0;
        let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(block));
        assert!(CSP.contains(&format!("style-src 'sha256-{hash}'")));
        assert!(!page.contains("style=\""), "{page}");
        assert!(!page.contains("<script"), "{page}");
    }
}
