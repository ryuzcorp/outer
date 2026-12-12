//! Secret name validation and the platform key material tests and
//! notify tokens derive from. Stored per-app secrets live on Noite
//! (hosted settings); the native sealed store was removed with the
//! native backend.

use hkdf::Hkdf;
use sha2::Sha256;

/// HKDF `info`: the distinct label separating the app-secret key from any
/// other key derived from `OUTER_SECRET`.
pub const KEY_INFO: &[u8] = b"outer app-secret v1";

/// At most this many secrets per app (spec §8.2 names no number; the cap
/// bounds one deploy's `vars` object and the per-deploy decrypt work).
pub const MAX_SECRETS_PER_APP: u64 = 50;
/// Values are API keys and short config strings, not files.
pub const MAX_VALUE_BYTES: usize = 4096;

/// The AES-256-GCM key. `Debug` redacts: the key must never reach a log.
#[derive(Clone)]
pub struct SecretsKey([u8; 32]);

impl SecretsKey {
    /// Derive the app-secret key from `OUTER_SECRET`.
    pub fn derive(outer_secret: &str) -> Self {
        let hk = Hkdf::<Sha256>::new(None, outer_secret.as_bytes());
        let mut key = [0u8; 32];
        hk.expand(KEY_INFO, &mut key)
            .expect("HKDF-SHA256 expands to 32 bytes");
        Self(key)
    }
    /// Raw key bytes for deriving sibling tokens (notify). Same crate
    /// only: the bytes must never reach a log or an API response.
    pub(crate) fn raw(&self) -> &[u8; 32] {
        &self.0
    }

    /// The shared non-production key for unit tests. `#[cfg(test)]` keeps
    /// it out of production binaries: production always derives from config.
    /// Every production path that needs a key takes it as a parameter.
    #[cfg(test)]
    pub fn test_key() -> Self {
        Self::derive("outer-test-secret (never production)")
    }
}

impl std::fmt::Debug for SecretsKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretsKey(<redacted>)")
    }
}

