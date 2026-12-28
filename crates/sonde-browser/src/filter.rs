//! What an agent may say to Chromium over raw CDP.
//!
//! CDP is powerful enough to leave the browser: it can read and write host files, and
//! open contexts with their own proxy, which would sidestep the SSRF guard. Everything
//! that stays inside the browser passes unchanged.

use serde_json::{Value, json};
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Verdict {
    /// Send this to Chromium. Always re-serialized, so both sides read the same thing.
    Forward(String),
    /// Refused: send this back to the agent.
    Refuse(String),
    /// The agent asked to close the browser: answer with this, then end the session.
    Close(String),
}

const LOCAL_FILES: &str = "access to files on the browser host is not allowed";
const FIXED_PROXY: &str = "the session's proxy cannot be changed; create a session with `proxy`";
const NOT_ALLOWED: &str = "this command is not available in a remote session";
const SCHEME: &str = "only http, https, data, blob and about:blank URLs can be opened";

/// Decide on one message. `downloads` is the only directory the browser may write to.
pub(crate) fn screen(raw: &str, downloads: &Path) -> Verdict {
    let Ok(mut message) = serde_json::from_str::<Value>(raw) else {
        return Verdict::Refuse(
            json!({"error": {"code": -32700, "message": "invalid JSON"}}).to_string(),
        );
    };
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let session = message.get("sessionId").cloned();
    let reply = |key: &str, body: Value| {
        let mut r = json!({ "id": id, key: body });
        if let Some(s) = &session {
            r["sessionId"] = s.clone();
        }
        r.to_string()
    };
    if message["method"] == "Browser.close" {
        return Verdict::Close(reply("result", json!({})));
    }
    match check(&mut message, downloads, 0) {
        Ok(()) => Verdict::Forward(message.to_string()),
        Err(why) => Verdict::Refuse(reply("error", json!({"code": -32000, "message": why}))),
    }
}

fn check(message: &mut Value, downloads: &Path, depth: u8) -> Result<(), &'static str> {
    let Some(object) = message.as_object_mut() else {
        return Err("expected a JSON object");
    };
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Err("expected a `method`");
    };
    let method = method.to_owned();
    let mut nothing = Value::Null;
    let params = object.get_mut("params").unwrap_or(&mut nothing);
    let has = |p: &Value, key: &str| p.get(key).is_some_and(|v| !v.is_null());
    let has_items = |v: &Value| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty());

    match method.as_str() {
        "Page.navigate" | "Target.createTarget" | "Network.loadNetworkResource" => {
            match params.get("url") {
                None | Some(Value::Null) => {}
                Some(Value::String(u)) if u.is_empty() || may_open(u) => {}
                Some(_) => return Err(SCHEME),
            }
        }
        "Target.createBrowserContext"
            if has(params, "proxyServer") || has(params, "proxyBypassList") =>
        {
            return Err(FIXED_PROXY);
        }
        "Browser.setDownloadBehavior" | "Page.setDownloadBehavior"
            if params.is_object() =>
        {
            match params["behavior"].as_str() {
                Some("allow" | "allowAndName" | "deny") => {}
                // To Chromium that is the server account's own download folder. The
                // default of a session is not to save anything.
                Some("default") => params["behavior"] = "deny".into(),
                _ => return Err("unknown download behavior"),
            }
            // Playwright always sends a path of its own machine. Keep ours.
            params["downloadPath"] = downloads.to_string_lossy().into();
        }
        "DOM.setFileInputFiles" if params.get("files").is_some_and(has_items) => {
            return Err(LOCAL_FILES);
        }
        "Input.dispatchDragEvent" if has_items(&params["data"]["files"]) => {
            return Err(LOCAL_FILES);
        }
        // The nested command would otherwise skip this check.
        "Target.sendMessageToTarget" => {
            let nested = params.get("message").and_then(Value::as_str);
            let mut nested: Value = nested
                .and_then(|m| serde_json::from_str(m).ok())
                .ok_or("expected a nested JSON message")?;
            if depth > 4 {
                return Err(NOT_ALLOWED);
            }
            check(&mut nested, downloads, depth + 1)?;
            params["message"] = nested.to_string().into();
        }
        "Browser.close"
        // Give pages an unfiltered connection, or connect to another debugger.
        | "Target.exposeDevToolsProtocol"
        | "Target.setRemoteLocations"
        | "Target.openDevTools" => return Err(NOT_ALLOWED),
        m if m.starts_with("Extensions.") || m.starts_with("PWA.") => return Err(NOT_ALLOWED),
        _ => {}
    }
    Ok(())
}

