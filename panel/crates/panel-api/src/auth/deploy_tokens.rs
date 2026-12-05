//! Deploy tokens: `scd_<prefix>_<secret>`, CapRover's "app token" for CI.
//!
//! The shape and storage follow API keys (`auth::api_keys`): a 12-character
//! random prefix finds the row, and only an Argon2id hash of the 32-byte
//! secret is stored, so the token is shown once, when it is created. A deploy
//! token is not an API key: it has its own table and its own `scd_` tag,
//! `Principal::resolve` never accepts one, and the only thing it can do is
//! queue a deployment of the single service it was created for
//! (`routes/deploy_tokens.rs`).

use super::api_keys::{self, NewToken};

pub const TOKEN_PREFIX: &str = "scd_";

pub fn generate() -> anyhow::Result<NewToken> {
    api_keys::generate_with(TOKEN_PREFIX)
}

/// Splits a presented token into `(prefix, secret)`; `None` unless it is
/// shaped like a deploy token.
pub fn parse(token: &str) -> Option<(&str, &str)> {
    api_keys::parse_with(TOKEN_PREFIX, token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_tokens_and_api_keys_are_not_interchangeable() {
        let deploy = generate().unwrap();
        assert!(deploy.token.starts_with("scd_"));
        assert!(parse(&deploy.token).is_some());
        assert!(api_keys::parse(&deploy.token).is_none());
        let key = api_keys::generate().unwrap();
        assert!(api_keys::parse(&key.token).is_some());
        assert!(parse(&key.token).is_none());
        assert!(deploy.secret_hash.starts_with("$argon2id$"));
        let (prefix, secret) = parse(&deploy.token).unwrap();
        assert_eq!(prefix, deploy.prefix);
        assert!(!deploy.secret_hash.contains(secret));
        assert!(parse("scd_").is_none());
        assert!(parse(&deploy.token[..deploy.token.len() - 1]).is_none());
    }
}
