use maud::{html, Markup};

use super::cimd::ClientDoc;
use super::shell::{self, layout, Step};

/// The consent page's CSP: `form-action` also admits the origin the Allow /
/// Deny redirect goes to (`https://www.perplexity.ai`, `http://127.0.0.1:5555`)
/// or, for an app's own URI scheme, that scheme (`cursor:`). The redirect URI
/// was already matched against the client's registered list, so this only
/// ever names the client's own target. Anything unparsable adds nothing.
pub fn consent_csp(redirect_uri: &str) -> String {
    let target = url::Url::parse(redirect_uri)
        .ok()
        .and_then(|uri| match uri.scheme() {
            "https" | "http" => {
                let origin = uri.origin().ascii_serialization();
                (origin != "null").then_some(origin)
            }
            scheme => Some(format!("{scheme}:")),
        });
    match target {
        Some(target) => shell::CSP.replace(
            "form-action 'self'",
            &format!("form-action 'self' {target}"),
        ),
        None => shell::CSP.clone(),
    }
}

const ACTION: &str = "/oauth/authorize";

fn hidden(request_id: &str, csrf: &str, step: &str) -> Markup {
    html! {
        input type="hidden" name="request_id" value=(request_id);
        input type="hidden" name="csrf" value=(csrf);
        input type="hidden" name="step" value=(step);
    }
}

/// The email-first sign-in step, followed by the review-account password form
/// (operator-listed emails only).
pub fn email_page(
    client: &ClientDoc,
    request_id: &str,
    csrf: &str,
    error: Option<&str>,
    password_error: Option<&str>,
) -> Markup {
    let step = Step {
        action: ACTION,
        hidden: &|step| hidden(request_id, csrf, step),
    };
    layout(
        "Sign in",
        html! {
            p.quiet { "To connect " strong { (client.name) } " (" (client.host) ") to your Outer account." }
            (shell::email_step(&step, error, password_error))
        },
    )
}

pub fn code_page(email: &str, request_id: &str, csrf: &str, error: Option<&str>) -> Markup {
    let step = Step {
        action: ACTION,
        hidden: &|step| hidden(request_id, csrf, step),
    };
    layout("Check your email", shell::code_step(&step, email, error))
}

pub fn terms_page(version: &str, request_id: &str, csrf: &str, error: Option<&str>) -> Markup {
    let step = Step {
        action: ACTION,
        hidden: &|step| hidden(request_id, csrf, step),
    };
    layout("Terms", shell::terms_step(&step, version, error))
}

/// What the consent page allows: acting as the user on Outer (Studio's
/// first-party sign-in never shows this page; it goes straight to the
/// callback with no consent step).
pub fn consent_page(client: &ClientDoc, scope: &str, request_id: &str, csrf: &str) -> Markup {
    let offline = scope.split(' ').any(|part| part == "offline_access");
    layout(
        &format!("Allow {} to act as you?", client.name),
        html! {
            p.quiet { strong { (client.name) } " (" (client.host) ") asks to use your Outer account. It could:" }
            ul {
                li { "Read your apps' code, database rows, logs and live pages." }
                li { "Create, change and deploy apps, and delete apps or your whole account." }
                li { "Set app secrets, API keys, sharing, visitor access and custom domains." }
                li { "See and revoke your other connections to Outer." }
                li { "Email people you name, such as collaborator invites." }
                @if offline {
                    li { "Stay signed in after this browser session." }
                }
            }
            p.quiet { "It cannot change your plan or pay for anything; billing stays in the console." }
            @if !client.verified {
                p.quiet role="note" {
                    "This app registered itself with Outer, so its name comes from the app. After you allow it, you return to " (client.host) "."
                }
            }
            @if client.loopback_only {
                p.quiet role="note" { "This app runs on your own computer (a local address)." }
            }
            form.pair method="post" action=(ACTION) {
                (hidden(request_id, csrf, "decision"))
                button type="submit" name="allow" value="yes" { "Allow" }
                button.plain type="submit" name="allow" value="no" { "Deny" }
            }
        },
    )
}

/// After Allow/Deny: hand the browser back to the client with a page that
/// navigates by itself (`<meta refresh>`) instead of a 302 answer to the form
/// POST. Browsers apply CSP `form-action` to every hop of a form
/// submission's redirect chain, and some clients bounce through more than one
/// origin before landing (Gemini: oauth-redirect.googleusercontent.com, then
/// Google's own pages), so a 302 gets the user stuck on the consent page. A
/// refresh is a fresh navigation that `form-action` doesn't govern. The link
/// is the fallback when refresh is disabled.
pub fn return_page(url: &str, host: &str) -> Markup {
    shell::leaving_layout(
        "One moment",
        url,
        html! {
            p.quiet { "Returning to " strong { (host) } "…" }
            a.button.plain href=(url) { "Continue to " (host) }
        },
    )
}