/// `KEY` in `set_secret {app, key, value}`: shell/Worker-env shaped
/// (`^[A-Z_][A-Z0-9_]{0,63}$`), so it interpolates safely into `env.NAME`.
/// Reserved platform names are refused separately ([`check_reserved`]).
pub fn check_name(name: &str) -> Result<(), String> {
    if !name.is_ascii() {
        return Err(format!("secret name {name:?} must be ASCII"));
    }
    if name.is_empty() || name.len() > 64 {
        return Err(format!(
            "secret name must be 1-64 chars, got {}",
            name.len()
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().expect("nonempty checked above");
    let head_ok = first == '_' || first.is_ascii_uppercase();
    // Exactly `^[A-Z_][A-Z0-9_]{0,63}$`: lowercase is refused, so a name
    // can never smuggle shell case-folding surprises into `env.NAME`.
    if !head_ok || !chars.all(|c| c == '_' || c.is_ascii_uppercase() || c.is_ascii_digit()) {
        return Err(format!(
            "secret name {name:?} must match ^[A-Z_][A-Z0-9_]{{0,63}}$"
        ));
    }
    Ok(())
}
/// Refuse platform-reserved names (spec §12.4): `PORT`, `AWS_*`, `OUTER_*`
/// and friends stay the platform's, so an app secret can never shadow or
/// capture platform configuration at runtime.
///
/// All `BUN_*` names are refused for secrets, including
/// `BUN_INSTALL_CACHE_DIR`: the sandbox lets that one through for builds,
/// but secrets never reach builds — they only land in Worker `vars` — so
/// there is no reason to let a secret claim any `BUN_*` name.
/// Reserved prefixes/names the platform owns: app secrets with these names
/// are dropped rather than injected into app env. `CELLD_*` stays reserved
/// next to `CELLO_*`: a carried-over app `CELLD_*` would make cello refuse
/// to start, so it must never reach the child either.
pub fn is_reserved_env_name(name: &str) -> bool {
    name == "PORT"
        || name == "HOST"
        || name.starts_with("AWS_")
        || name.starts_with("S3_")
        || name.starts_with("CELLD_")
        || name.starts_with("CELLO_")
        || name.starts_with("OUTER_")
        || name.starts_with("CLOUDFLARE_")
        || name.starts_with("R2_")
        || name.starts_with("STRIPE_")
        || name.starts_with("RESEND_")
        || name.starts_with("JEV_")
        || name.starts_with("LD_")
        || name == "NODE_OPTIONS"
        || (name.starts_with("BUN_") && name != "BUN_INSTALL_CACHE_DIR")
}

pub fn check_reserved(name: &str) -> Result<(), String> {
    if name.starts_with("BUN_") {
        return Err(format!(
            "secret name {name:?} is reserved for the platform and cannot be used for app secrets"
        ));
    }
    if is_reserved_env_name(name) {
        return Err(format!(
            "secret name {name:?} is reserved for the platform and cannot be used for app secrets"
        ));
    }
    Ok(())
}
/// Refuse the two platform-provided notify vars with a message naming the
/// reason: the platform injects `OUTER_NOTIFY_URL` and `OUTER_NOTIFY_TOKEN`
/// at every deploy, so a stored secret under either name could never take
/// effect — and must never shadow the derived token. Checked before
/// [`check_reserved`] (which would also refuse the `OUTER_` prefix) so the
/// message names the fix.
pub fn check_platform_notify(name: &str) -> Result<(), String> {
    if name == crate::notify::NOTIFY_URL_VAR || name == crate::notify::NOTIFY_TOKEN_VAR {
        return Err(format!(
            "secret name {name:?} is provided by the platform at every deploy and cannot be set as an app secret"
        ));
    }
    Ok(())
}

/// Better Auth's signing secret. Noite provisions the same name per fleet;
/// The fleet internal-listener token, derived — never stored, never
/// injected into Worker vars. HKDF over the server key and the slug keeps
/// it stable per app across restarts and renames rebuild the fleet anyway;
/// rotation rides `OUTER_SECRET` rotation like every other derived value.
pub fn operator_token(key: &SecretsKey, slug: &str) -> String {
    use hkdf::Hkdf;
    use sha2::Sha256;
    let mut info = b"outer operator token v1\x00".to_vec();
    info.extend_from_slice(slug.as_bytes());
    let hk = Hkdf::<Sha256>::new(None, &key.0);
    let mut token = [0u8; 32];
    hk.expand(&info, &mut token)
        .expect("HKDF-SHA256 expands to 32 bytes");
    hex::encode(token)
}

/// The (`CELLO_OPERATOR_TOKEN`, token) pair for a cello invocation or
/// fleet env. `CELLO_*` names are platform-reserved: users cannot set or
/// see this, and secret injection skips it, so it never reaches Worker
/// vars.
pub fn operator_token_env(key: &SecretsKey, slug: &str) -> (String, String) {
    (
        "CELLO_OPERATOR_TOKEN".to_string(),
        operator_token(key, slug),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SecretsKey {
        SecretsKey::derive("test-outer-secret")
    }

    #[test]
    fn key_derivation_is_stable_and_labelled() {
        assert_eq!(
            SecretsKey::derive("s").0,
            SecretsKey::derive("s").0,
            "same secret derives the same key"
        );
        assert_ne!(
            SecretsKey::derive("a").0,
            SecretsKey::derive("b").0,
            "different secrets diverge"
        );
        // Not a bare hash of the secret: the HKDF label domain-separates it
        // from the sha256 token hashes in auth/.
        let hex = crate::auth::tokens::sha256_hex("s");
        assert_ne!(
            SecretsKey::derive("s").0.as_slice(),
            &hex.as_bytes()[..32],
            "derivation is not sha256(secret)"
        );
    }

    #[test]
    fn secret_key_never_formats() {
        assert_eq!(format!("{:?}", key()), "SecretsKey(<redacted>)");
    }

    #[test]
    fn name_shape() {
        for good in ["A", "_", "_X", "API_KEY", "K9", &"N".repeat(64)] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "a",
            "MyKey",
            "Port",
            "Aws_key",
            "APIkey",
            "9LIVES",
            "API-KEY",
            "API KEY",
            "API.KEY",
            "é",
            &"N".repeat(65),
        ] {
            assert!(check_name(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn reserved_names_are_refused_with_a_clear_message() {
        for reserved in [
            "PORT",
            "AWS_SECRET_ACCESS_KEY",
            "OUTER_SECRET",
            "LD_PRELOAD",
            "NODE_OPTIONS",
        ] {
            let err = check_reserved(reserved).unwrap_err();
            assert!(err.contains("reserved"), "{reserved}: {err}");
        }
        assert!(check_reserved("RESEND_API_KEY").is_err());
        // Secrets never reach builds, so every `BUN_*` name is refused for
        // secrets — even the cache-dir override the sandbox allows builds.
        assert!(check_reserved("BUN_FOO").is_err());
        assert!(check_reserved("BUN_INSTALL_CACHE_DIR").is_err());
        assert!(check_reserved("MY_KEY").is_ok());
    }

    #[test]
    fn operator_token_is_stable_per_slug_and_scoped() {
        let key = SecretsKey::test_key();
        let (name, token) = operator_token_env(&key, "grocery");
        assert_eq!(name, "CELLO_OPERATOR_TOKEN");
        assert_eq!(token, operator_token(&key, "grocery"));
        assert_eq!(token.len(), 64);
        assert_ne!(token, operator_token(&key, "other"));
        assert_ne!(
            token,
            operator_token(&SecretsKey::derive("different"), "grocery")
        );
    }
}
