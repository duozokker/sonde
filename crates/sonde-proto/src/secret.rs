//! Two wrappers that keep credentials out of logs.

use serde::{Deserialize, Serialize, Serializer};
use std::fmt;

pub const REDACTED: &str = "[REDACTED]";

/// A credential that stays inside the process: redacted in `Debug` **and** when serialized.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

/// A value the client must receive (or send) but logs must not:
/// redacted in `Debug`, serialized in full.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sensitive(String);

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(REDACTED)
    }
}

macro_rules! redacted {
    ($t:ident) => {
        impl $t {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }
            /// The real value. Never log or format the result.
            pub fn expose(&self) -> &str {
                &self.0
            }
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }
        impl fmt::Debug for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(REDACTED)
            }
        }
        impl From<String> for $t {
            fn from(v: String) -> Self {
                Self(v)
            }
        }
        impl From<&str> for $t {
            fn from(v: &str) -> Self {
                Self(v.into())
            }
        }
    };
}
redacted!(Secret);
redacted!(Sensitive);
