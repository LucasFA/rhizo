//! JSON, XML and TOML.

use crate::print::{general, short_exponent};
use crate::value::{Attr, Attrs, Ctx, Sym, Value, join};
use crate::{Error, Eval, Pos, R};
use rhizo_core::json::Json;
use std::collections::{BTreeMap, HashSet};

impl Eval {
    /// As `builtins.toJSON`: evaluates everything, and copies paths.
    pub fn to_json(&self, v: &Value, ctx: &mut Ctx) -> R<Json> {
        self.deeper(|| {
            Ok(match self.force(v)? {
                Value::Null => Json::Null,
                Value::Bool(b) => Json::Bool(b),
                Value::Int(n) => Json::Number(n.to_string()),
                Value::Float(n) => float(n),
                Value::Str(s) => {
                    join(ctx, &s.ctx);
                    let text = String::from_utf8(s.s.to_vec());
                    Json::String(text.map_err(|_| Error::new("JSON serialization error: invalid UTF-8"))?)
                }
                Value::Path(p) => {
                    let path = self.copy_to_store(&p)?;
                    join(ctx, &crate::store::context(crate::CtxElem::Opaque(path.clone())));
                    Json::String(path.to_string())
                }
                Value::List(list) => {
                    Json::Array(list.iter().map(|v| self.to_json(v, ctx)).collect::<R<_>>()?)
                }
                Value::Attrs(set) => {
                    if let Some(f) = set.get(self.names.to_string) {
                        let s = self.call(self.force(f)?, &[Value::Attrs(set.clone())], Pos::NONE)?;
                        let how = crate::eval::Coerce { more: false, copy: false };
                        let mut out = Vec::new();
                        self.coerce(&s, how, &mut out, ctx)?;
                        return Ok(Json::String(String::from_utf8_lossy(&out).into_owned()));
                    }
                    if let Some(path) = set.get(self.names.out_path) {
                        return self.to_json(path, ctx);
                    }
                    let mut object = BTreeMap::new();
                    for a in set.by_name() {
                        let what = || format!("evaluating the attribute '{}'", a.name.name());
                        let value = self.to_json(&a.value, ctx).map_err(|e| e.during(a.pos, what))?;
                        object.insert(a.name.name().to_owned(), value);
                    }
                    Json::Object(object)
                }
                v => return Err(Error::new(format!("cannot convert {} to JSON", v.kind()))),
            })
        })
    }

    pub fn from_json(&self, text: &str) -> R {
        let json = rhizo_core::json::parse(text).map_err(Error::new)?;
        from_json(&json)
    }

    pub fn to_xml(&self, v: &Value, ctx: &mut Ctx) -> R<String> {
        let mut out = "<?xml version='1.0' encoding='utf-8'?>\n<expr>\n".to_owned();
        self.xml(v, 1, &mut out, ctx, &mut HashSet::new())?;
        Ok(out + "</expr>\n")
    }