pub fn error_page(title: &str, message: &str) -> Markup {
    layout(
        title,
        html! {
            (shell::error("error", Some(message)))
            a.button.plain href="/" { "Back to Outer" }
        },
    )
}

/// Studio's closed door: the account is signed in to Outer (the response
/// still sets the session cookie) but may not use Studio yet. It links the
/// console, so the page is no dead end.
pub fn studio_closed_page() -> Markup {
    layout(
        "Studio is not open yet",
        html! {
            p.quiet role="alert" { "Studio is not open for this account yet." }
            div.links {
                a.button href="/console" { "Continue to the console" }
                a.button.plain href="/" { "Back to Outer" }
            }
        },
    )
}

/// The retry-aware form of [`friendly_error`]: a lockout
/// (`too_many_attempts` carrying a backoff) names its wait in the same
/// `user_message` style as the auth module (`Too many attempts. Try again
/// in {s}s.`) instead of telling the user to ask for a new code, which
/// would not arrive.
pub fn friendly_error_with_retry(code: &str, retry_after_s: Option<u64>) -> String {
    match (code, retry_after_s) {
        ("too_many_attempts", Some(retry_after_s)) => {
            format!("Too many attempts. Try again in {retry_after_s}s.")
        }
        _ => friendly_error(code).to_string(),
    }
}

/// Human-readable OAuth failures become closed-signup and rate-limit text on
/// the email page; anything else becomes a 400 error page.
pub fn friendly_error(code: &str) -> &str {
    match code {
        "closed_beta" => "Sign-ups are paused right now. Try again later.",
        "rate_limited" => "Too many attempts. Try again shortly.",
        "invalid_email" => "That doesn't look like an email address.",
        "disposable_email" => "That looks like a throwaway email address. Sign up with a permanent address instead.",
        "email_retry" => "Outer couldn't send the code. Try again shortly.",
        "email_budget" => "Outer couldn't send the code: this month's email budget is spent. Try again next month.",
        "password_required" => "This account signs in with a password.",
        "invalid_credentials" => "Wrong email or password.",
        "invalid_code" => "That code doesn't match. Check the latest email from Outer.",
        "too_many_attempts" => "Too many wrong codes. Ask for a new one.",
        "code_expired" => "That code expired. Ask for a new one.",
        _ => "Something went wrong signing in. Start over from the app.",
    }
}

pub fn render(page: Markup) -> String {
    page.into_string()
}

#[cfg(test)]
mod csp_tests {
    use super::super::cimd::ClientDoc;
    use super::{
        code_page, consent_csp, consent_page, email_page, error_page, render, return_page,
        terms_page,
    };

    #[test]
    fn consent_form_may_redirect_to_the_client_only() {
        let csp = consent_csp("https://www.perplexity.ai/rest/connections/oauth_callback");
        assert!(
            csp.contains("form-action 'self' https://www.perplexity.ai;"),
            "{csp}"
        );
        let csp = consent_csp("http://127.0.0.1:5555/callback");
        assert!(
            csp.contains("form-action 'self' http://127.0.0.1:5555;"),
            "{csp}"
        );
        let csp = consent_csp("cursor://anysphere.cursor-retrieval/oauth/callback");
        assert!(csp.contains("form-action 'self' cursor:;"), "{csp}");
        let csp = consent_csp("not a url");
        assert!(csp.contains("form-action 'self';"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    }

    #[test]
    fn every_oauth_page_carries_noindex() {
        let client = ClientDoc {
            client_id: "https://client.example".to_string(),
            name: "Example".to_string(),
            host: "client.example".to_string(),
            redirect_uris: vec!["https://client.example/callback".to_string()],
            verified: true,
            loopback_only: false,
        };
        let pages = [
            render(email_page(&client, "req", "csrf", None, None)),
            render(code_page("user@example.com", "req", "csrf", None)),
            render(terms_page("3", "req", "csrf", None)),
            render(consent_page(&client, "read", "req", "csrf")),
            render(return_page(
                "https://client.example/callback?code=x",
                "client.example",
            )),
            render(error_page("Gone", "nope")),
        ];
        assert_eq!(pages.len(), 6);
        for html in pages {
            assert!(
                html.contains(r#"name="robots" content="noindex, nofollow""#),
                "oauth page lacks robots noindex: {html}"
            );
        }
    }
}
