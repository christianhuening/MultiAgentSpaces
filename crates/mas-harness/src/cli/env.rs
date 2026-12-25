//! Which environment variables a child must not see, by billing path.
//!
//! Sources: "Authentication precedence" and "Environment variables" of the Claude Code
//! documentation, read 2026-12-23. An `ANTHROPIC_*` variable that is not known to be
//! harmless is removed in seat mode, so a new credential variable fails safe. Credentials
//! of other providers are recognised by the form of their name.

use std::ffi::OsString;

use super::CliBilling;
use crate::run_mark;

/// `ANTHROPIC_*` variables that choose a model and nothing else.
const HARMLESS: &[&str] = &["ANTHROPIC_MODEL", "ANTHROPIC_SMALL_FAST_MODEL"];
const HARMLESS_PREFIX: &str = "ANTHROPIC_DEFAULT_";

/// Routing that does not select a credential; kept when an API key pays.
const ROUTING: &[&str] = &["ANTHROPIC_BASE_URL", "ANTHROPIC_CUSTOM_HEADERS"];

/// Names that select a credential, provider or endpoint but match no pattern below.
const OTHER: &[&str] = &["AWS_BEARER_TOKEN_BEDROCK", "OPENAI_BASE_URL"];
const OTHER_PREFIXES: &[&str] = &["CLAUDE_CODE_USE_", "CLAUDE_CODE_API_KEY_"];

/// Forms that provider credentials and provider switches usually have.
const PATTERNS: &[&str] = &[
    "_API_KEY",
    "_APIKEY",
    "_API_TOKEN",
    "_AUTH_TOKEN",
    "_USE_VERTEXAI",
    "_USE_BEDROCK",
];

/// A subscription token the owner created for unattended use of the CLI. It stays in seat
/// mode and competes with the key in API-key mode.
const SEAT_TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// By these, every program in a pod finds the cluster that it runs in, and works on it with the
/// pod's rights. An agent starts tests, and those of controllers work on whatever cluster they find.
const CLUSTER: &[&str] = &["KUBERNETES_SERVICE_HOST", "KUBERNETES_SERVICE_PORT"];

/// Whether a variable leads to the cluster that this process runs in.
pub(crate) fn leads_to_cluster(name: &str) -> bool {
    CLUSTER.contains(&name)
}

/// Variables of the space itself, which may hold its tokens and keys.
pub(crate) fn is_space_variable(name: &str) -> bool {
    name.starts_with("MAS_") && !name.starts_with(run_mark::PREFIX)
}

/// Whether the child must run without `name`, which the owner may not override.
pub(super) fn is_pinned(name: &str, billing: &CliBilling) -> bool {
    let anthropic = name.starts_with("ANTHROPIC_")
        && !HARMLESS.contains(&name)
        && !name.starts_with(HARMLESS_PREFIX);
    let other = OTHER.contains(&name) || OTHER_PREFIXES.iter().any(|p| name.starts_with(p));
    match billing {
        CliBilling::Seat => anthropic || other,
        CliBilling::ApiKey { key_env } => {
            name != key_env
                && !ROUTING.contains(&name)
                && (anthropic || other || name == SEAT_TOKEN)
        }
    }
}

/// Whether the child runs without `name`: a pinned name, or one that by its form may be a
/// provider's credential or belongs to the space, unless it is listed in `keep`.
pub(super) fn is_stripped(name: &str, billing: &CliBilling, keep: &[String]) -> bool {
    if is_pinned(name, billing) {
        return true;
    }
    let is_key = matches!(billing, CliBilling::ApiKey { key_env } if key_env == name);
    let upper = name.to_ascii_uppercase();
    !is_key
        && !keep.iter().any(|kept| kept == name)
        && (is_space_variable(name) || PATTERNS.iter().any(|end| upper.ends_with(end)))
}

/// Names in the current environment that the child must not inherit. Values are not
/// looked at.
pub(super) fn to_strip(billing: &CliBilling, keep: &[String]) -> Vec<OsString> {
    let is_kept = |name: &str| keep.iter().any(|kept| kept == name);
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            name.to_str().is_some_and(|name| {
                is_stripped(name, billing, keep) || leads_to_cluster(name) && !is_kept(name)
            })
        })
        .collect()
}

/// What a child for which nobody pays must not inherit: everything that seat mode strips,
/// and the subscription's token.
pub(crate) fn credentials() -> Vec<OsString> {
    let mut names = to_strip(&CliBilling::Seat, &[]);
    names.push(SEAT_TOKEN.into());
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_mode_strips_everything_that_could_pay_otherwise() {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_PROFILE",
            "ANTHROPIC_SOMETHING_NEW",
            "CLAUDE_CODE_USE_BEDROCK",
            "OPENAI_API_KEY",
            "AZURE_OPENAI_API_KEY",
            "MISTRAL_API_KEY",
            "XAI_API_KEY",
            "GOOGLE_GENAI_USE_VERTEXAI",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "SOME_AUTH_TOKEN",
            "MAS_TOKEN",
        ] {
            assert!(is_stripped(name, &CliBilling::Seat, &[]), "{name}");
        }
        for name in [
            "PATH",
            "HOME",
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "MAS_HARNESS_RUN_1_2_3",
        ] {
            assert!(!is_stripped(name, &CliBilling::Seat, &[]), "{name}");
        }
        let keep = ["STRIPE_API_KEY".to_owned(), "ANTHROPIC_API_KEY".to_owned()];
        assert!(!is_stripped("STRIPE_API_KEY", &CliBilling::Seat, &keep));
        assert!(is_stripped("ANTHROPIC_API_KEY", &CliBilling::Seat, &keep));
    }

    #[test]
    fn api_mode_keeps_only_the_named_key() {
        let billing = CliBilling::ApiKey {
            key_env: "ANTHROPIC_API_KEY".into(),
        };
        for name in [
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_VERTEX",
            "MISTRAL_API_KEY",
            "MAS_TOKEN",
        ] {
            assert!(is_stripped(name, &billing, &[]), "{name}");
        }
        for name in ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "PATH"] {
            assert!(!is_stripped(name, &billing, &[]), "{name}");
        }
    }
}