    fn xml(
        &self,
        v: &Value,
        depth: usize,
        out: &mut String,
        ctx: &mut Ctx,
        seen: &mut HashSet<String>,
    ) -> R<()> {
        self.deeper(|| {
            let v = self.force(v)?;
            let value = |text: &str| [("value", text.to_owned())];
            match &v {
                Value::Null => tag(out, depth, "null", &[], " />"),
                Value::Bool(b) => tag(out, depth, "bool", &value(if *b { "true" } else { "false" }), " />"),
                Value::Int(n) => tag(out, depth, "int", &value(&n.to_string()), " />"),
                Value::Float(n) => tag(out, depth, "float", &value(&general(*n)), " />"),
                Value::Str(s) => {
                    join(ctx, &s.ctx);
                    tag(out, depth, "string", &value(&s.text()), " />");
                }
                Value::Path(p) => tag(out, depth, "path", &value(p), " />"),
                Value::List(list) => {
                    tag(out, depth, "list", &[], ">");
                    for v in list.iter() {
                        self.xml(v, depth + 1, out, ctx, seen)?;
                    }
                    tag(out, depth, "/list", &[], ">");
                }
                Value::Attrs(set) if self.is_derivation(set)? => {
                    let mut about = Vec::new();
                    for name in ["drvPath", "outPath"] {
                        if let Some(v) = set.get(Sym::new(name))
                            && let Value::Str(s) = self.force(v)?
                        {
                            about.push((name, s.text().into_owned()));
                        }
                    }
                    tag(out, depth, "derivation", &about, ">");
                    let is_new =
                        matches!(about.first(), Some(("drvPath", path)) if seen.insert(path.clone()));
                    if is_new {
                        self.xml_attrs(set, depth + 1, out, ctx, seen)?;
                    } else {
                        tag(out, depth + 1, "repeated", &[], " />");
                    }
                    tag(out, depth, "/derivation", &[], ">");
                }
                Value::Attrs(set) => {
                    tag(out, depth, "attrs", &[], ">");
                    self.xml_attrs(set, depth + 1, out, ctx, seen)?;
                    tag(out, depth, "/attrs", &[], ">");
                }
                Value::Lambda(l) => {
                    tag(out, depth, "function", &[], ">");
                    let name = l.code.arg.map(|a| ("name", a.name().to_owned()));
                    if let Some(formals) = &l.code.formals {
                        let ellipsis = formals.ellipsis.then(|| ("ellipsis", "1".to_owned()));
                        let about: Vec<_> = ellipsis.into_iter().chain(name).collect();
                        tag(out, depth + 1, "attrspat", &about, ">");
                        let mut names: Vec<_> = formals.list.iter().map(|f| f.0.name()).collect();
                        names.sort_unstable();
                        for name in names {
                            tag(out, depth + 2, "attr", &[("name", name.to_owned())], " />");
                        }
                        tag(out, depth + 1, "/attrspat", &[], ">");
                    } else {
                        tag(out, depth + 1, "varpat", name.as_slice(), " />");
                    }
                    tag(out, depth, "/function", &[], ">");
                }
                _ => tag(out, depth, "unevaluated", &[], " />"),
            }
            Ok(())
        })
    }

    fn xml_attrs(
        &self,
        set: &Attrs,
        depth: usize,
        out: &mut String,
        ctx: &mut Ctx,
        seen: &mut HashSet<String>,
    ) -> R<()> {
        for a in set.by_name() {
            tag(out, depth, "attr", &[("name", a.name.name().to_owned())], ">");
            self.xml(&a.value, depth + 1, out, ctx, seen)?;
            tag(out, depth, "/attr", &[], ">");
        }
        Ok(())
    }
}

/// A line of XML.
fn tag(out: &mut String, depth: usize, name: &str, attrs: &[(&str, String)], end: &str) {
    out.push_str(&"  ".repeat(depth));
    out.push('<');
    out.push_str(name);
    for (name, value) in attrs {
        out.push_str(&format!(" {name}=\""));
        for c in value.chars() {
            match c {
                '"' => out.push_str("&quot;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '&' => out.push_str("&amp;"),
                // Otherwise it would come back as a space.
                '\n' => out.push_str("&#xA;"),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push_str(end);
    out.push('\n');
}

/// The shortest digits, laid out as nlohmann::json does.
fn float(n: f64) -> Json {
    if !n.is_finite() {
        return Json::Null;
    }
    let scientific = format!("{n:e}");
    let (digits, exponent) = scientific.split_once('e').expect("it has an exponent");
    let exponent: i32 = exponent.parse().expect("a number");
    Json::Number(match exponent {
        -4..15 => format!("{n:?}"),
        _ => format!("{digits}{}", short_exponent(exponent)),
    })
}

pub fn from_json(json: &Json) -> R {
    Ok(match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => match n.parse() {
            Ok(n) => Value::Int(n),
            // What does not fit in 64 bits becomes a float, but Nix has them
            // unsigned first.
            Err(_) if n.parse::<u64>().is_ok() => {
                return Err(Error::new(format!("unsigned json number {n} outside of Nix integer range")));
            }
            Err(_) => Value::Float(n.parse().map_err(|_| Error::new(format!("invalid JSON number {n}")))?),
        },
        Json::String(s) if s.contains('\0') => return Err(null_byte()),
        Json::String(s) => Value::str(s),
        Json::Array(list) => Value::list(list.iter().map(from_json).collect::<R<_>>()?),
        Json::Object(object) => {
            let attr = |(name, v): (&String, &Json)| {
                if name.contains('\0') {
                    return Err(null_byte());
                }
                Ok(Attr { name: Sym::new(name), pos: Pos::NONE, value: from_json(v)? })
            };
            Value::attrs(object.iter().map(attr).collect::<R<_>>()?)
        }
    })
}

pub fn null_byte() -> Box<Error> {
    Error::new("input string cannot be represented as a Nix string, because it contains a null byte")
}
