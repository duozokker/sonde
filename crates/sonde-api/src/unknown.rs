//! Options of the vendors' APIs that Sonde does not have.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sonde_proto::{SondeError, SondeResult};
use std::fmt;

/// Collects what no field of a request body took, so that nothing is dropped silently.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Unknown(Map<String, Value>);

/// Names only: a misspelt `password` ends up here too.
impl fmt::Debug for Unknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// `null`, `false` and empty lists or objects ask for nothing.
fn asks_for_nothing(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

impl Unknown {
    /// Refuse every option that asks for something. `fixes` are `(option, fix)`.
    pub(crate) fn refuse(&self, fixes: &[(&str, &str)]) -> SondeResult<()> {
        let Some((name, _)) = self.0.iter().find(|(_, v)| !asks_for_nothing(v)) else {
            return Ok(());
        };
        let printable =
            name.len() <= 40 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        let message = if printable {
            format!("`{name}` is not supported")
        } else {
            "the request has an option that is not supported".into()
        };
        let fix = fixes.iter().find(|(option, _)| option == name);
        Err(SondeError::invalid(message).with_fix(fix.map_or("Drop it.", |(_, fix)| *fix)))
    }

    /// Remove an option in order to deal with it.
    pub(crate) fn take(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name).filter(|v| !v.is_null())
    }

    /// Without the options in `names`, whatever they say.
    pub(crate) fn without(&self, names: &[&str]) -> Self {
        let mut rest = self.clone();
        rest.0.retain(|name, _| !names.contains(&name.as_str()));
        rest
    }

    /// Without `name` if it has exactly this value.
    pub(crate) fn without_value(&self, name: &str, value: &str) -> Self {
        let mut rest = self.clone();
        if rest.0.get(name).and_then(Value::as_str) == Some(value) {
            rest.0.remove(name);
        }
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn unknown(value: Value) -> Unknown {
        serde_json::from_value(value).expect("object")
    }

    #[test]
    fn options_that_ask_for_nothing_are_fine() {
        let quiet = json!({ "a": null, "b": false, "c": [], "d": {} });
        assert_eq!(unknown(quiet).refuse(&[]), Ok(()));
        for loud in [
            json!(true),
            json!(0),
            json!(""),
            json!([1]),
            json!({"x": 1}),
        ] {
            let error = unknown(json!({ "opt": loud })).refuse(&[("opt", "Do this.")]);
            let error = error.expect_err("refused");
            assert_eq!(error.message, "`opt` is not supported");
            assert_eq!(error.fix.as_deref(), Some("Do this."));
        }
    }

    proptest! {
        #[test]
        fn values_are_never_shown(name in "[a-z]{1,12}", secret in "PW-[A-Z]{12}") {
            let rest = unknown(json!({ name.as_str(): secret, "x y\n": 1 }));
            let error = rest.refuse(&[]).expect_err("refused");
            let shown = format!("{rest:?} {error:?}");
            prop_assert!(shown.contains(&name) && !shown.contains(&secret));
        }
    }
}
