//! Data into JavaScript source. Whatever Tinker puts into a script it runs in a webview, or into a
//! page it serves, goes in through here as a JSON literal, never spliced in or escaped by hand: a
//! title or a URL is a page's to choose, and the chrome it lands in can drive every tab.

use serde::Serialize;
use serde_json::Value;
use std::fmt::Write as _;

/// `value` as a JavaScript literal: its JSON, which is valid JavaScript for any value. `<`, `>`,
/// `&`, U+2028, U+2029 and the characters an HTML document may not hold are written as \u
/// escapes, so the same text is safe inside an inline `<script>` and in engines older than
/// ES2019. `null` for a value JSON can't carry.
pub fn literal(value: &impl Serialize) -> String {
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
        let out = literal(&value);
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
}