/// Parses like Chromium does, so leading spaces or tabs inside a scheme fool neither.
pub(crate) fn may_open(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| match u.scheme() {
        "http" | "https" | "data" | "blob" => true,
        // Any other about: page is an alias for chrome:.
        "about" => u.path() == "blank",
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn run(message: Value) -> Verdict {
        screen(&message.to_string(), Path::new("/dl"))
    }
    fn forwarded(message: Value) -> Value {
        match run(message) {
            Verdict::Forward(s) => serde_json::from_str(&s).unwrap(),
            other => panic!("{other:?}"),
        }
    }
    fn refused(method: &str, params: Value) {
        let v = run(json!({"id": 7, "sessionId": "S", "method": method, "params": params}));
        let Verdict::Refuse(reply) = v else {
            panic!("{method} passed: {v:?}")
        };
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            (&reply["id"], &reply["sessionId"]),
            (&json!(7), &json!("S"))
        );
        assert!(reply["error"]["message"].is_string());
    }

    #[test]
    fn ordinary_commands_pass_unchanged() {
        for m in [
            json!({"id": 1, "method": "Page.navigate", "params": {"url": "https://example.com/"}}),
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": ""}}),
            json!({"id": 1, "method": "Target.createBrowserContext", "params": {"disposeOnDetach": true}}),
            json!({"id": 1, "method": "Runtime.evaluate", "params": {"expression": "file:///"}}),
            json!({"id": 9007199254740993_u64, "method": "Browser.getVersion"}),
        ] {
            assert_eq!(forwarded(m.clone()), m);
        }
    }

    #[test]
    fn ways_out_of_the_browser_are_refused() {
        for url in [
            "file:///etc/passwd",
            " \tfi\nle:///etc/passwd",
            "FILE:///etc/passwd",
            "view-source:file:///etc/passwd",
            "chrome://settings",
            "about:settings",
            "devtools://devtools/bundled/inspector.html",
        ] {
            refused("Page.navigate", json!({"url": url}));
            refused("Target.createTarget", json!({"url": url}));
        }
        refused("Network.loadNetworkResource", json!({"url": "file:///x"}));
        refused("Page.navigate", json!({"url": ["file:///x"]}));
        refused(
            "Target.createBrowserContext",
            json!({"proxyServer": "direct://"}),
        );
        refused(
            "Target.createBrowserContext",
            json!({"proxyBypassList": "*"}),
        );
        refused("DOM.setFileInputFiles", json!({"files": ["/etc/passwd"]}));
        refused(
            "Input.dispatchDragEvent",
            json!({"data": {"files": ["/etc/passwd"]}}),
        );
        refused("Target.exposeDevToolsProtocol", json!({"targetId": "x"}));
        refused("Extensions.loadUnpacked", json!({"path": "/x"}));
        let nested = json!({"id": 1, "method": "Page.navigate", "params": {"url": "file:///x"}});
        refused(
            "Target.sendMessageToTarget",
            json!({"message": nested.to_string()}),
        );
        let close = json!({"id": 1, "method": "Browser.close"});
        refused(
            "Target.sendMessageToTarget",
            json!({"message": close.to_string()}),
        );
    }

    #[test]
    fn downloads_are_redirected_and_close_is_intercepted() {
        let m = forwarded(json!({"id": 1, "method": "Browser.setDownloadBehavior",
            "params": {"behavior": "allow", "downloadPath": "/home/me/.ssh"}}));
        assert_eq!(m["params"]["downloadPath"], "/dl");
        assert_eq!(m["params"]["behavior"], "allow");
        for method in ["Browser.setDownloadBehavior", "Page.setDownloadBehavior"] {
            let m =
                forwarded(json!({"id": 1, "method": method, "params": {"behavior": "default"}}));
            assert_eq!(m["params"]["behavior"], "deny");
            refused(method, json!({"behavior": "elsewhere"}));
            refused(method, json!({}));
        }
        assert_eq!(
            run(json!({"id": 3, "method": "Browser.close"})),
            Verdict::Close(r#"{"id":3,"result":{}}"#.into())
        );
    }

    #[test]
    fn duplicate_keys_cannot_smuggle_a_command() {
        let raw =
            r#"{"id":1,"method":"Page.navigate","params":{"url":"file:///x","url":"http://a/"}}"#;
        let Verdict::Forward(out) = screen(raw, Path::new("/dl")) else {
            panic!()
        };
        assert!(!out.contains("file:"));
    }

    proptest! {
        #[test]
        fn never_panics(raw in ".{0,200}") {
            screen(&raw, Path::new("/dl"));
        }

        #[test]
        fn no_file_url_gets_through(
            pad in "[ \t\r\n]{0,3}", path in "[a-zA-Z0-9/._-]{0,20}", wrap in 0u8..4
        ) {
            let mut m = json!({"id": 1, "method": "Page.navigate",
                "params": {"url": format!("{pad}file:///{path}")}});
            for _ in 0..wrap {
                m = json!({"id": 1, "method": "Target.sendMessageToTarget",
                    "params": {"message": m.to_string()}});
            }
            prop_assert!(matches!(run(m), Verdict::Refuse(_)));
        }
    }
}
