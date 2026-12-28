//! Random tokens, of which the server keeps only the SHA-256 hash.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{TryRngCore, rngs::OsRng};
use sha2::{Digest, Sha256};
use sonde_proto::{Sensitive, SondeError, SondeResult};
use subtle::ConstantTimeEq;

/// No `Debug` on purpose.
pub(crate) struct TokenHash([u8; 32]);

/// 256 bits from the operating system, URL-safe.
pub(crate) fn generate() -> SondeResult<(Sensitive, TokenHash)> {
    let mut raw = [0u8; 32];
    OsRng
        .try_fill_bytes(&mut raw)
        .map_err(|_| SondeError::internal("the system random generator failed"))?;
    let token = URL_SAFE_NO_PAD.encode(raw);
    let hash = TokenHash::of(&token);
    Ok((token.into(), hash))
}

impl TokenHash {
    fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }
    /// Constant time.
    pub(crate) fn matches(&self, candidate: &str) -> bool {
        self.0.ct_eq(&Self::of(candidate).0).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_256_bit_unique_and_only_match_themselves() {
        let (a, a_hash) = generate().unwrap();
        let (b, _) = generate().unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(a.expose()).unwrap().len(), 32);
        assert_ne!(a.expose(), b.expose());
        assert!(a_hash.matches(a.expose()));
        assert!(!a_hash.matches(b.expose()));
        assert!(!a_hash.matches(""));
        assert_ne!(a_hash.0.as_slice(), a.expose().as_bytes());
    }
}
