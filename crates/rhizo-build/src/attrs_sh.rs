//! The `.attrs.sh` file Nix writes for derivations with structured attributes.

use std::collections::BTreeMap;
use std::fmt::Write;

use rhizo_core::json::Json;

fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A value Nix's `.attrs.sh` writer can express as a single shell word.
fn simple(v: &Json) -> Option<String> {
    match v {
        Json::String(s) => Some(shell_escape(s)),
        Json::Number(n) => {
            let f: f64 = n.parse().ok()?;
            (f.fract() == 0.0).then(|| format!("{}", f as i64))
        }
        Json::Null => Some("''".into()),
        Json::Bool(b) => Some(if *b { "1".into() } else { String::new() }),
        _ => None,
    }
}

fn is_shell_name(k: &str) -> bool {
    let mut cs = k.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The `.attrs.sh` file Nix writes for structured attributes: one `declare`
/// per top-level attribute that is simple, a list of simple values, or an
/// object of simple values. Anything else is left to `.attrs.json`.
pub fn attrs_sh(attrs: &BTreeMap<String, Json>) -> String {
    let mut sh = String::new();
    for (k, v) in attrs {
        if !is_shell_name(k) {
            continue;
        }
        if let Some(s) = simple(v) {
            let _ = writeln!(sh, "declare {k}={s}");
        } else if let Json::Array(xs) = v {
            if let Some(words) = xs.iter().map(simple).collect::<Option<Vec<_>>>() {
                let body: String = words.iter().map(|w| format!("{w} ")).collect();
                let _ = writeln!(sh, "declare -a {k}=({body})");
            }
        } else if let Json::Object(m) = v {
            if let Some(pairs) = m.iter().map(|(k2, v2)| Some((k2, simple(v2)?))).collect::<Option<Vec<_>>>()
            {
                let body: String =
                    pairs.iter().map(|(k2, w)| format!("[{}]={w} ", shell_escape(k2))).collect();
                let _ = writeln!(sh, "declare -A {k}=({body})");
            }
        }
    }
    sh
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhizo_core::json::parse;

    #[test]
    fn attrs_sh_matches_nix_rules() {
        let Json::Object(m) = parse(
            r#"{"name":"it's","n":3,"f":1.5,"t":true,"no":false,"z":null,
                "list":["a",2],"nested":[["x"]],"obj":{"k":"v","k'2":7},"deep":{"x":{}},
                "bad-name":"x","outputs":{"out":"/nix/store/x"}}"#,
        )
        .unwrap() else {
            panic!()
        };
        // Skipped: bad-name (not a shell name), deep and nested (not
        // simple inside), f (not an integer).
        let want = "\
declare -a list=('a' 2 )
declare n=3
declare name='it'\\''s'
declare no=
declare -A obj=(['k']='v' ['k'\\''2']=7 )
declare -A outputs=(['out']='/nix/store/x' )
declare t=1
declare z=''
";
        assert_eq!(attrs_sh(&m), want);
    }
}
