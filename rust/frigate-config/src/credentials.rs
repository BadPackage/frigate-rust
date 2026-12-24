//! Masking secrets shown by the API and putting the saved ones back when a
//! masked value is sent to it again.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::Value;

use crate::env::substitute_frigate_vars;
use crate::types::REDACTED_CREDENTIAL_SENTINEL;

const QUERY_KEYS: &str = r"(?:user(?:name)?|usr|login|pass(?:word|wd)?|pwd|(?:[a-z_]*_)?token|(?:[a-z_]*_)?secret|client_private|api_?key)";

static QUERY_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)[?&]{QUERY_KEYS}=")).unwrap());
static QUERY_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)([?&]{QUERY_KEYS}=)[^&\s]*")).unwrap());
static MASKED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)://\*:\*@|[?&]{QUERY_KEYS}=\*(?:[&\s]|$)")).unwrap()
});

/// Masks the user info and credential query parameters of every URL in `text`.
pub fn mask_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("://") {
        let (before, after) = rest.split_at(start + 3);
        out.push_str(before);
        let end = after
            .find(char::is_whitespace)
            .into_iter()
            .chain(after.find("://"))
            .min()
            .unwrap_or(after.len());
        let (url, tail) = after.split_at(end);
        match user_info_end(url) {
            Some(at) if QUERY_KEY.is_match(&url[..at]) => out.push_str("*:*@"),
            Some(at) => {
                out.push_str("*:*@");
                out.push_str(&url[at + 1..]);
            }
            None => out.push_str(url),
        }
        rest = tail;
    }
    out.push_str(rest);
    QUERY_PARAM
        .replace_all(&out, |c: &Captures| format!("{}*", &c[1]))
        .into_owned()
}

/// The `@` that ends the user info. After `user:` the password may itself hold
/// `/`, `#` or `@`, so it runs to the last one.
fn user_info_end(url: &str) -> Option<usize> {
    let special = url.find(['/', '?', '#', ':', '[', ']']);
    if let Some(i) = special
        && url[i..].starts_with(':')
        && let Some(at) = url.rfind('@')
        && at > i
    {
        return Some(at);
    }
    let authority = &url[..url.find(['/', '?', '#']).unwrap_or(url.len())];
    authority.rfind('@').filter(|at| *at > 0)
}

pub fn is_masked(text: &str) -> bool {
    text.contains(REDACTED_CREDENTIAL_SENTINEL) || MASKED.is_match(text)
}

/// Masks URLs in a string or in every string below a list or object.
pub fn mask_value(value: &mut Value) {
    match value {
        Value::String(s) => *s = mask_credentials(s),
        Value::Array(items) => items.iter_mut().for_each(mask_value),
        Value::Object(map) => map.values_mut().for_each(mask_value),
        _ => {}
    }
}

pub fn holds_masked_value(value: &Value) -> bool {
    match value {
        Value::String(s) => is_masked(s),
        Value::Array(items) => items.iter().any(holds_masked_value),
        Value::Object(map) => map.values().any(holds_masked_value),
        _ => false,
    }
}

/// Replaces masked camera paths in an update with the saved path that masks to
/// the same text. Roles break a tie, so inputs can be removed or reordered.
pub fn restore_masked_camera_paths(
    update: &mut Value,
    saved: &Value,
    vars: &HashMap<String, String>,
) -> Result<(), String> {
    let Some(cameras) = update.get_mut("cameras").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    for (name, camera) in cameras {
        let Some(inputs) = camera
            .pointer_mut("/ffmpeg/inputs")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        let saved_inputs = saved["cameras"][name.as_str()]["ffmpeg"]["inputs"].as_array();
        for (index, input) in inputs.iter_mut().enumerate() {
            let Some(path) = input["path"].as_str().filter(|p| is_masked(p)) else {
                continue;
            };
            let mut matches: Vec<(&str, &Value)> = saved_inputs
                .into_iter()
                .flatten()
                .filter_map(|i| Some((i["path"].as_str()?, &i["roles"])))
                .filter(|(saved, _)| {
                    let shown = substitute_frigate_vars(saved, vars);
                    mask_credentials(shown.as_deref().unwrap_or(saved)) == path
                })
                .collect();
            if matches.iter().any(|m| m.0 != matches[0].0) {
                matches.retain(|m| m.1 == &input["roles"]);
            }
            match matches.first() {
                Some(first) if matches.iter().all(|m| m.0 == first.0) => {
                    input["path"] = Value::String(first.0.to_string());
                }
                _ => {
                    return Err(format!(
                        "Input {index} of camera {name} has masked credentials that could not \
                         be matched; resend it with real credentials"
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credentials_in_urls_are_masked() {
        for (url, masked) in [
            ("rtsp://u:p@cam/1", "rtsp://*:*@cam/1"),
            ("rtsp://u:p@s/s#w@cam:554/1", "rtsp://*:*@cam:554/1"),
            ("rtsp://token@cam/1", "rtsp://*:*@cam/1"),
            ("rtsp://cam:554/1", "rtsp://cam:554/1"),
            (
                "http://cam/x?user=a&password=b&ch=1",
                "http://cam/x?user=*&password=*&ch=1",
            ),
            (
                "-i rtsp://u:p@a/1 -o http://b/x",
                "-i rtsp://*:*@a/1 -o http://b/x",
            ),
        ] {
            assert_eq!(mask_credentials(url), masked);
            assert_eq!(is_masked(masked), url != masked);
        }
        assert!(!is_masked("rtsp://u:p@cam/1"));
    }

    #[test]
    fn masked_paths_get_their_own_credentials_back() {
        let saved = json!({"cameras": {"front": {"ffmpeg": {"inputs": [
            {"path": "rtsp://{FRIGATE_USER}:one@cam/1", "roles": ["record"]},
            {"path": "rtsp://b:two@cam/2", "roles": ["detect"]},
            {"path": "rtsp://b:three@cam/2", "roles": ["audio"]},
        ]}}}});
        let vars = HashMap::from([("FRIGATE_USER".to_string(), "a".to_string())]);
        let input = |path: &str, role: &str| json!({"path": path, "roles": [role]});
        let update =
            |inputs: Vec<Value>| json!({"cameras": {"front": {"ffmpeg": {"inputs": inputs}}}});

        let mut data = update(vec![
            input("rtsp://*:*@cam/2", "audio"),
            input("rtsp://*:*@cam/1", "detect"),
            input("rtsp://new:pw@cam/3", "record"),
        ]);
        restore_masked_camera_paths(&mut data, &saved, &vars).unwrap();
        assert_eq!(
            data,
            update(vec![
                input("rtsp://b:three@cam/2", "audio"),
                input("rtsp://{FRIGATE_USER}:one@cam/1", "detect"),
                input("rtsp://new:pw@cam/3", "record"),
            ])
        );
        for lost in ["rtsp://*:*@cam/9", "rtsp://*:*@cam/2"] {
            let mut data = update(vec![input(lost, "record")]);
            assert!(restore_masked_camera_paths(&mut data, &saved, &vars).is_err());
        }
    }
}
