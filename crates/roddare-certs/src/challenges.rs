//! The HTTP-01 challenge tokens: the ACME issuance puts a token here before it
//! tells the CA to validate, and the HTTP listener answers with it.
//!
//! This Service owns the `/.well-known/acme-challenge/` path convention and the
//! token format; nothing else does.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// The key authorizations of the challenges being validated now.
#[derive(Clone, Default)]
pub struct Http01Challenges {
    tokens: Arc<RwLock<HashMap<String, String>>>,
}

impl Http01Challenges {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, token: String, key_authorization: String) {
        self.tokens
            .write()
            .unwrap()
            .insert(token, key_authorization);
    }

    pub fn clear(&self, token: &str) {
        self.tokens.write().unwrap().remove(token);
    }

    /// The key authorization for the token at the end of `path`, if `path` is a
    /// challenge path this Service holds a token for.
    pub fn lookup(&self, path: &str) -> Option<String> {
        let token = path.strip_prefix(PREFIX)?;
        let token = token.split('?').next().unwrap_or(token);
        self.tokens.read().unwrap().get(token).cloned()
    }
}

/// Where the CA looks for the key authorization.
pub const PREFIX: &str = "/.well-known/acme-challenge/";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_is_answered_at_the_path_the_ca_asks() {
        let challenges = Http01Challenges::new();
        assert_eq!(challenges.lookup("/other/path"), None);
        assert_eq!(challenges.lookup("/.well-known/acme-challenge/abc"), None);
        challenges.set("abc".to_string(), "abc.thumbprint".to_string());
        assert_eq!(
            challenges
                .lookup("/.well-known/acme-challenge/abc?x=1")
                .as_deref(),
            Some("abc.thumbprint")
        );
        challenges.clear("abc");
        assert_eq!(challenges.lookup("/.well-known/acme-challenge/abc"), None);
    }
}
