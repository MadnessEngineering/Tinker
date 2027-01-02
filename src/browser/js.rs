//! Data into JavaScript source. Whatever Tinker puts into a script it runs in a webview, or into a
//! page it serves, goes in through here as a JSON literal, never spliced in or escaped by hand: a
//! title or a URL is a page's to choose, and the chrome it lands in can drive every tab.

use serde::Serialize;
use serde_json::Value;
use std::fmt::Write as _;

/// `value` as a JavaScript literal: its [`script_json`], which JavaScript reads as the same value
/// but for one key. In an object literal `"__proto__":` sets the object's prototype, where in
/// JSON it's a property like any; a value with that key (a page chooses a mirrored event's keys)
/// is `JSON.parse("…")` of its JSON instead.
pub fn literal(value: &impl Serialize) -> String {
    let json = script_json(value);
    // Only a key is followed by a colon: a quote inside a string is escaped.
    if json.contains("\"__proto__\":") {
        return format!("JSON.parse({})", script_json(&json));
    }
    json
}

/// `value`'s JSON, as safe inside an HTML document's `<script>` (a JSON data block, say) as in
/// engines older than ES2019: `<`, `>`, `&`, U+2028, U+2029 and the characters an HTML document
/// may not hold are written as \u escapes. `null` for a value JSON can't carry.
pub fn script_json(value: &impl Serialize) -> String {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    let mut out = String::with_capacity(json.len());
    // These characters only ever appear inside JSON strings, where a \u escape means the same.
    for c in json.chars() {
        if matches!(c, '<' | '>' | '&' | '\u{2028}' | '\u{2029}') || forbidden_in_html(c) {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units).iter() {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 128 bits as hex that no page can guess: a page's script nonce, or the token a script keeps to
/// hand back with its answer. From std's hasher, whose keys the OS's randomness seeds.
pub fn unguessable() -> String {
    use std::hash::{BuildHasher, Hasher};
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    let half = |salt: u8| {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(now);
        hasher.write_u8(salt);
        hasher.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

/// The statement `function(args…);`, each argument a [`literal`]. `function` is code, so only
/// Tinker's own constants can be one.
pub fn call(function: &'static str, args: &[Value]) -> String {
    let args: Vec<String> = args.iter().map(literal).collect();
    format!("{function}({});", args.join(", "))
}

/// A character an HTML document may not contain: controls other than tab, newline, form feed
/// and carriage return, and the noncharacters.
pub fn forbidden_in_html(c: char) -> bool {
    let code = u32::from(c);
    (c.is_control() && !matches!(c, '\t' | '\n' | '\x0C' | '\r'))
        || (0xFDD0..=0xFDEF).contains(&code)
        || code & 0xFFFE == 0xFFFE
}

/// The arguments of a script [`call`] built for `function`, read back as JSON: what the script
/// hands its function, if it's one call of it and nothing else.
#[cfg(test)]
pub fn call_args(script: &str, function: &str) -> Option<Vec<Value>> {
    let inner = script.strip_prefix(function)?.strip_prefix('(')?.strip_suffix(");")?;
    serde_json::from_str(&format!("[{inner}]")).ok()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// Strings a page can choose, each one that broke out of a hand-escaped literal somewhere.
    pub const HOSTILE: &[&str] = &[
        r"\'); window.__pwned = 1; //",
        "'); window.__pwned = 1; //",
        r#"\"); window.__pwned = 1; //"#,
        "</script><script>window.__pwned = 1</script>",
        "<!--<script>",
        "line one\nwindow.__pwned = 1",
        "carriage\r\nreturn",
        "separators \u{2028} and \u{2029} in a title",
        "emoji 🧪🔧 and a lone \u{FFFE}",
        "back\\slash at the end\\",
        "`${window.__pwned = 1}`",
        "https://x.test/#\\');window.__pwned=1;//",
    ];

    #[test]
    fn hostile_strings_come_back_exactly_and_nothing_else_runs() {
        for text in HOSTILE {
            let script = call("updateTabTitle", &[json!(7), json!(text)]);
            assert_eq!(call_args(&script, "updateTabTitle"), Some(vec![json!(7), json!(text)]), "{script}");
            for raw in ['\n', '\r', '\u{2028}', '\u{2029}', '<', '>'] {
                assert!(!script.contains(raw), "{raw:?} in {script}");
            }
        }
    }

    #[test]
    fn script_json_cannot_end_its_script_or_open_a_comment() {
        let forbidden = ['\u{7f}', '\u{85}', '\u{9b}', '\u{FFFE}', '\u{FDD0}', '\u{1FFFE}'];
        let value = json!({
            "title": "</script><script>alert(1)</script><!-- x -->",
            "amp": "a&b",
            "separators": "\u{2028}\u{2029}",
            "forbidden in html": forbidden.iter().collect::<String>(),
            "<key>": 1,
        });
        let out = script_json(&value);
        for raw in ['<', '>', '&', '\u{2028}', '\u{2029}'].iter().chain(&forbidden) {
            assert!(!out.contains(*raw), "{raw:?} in {out}");
        }
        assert!(out.contains(r"\u003c/script\u003e"), "{out}");
        assert!(out.contains(r"\u003c!--"), "{out}");
        assert!(out.contains(r"\u2028\u2029"), "{out}");
        assert!(out.contains(r"\u007f\u0085\u009b\ufffe\ufdd0\ud83f\udffe"), "{out}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), value);
    }

    #[test]
    fn values_json_cannot_carry_become_null() {
        assert_eq!(literal(&f64::NAN), "null");
        assert_eq!(call("f", &[json!(f64::INFINITY), json!(true)]), "f(null, true);");
        assert_eq!(call("f", &[]), "f();");
    }

    #[test]
    fn a_proto_key_stays_a_property() {
        let event = json!({ "kind": "pointer", "target": { "__proto__": { "tag": "button" }, "path": "</script>" } });
        let out = literal(&event);
        // As an object literal it would have given `target` a prototype; JSON.parse reads it as
        // the JSON says.
        let text = out.strip_prefix("JSON.parse(").and_then(|rest| rest.strip_suffix(')')).unwrap_or_else(|| panic!("{out}"));
        let json: String = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&json).unwrap(), event);
        assert!(!out.contains(['<', '>']), "{out}");
        assert_eq!(call_args(&call("f", &[event]), "f"), None, "not JSON any more");
        // Anything else is its JSON, the word as a value or in another key included.
        for plain in [json!({ "title": "__proto__" }), json!({ "__proto__x": 1 }), json!("\"__proto__\":"), json!(["__proto__"])] {
            assert_eq!(serde_json::from_str::<Value>(&literal(&plain)).unwrap(), plain);
        }
        assert_eq!(script_json(&json!({ "__proto__": 1 })), r#"{"__proto__":1}"#, "a JSON data block stays JSON");
    }
}
