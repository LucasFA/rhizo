//! `builtins`, except what is about files and derivations (`store`) and
//! other formats (`convert`).

use crate::eval::{Coerce, missing};
use crate::regex::Regex;
use crate::store::{self, STORE_DIR, Source, context};
use crate::value::{Attr, Attrs, Builtin, Ctx, CtxElem, FxMap, State, Str, Sym, Value};
use crate::{Error, Eval, Options, Pos, R};
use rhizo_core::flake_ref;
use rhizo_core::hash::{self, Hasher};
use rhizo_core::json::Json;
use rhizo_core::store_path::StorePath;
use rhizo_nix::ast::Op;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::rc::Rc;

/// The one whose behaviour this follows.
const NIX_VERSION: &str = "2.35.4";
const LANG_VERSION: i64 = 6;

type Args<'a> = &'a [Value];

/// Everything is in `builtins`. The names with `__` are also global that way,
/// those with `=` as they are.
static BUILTINS: &[Builtin] = &[
    b("=abort", 1, |e, a, _| {
        let message = format!("evaluation aborted with the following error message: '{}'", e.to_text(&a[0])?);
        Err(Error::with_code("eval.abort", message))
    }),
    b("__add", 2, |e, a, _| e.arithmetic(Op::Add, &e.force(&a[0])?, &e.force(&a[1])?)),
    b("__addDrvOutputDependencies", 1, add_drv_output_dependencies),
    b("__addErrorContext", 2, |e, a, pos| {
        e.force(&a[1]).map_err(|error| match e.to_text(&a[0]) {
            Ok(message) => error.during(pos, || message),
            Err(error) => error,
        })
    }),
    b("__all", 2, |e, a, _| Ok(Value::Bool(!some(e, a, false)?))),
    b("__any", 2, |e, a, _| Ok(Value::Bool(some(e, a, true)?))),
    b("__appendContext", 2, append_context),
    b("__attrNames", 1, |e, a, pos| {
        let set = e.force_attrs(&a[0], pos)?;
        Ok(Value::list(set.by_name().into_iter().map(|a| Value::str(a.name.name())).collect()))
    }),
    b("__attrValues", 1, |e, a, pos| {
        let set = e.force_attrs(&a[0], pos)?;
        Ok(Value::list(set.by_name().into_iter().map(|a| a.value.clone()).collect()))
    }),
    b("=baseNameOf", 1, |e, a, _| {
        let (s, ctx) = string(e, &a[0], false)?;
        let end = if s.len() > 1 && s.ends_with(b"/") { s.len() - 1 } else { s.len() };
        let start = s[..end].iter().rposition(|c| *c == b'/').map_or(0, |i| i + 1);
        Ok(Value::string(&s[start.min(end)..end], ctx))
    }),
    b("__bitAnd", 2, |e, a, _| Ok(Value::Int(e.force_int(&a[0])? & e.force_int(&a[1])?))),
    b("__bitOr", 2, |e, a, _| Ok(Value::Int(e.force_int(&a[0])? | e.force_int(&a[1])?))),
    b("__bitXor", 2, |e, a, _| Ok(Value::Int(e.force_int(&a[0])? ^ e.force_int(&a[1])?))),
    b("=break", 1, |e, a, _| e.force(&a[0])),
    b("__catAttrs", 2, |e, a, pos| {
        let name = e.attr_name(&a[0])?;
        let mut out = Vec::new();
        for set in e.force_list(&a[1])?.iter() {
            out.extend(e.force_attrs(set, pos)?.get(name).cloned());
        }
        Ok(Value::list(out))
    }),
    b("__ceil", 1, |e, a, _| round(e, &a[0], f64::ceil)),
    b("__compareVersions", 2, |e, a, _| {
        let (a, b) = (e.force_plain(&a[0])?, e.force_plain(&a[1])?);
        Ok(Value::Int(compare_versions(&a, &b)))
    }),
    b("__concatLists", 1, |e, a, _| {
        let lists = e.force_list(&a[0])?.iter().map(|l| e.force_list(l)).collect::<R<_>>()?;
        Ok(concat(lists))
    }),
    b("__concatMap", 2, |e, a, pos| {
        let f = e.force_function(&a[0])?;
        let list = e.force_list(&a[1])?;
        let lists = list.iter().map(|v| e.force_list(&e.call(f.clone(), std::slice::from_ref(v), pos)?));
        Ok(concat(lists.collect::<R<_>>()?))
    }),
    b("__concatStringsSep", 2, |e, a, _| {
        let sep = e.force_str(&a[0])?;
        let (mut out, mut ctx) = (Vec::new(), sep.ctx.clone());
        for (i, v) in e.force_list(&a[1])?.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(&sep.s);
            }
            e.coerce(v, Coerce { more: false, copy: true }, &mut out, &mut ctx)?;
        }
        Ok(Value::string(out, ctx))
    }),
    b("__convertHash", 1, |e, a, pos| {
        let set = e.force_attrs(&a[0], pos)?;
        let get = |name: &str| set.get(Sym::new(name)).map(|v| e.force_plain(v)).transpose();
        let need = |name: &str| get(name)?.ok_or_else(|| missing(Sym::new(name), &set));
        let (hash, algo) = (need("hash")?, get("hashAlgo")?);
        let (algo, hash) = store::parse_hash(&hash, algo.as_deref())?;
        Ok(Value::str(store::format_hash(algo, &hash, &need("toHashFormat")?)?))
    }),
    b("__deepSeq", 2, |e, a, _| {
        e.force_deep(&a[0])?;
        e.force(&a[1])
    }),
    b("=derivationStrict", 1, |e, a, _| e.derivation(&a[0])),
    b("=dirOf", 1, |e, a, _| {
        let v = e.force(&a[0])?;
        if let Value::Path(p) = &v {
            let dir = p.rsplit_once('/').map_or("", |(dir, _)| dir);
            return Ok(Value::path(if dir.is_empty() { "/" } else { dir }));
        }
        let (s, ctx) = string(e, &v, false)?;
        let dir: &[u8] = match s.iter().rposition(|c| *c == b'/') {
            None => b".",
            Some(0) => b"/",
            Some(i) => &s[..i],
        };
        Ok(Value::string(dir, ctx))
    }),
    b("__div", 2, |e, a, _| e.arithmetic(Op::Div, &e.force(&a[0])?, &e.force(&a[1])?)),
    b("__elem", 2, |e, a, _| {
        for v in e.force_list(&a[1])?.iter() {
            if e.same(&a[0], v)? {
                return Ok(Value::Bool(true));
            }
        }
        Ok(Value::Bool(false))
    }),
    b("__elemAt", 2, |e, a, _| {
        let (list, n) = (e.force_list(&a[0])?, e.force_int(&a[1])?);
        let v = usize::try_from(n).ok().and_then(|n| list.get(n));
        let error = || format!("'builtins.elemAt' called with index {n} on a list of size {}", list.len());
        e.force(v.ok_or_else(|| Error::new(error()))?)
    }),
    b("=fetchGit", 1, unsupported),
    b("=fetchMercurial", 1, unsupported),
    b("=fetchTarball", 1, |e, a, _| fetch(e, &a[0], true)),
    b("=fetchTree", 1, fetch_tree),
    b("__fetchurl", 1, |e, a, _| fetch(e, &a[0], false)),
    b("__filter", 2, |e, a, pos| {
        let list = e.force_list(&a[1])?;
        if list.is_empty() {
            return Ok(Value::List(list));
        }
        let f = e.force_function(&a[0])?;
        let mut out = Vec::new();
        for v in list.iter() {
            if e.force_bool(&e.call(f.clone(), std::slice::from_ref(v), pos)?)? {
                out.push(v.clone());
            }
        }
        Ok(Value::list(out))
    }),
    b("__filterSource", 2, |e, a, _| {
        let path = e.readable(&a[1])?;
        let filter = e.force_function(&a[0])?;
        let name = path.rsplit('/').next().expect("the last part");
        e.add_source(&path, name, Source { recursive: true, filter: Some(&filter), sha256: None })
    }),
    b("__findFile", 2, |e, a, _| {
        let name = e.force_plain(&a[1])?;
        e.find_file(&a[0], &name)
    }),
    b("__flakeRefToString", 1, |e, a, _| {
        let attrs = e.fetch_attrs(&a[0])?;
        let url = flake_ref::to_url(&attrs);
        url.map(Value::str).ok_or_else(|| Error::new("not the attributes of a flake reference"))
    }),
    b("__floor", 1, |e, a, _| round(e, &a[0], f64::floor)),
    b("__foldl'", 3, |e, a, pos| {
        let f = e.force_function(&a[0])?;
        let mut acc = a[1].clone();
        for v in e.force_list(&a[2])?.iter() {
            acc = e.call(f.clone(), &[acc, v.clone()], pos)?;
        }
        e.force(&acc)
    }),
    b("__fromJSON", 1, |e, a, _| e.from_json(&e.force_plain(&a[0])?)),
    b("=fromTOML", 1, |e, a, _| crate::toml::parse(&e.force_plain(&a[0])?)),
    b("__functionArgs", 1, |e, a, _| match e.force(&a[0])? {
        Value::Lambda(l) => {
            let formals = l.code.formals.iter().flat_map(|f| &f.list);
            let arg = |(name, pos, default): &(Sym, Pos, Option<_>)| Attr {
                name: *name,
                pos: *pos,
                value: Value::Bool(default.is_some()),
            };
            Ok(Value::attrs(formals.map(arg).collect()))
        }
        Value::Builtin(_) | Value::Partial(_) => Ok(Value::attrs(Vec::new())),
        v => Err(Error::new(format!("'functionArgs' requires a function, not {}", e.describe(&v)))),
    }),
    b("__genList", 2, |e, a, _| {
        let n = e.force_int(&a[1])?;
        if n < 0 {
            return Err(Error::new(format!("cannot create list of size {n}")));
        }
        let f = e.force_function(&a[0])?;
        Ok(Value::list((0..n).map(|i| Value::call(&f, Value::Int(i))).collect()))
    }),
    b("__genericClosure", 1, generic_closure),
    b("__getAttr", 2, |e, a, pos| {
        let name = e.attr_name(&a[0])?;
        e.attr(&a[1], name, pos)
    }),
    b("__getContext", 1, get_context),
    b("__getEnv", 1, |e, a, _| {
        let name = e.force_plain(&a[0])?;
        let value = if e.options.pure { None } else { std::env::var(name).ok() };
        Ok(Value::str(value.unwrap_or_default()))
    }),
    b("__getFlake", 1, unsupported),
    b("__groupBy", 2, |e, a, pos| {
        let f = e.force_function(&a[0])?;
        let mut groups: BTreeMap<Sym, Vec<Value>> = BTreeMap::new();
        for v in e.force_list(&a[1])?.iter() {
            let name = e.attr_name(&e.call(f.clone(), std::slice::from_ref(v), pos)?)?;
            groups.entry(name).or_default().push(v.clone());
        }
        let attr = |(name, list)| Attr { name, pos: Pos::NONE, value: Value::list(list) };
        Ok(Value::attrs(groups.into_iter().map(attr).collect()))
    }),
    b("__hasAttr", 2, |e, a, pos| {
        let name = e.attr_name(&a[0])?;
        Ok(Value::Bool(e.force_attrs(&a[1], pos)?.get(name).is_some()))
    }),
    b("__hasContext", 1, |e, a, _| Ok(Value::Bool(e.force_str(&a[0])?.ctx.is_some()))),
    b("__hashFile", 2, |e, a, _| {
        let algo = e.force_plain(&a[0])?;
        digest(&algo, &e.read(&e.readable(&a[1])?)?)
    }),
    b("__hashString", 2, |e, a, _| {
        let algo = e.force_plain(&a[0])?;
        digest(&algo, &e.force_str(&a[1])?.s)
    }),
    b("__head", 1, |e, a, _| {
        let list = e.force_list(&a[0])?;
        e.force(list.first().ok_or_else(|| Error::new("'builtins.head' called on an empty list"))?)
    }),
    b("=import", 1, |e, a, pos| {
        let path = e.readable(&a[0])?;
        if path.ends_with(".drv") && path.starts_with(STORE_DIR) {
            return Err(Error::unsupported("to import a derivation").at(pos));
        }
        e.import(&path).map_err(|e| e.during(pos, || format!("importing {path}")))
    }),
    b("__intersectAttrs", 2, |e, a, pos| {
        let (left, right) = (e.force_attrs(&a[0], pos)?, e.force_attrs(&a[1], pos)?);
        let both: Vec<_> = if left.len() < right.len() {
            left.iter().filter_map(|a| right.find(a.name).cloned()).collect()
        } else {
            right.iter().filter(|a| left.get(a.name).is_some()).cloned().collect()
        };
        Ok(Value::Attrs(Rc::new(Attrs::sorted(both))))
    }),
    b("__isAttrs", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Attrs(_))))),
    b("__isBool", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Bool(_))))),
    b("__isFloat", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Float(_))))),
    b("__isFunction", 1, |e, a, _| Ok(Value::Bool(e.force(&a[0])?.type_name() == "lambda"))),
    b("__isInt", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Int(_))))),
    b("__isList", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::List(_))))),
    b("=isNull", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Null)))),
    b("__isPath", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Path(_))))),
    b("__isString", 1, |e, a, _| Ok(Value::Bool(matches!(e.force(&a[0])?, Value::Str(_))))),
    b("__length", 1, |e, a, _| Ok(Value::Int(e.force_list(&a[0])?.len() as i64))),
    b("__lessThan", 2, |e, a, _| Ok(Value::Bool(e.less(&a[0], &a[1])?))),
    b("__listToAttrs", 1, |e, a, pos| {
        let mut out: Vec<Attr> = Vec::new();
        for pair in e.force_list(&a[0])?.iter() {
            let pair = e.force_attrs(pair, pos)?;
            let name = pair.get(e.names.name).ok_or_else(|| missing(e.names.name, &pair))?;
            // `value` is only looked at if it is used.
            out.push(Attr { name: e.attr_name(name)?, pos: Pos::NONE, value: Value::Attrs(pair) });
        }
        // The first of those with the same name.
        out.sort_by_key(|a| a.name);
        out.dedup_by_key(|a| a.name);
        for a in &mut out {
            let Value::Attrs(pair) = &a.value else { unreachable!() };
            let value = pair.find(e.names.value).ok_or_else(|| missing(e.names.value, pair))?;
            (a.pos, a.value) = (value.pos, value.value.clone());
        }
        Ok(Value::Attrs(Rc::new(Attrs::sorted(out))))
    }),
    b("=map", 2, |e, a, _| {
        let list = e.force_list(&a[1])?;
        if list.is_empty() {
            return Ok(Value::List(list));
        }
        let f = e.force_function(&a[0])?;
        Ok(Value::list(list.iter().map(|v| Value::call(&f, v.clone())).collect()))
    }),
    b("__mapAttrs", 2, |e, a, pos| {
        let set = e.force_attrs(&a[1], pos)?;
        let attr = |x: &Attr| Attr { value: Value::call_named(&a[0], x.name, x.value.clone()), ..x.clone() };
        Ok(Value::Attrs(Rc::new(Attrs::sorted(set.iter().map(attr).collect()))))
    }),
    b("__match", 2, |e, a, _| {
        let regex = e.regex(&a[0])?;
        let text = e.force_str(&a[1])?;
        Ok(regex.matches(&text.s).map_or(Value::Null, groups))
    }),
    b("__mul", 2, |e, a, _| e.arithmetic(Op::Mul, &e.force(&a[0])?, &e.force(&a[1])?)),
    b("__parseDrvName", 1, |e, a, _| {
        let name = e.force_plain(&a[0])?;
        let bytes = name.as_bytes();
        let dash = bytes.windows(2).position(|w| w[0] == b'-' && !w[1].is_ascii_alphabetic());
        let (name, version) = dash.map_or((&*name, ""), |i| (&name[..i], &name[i + 1..]));
        Ok(Value::set([("name", Value::str(name)), ("version", Value::str(version))]))
    }),
    b("__parseFlakeRef", 1, |e, a, _| {
        let url = e.force_plain(&a[0])?;
        if flake_ref::is_relative(&url) {
            return Err(Error::new(format!("flake reference {url:?} is not an absolute path")));
        }
        crate::convert::from_json(&Json::Object(flake_ref::parse(&url, true).map_err(Error::new)?))
    }),
    b("__partition", 2, |e, a, pos| {
        let f = e.force_function(&a[0])?;
        let (mut right, mut wrong) = (Vec::new(), Vec::new());
        for v in e.force_list(&a[1])?.iter() {
            e.force(v)?;
            let yes = e.force_bool(&e.call(f.clone(), std::slice::from_ref(v), pos)?)?;
            if yes { &mut right } else { &mut wrong }.push(v.clone());
        }
        Ok(Value::set([("right", Value::list(right)), ("wrong", Value::list(wrong))]))
    }),
    b("__path", 1, |e, a, pos| {
        let (mut path, mut name, mut filter, mut recursive, mut sha256) = (None, None, None, true, None);
        for a in e.force_attrs(&a[0], pos)?.iter() {
            match a.name.name() {
                "path" => path = Some(e.readable(&a.value)?),
                "name" => name = Some(e.force_plain(&a.value)?),
                "filter" => filter = Some(e.force_function(&a.value)?),
                "recursive" => recursive = e.force_bool(&a.value)?,
                "sha256" => sha256 = Some(store::parse_hash(&e.force_plain(&a.value)?, Some("sha256"))?.1),
                other => {
                    return Err(Error::new(format!("unsupported argument '{other}' to 'builtins.path'")));
                }
            }
        }
        let missing =
            || Error::new("missing required 'path' attribute in the first argument to 'builtins.path'");
        let path = path.ok_or_else(missing)?;
        let base = path.rsplit('/').next().expect("the last part");
        let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| base.to_owned());
        e.add_source(&path, &name, Source { recursive, filter: filter.as_ref(), sha256 })
    }),
    b("__pathExists", 1, |e, a, _| {
        let v = e.force(&a[0])?;
        let is_dir = matches!(&v, Value::Str(s) if s.s.ends_with(b"/") || s.s.ends_with(b"/."));
        let path = e.readable(&v)?;
        let found = if is_dir { e.target(&path) } else { e.real(&path) };
        let Ok(real) = found else { return Ok(Value::Bool(false)) };
        let exists = if is_dir {
            std::fs::metadata(real).is_ok_and(|m| m.is_dir())
        } else {
            std::fs::symlink_metadata(real).is_ok()
        };
        Ok(Value::Bool(exists || !is_dir && e.is_text(&path)))
    }),
    b("=placeholder", 1, |e, a, _| Ok(Value::str(store::placeholder(&e.force_plain(&a[0])?)))),
    b("__readDir", 1, |e, a, _| {
        let path = e.readable(&a[0])?;
        let failed = |error| Error::new(format!("cannot read directory {path}: {error}"));
        let mut out = Vec::new();
        for entry in std::fs::read_dir(e.target(&path)?).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            out.push(Attr {
                name: Sym::new(&entry.file_name().to_string_lossy()),
                pos: Pos::NONE,
                value: Value::str(store::file_type(entry.file_type().map_err(failed)?)),
            });
        }
        Ok(Value::attrs(out))
    }),
    b("__readFile", 1, |e, a, _| {
        let path = e.readable(&a[0])?;
        let text = e.read(&path)?;
        if text.contains(&0) {
            let message = format!("the contents of the file '{path}' cannot be represented as a Nix string");
            return Err(Error::new(message));
        }
        let ctx = e.references(&path, &text)?;
        Ok(Value::string(text, ctx))
    }),
    b("__readFileType", 1, |e, a, _| {
        let path = e.readable(&a[0])?;
        let meta = std::fs::symlink_metadata(e.real(&path)?);
        let meta = meta.map_err(|_| Error::new(format!("path '{path}' does not exist")))?;
        Ok(Value::str(store::file_type(meta.file_type())))
    }),
    b("=removeAttrs", 2, |e, a, pos| {
        let set = e.force_attrs(&a[0], pos)?;
        let names = e.force_list(&a[1])?;
        let names: BTreeSet<_> = names.iter().map(|n| e.attr_name(n)).collect::<R<_>>()?;
        let kept = set.iter().filter(|a| !names.contains(&a.name)).cloned().collect();
        Ok(Value::Attrs(Rc::new(Attrs::sorted(kept))))
    }),
    b("__replaceStrings", 3, replace_strings),
    b("=scopedImport", 2, |e, a, pos| {
        let scope = e.force_attrs(&a[0], pos)?;
        let path = e.readable(&a[1])?;
        e.scoped_import(&scope, &path)
    }),
    b("__seq", 2, |e, a, _| {
        e.force(&a[0])?;
        e.force(&a[1])
    }),
    b("__sort", 2, |e, a, pos| {
        let list = e.force_list(&a[1])?;
        if list.is_empty() {
            return Ok(Value::List(list));
        }
        let f = e.force_function(&a[0])?;
        for v in list.iter() {
            e.force(v)?;
        }
        let plain = matches!(f, Value::Builtin(b) if b.name == "__lessThan");
        let less = |a: &Value, b: &Value| match plain {
            true => e.less(a, b),
            false => e.force_bool(&e.call(f.clone(), &[a.clone(), b.clone()], pos)?),
        };
        Ok(Value::list(sort(list.to_vec(), &less)?))
    }),
    b("__split", 2, |e, a, _| {
        let regex = e.regex(&a[0])?;
        let text = e.force_str(&a[1])?;
        let found = regex.find_all(&text.s);
        if found.is_empty() {
            return Ok(Value::list(vec![Value::Str(text)]));
        }
        let (mut out, mut last) = (Vec::new(), 0);
        for found in found {
            let (from, to) = found[0].expect("the whole match");
            out.push(Value::str(&text.s[last..from]));
            out.push(groups(found[1..].iter().map(|g| g.map(|(from, to)| &text.s[from..to])).collect()));
            last = to;
        }
        out.push(Value::str(&text.s[last..]));
        Ok(Value::list(out))
    }),
    b("__splitVersion", 1, |e, a, _| {
        let version = e.force_plain(&a[0])?;
        let mut rest = version.as_str();
        let parts = std::iter::from_fn(|| Some(component(&mut rest)).filter(|c| !c.is_empty()));
        Ok(Value::list(parts.map(Value::str).collect()))
    }),
    b("__storePath", 1, |e, a, pos| {
        if e.options.pure {
            return Err(Error::new("'builtins.storePath' is not allowed in pure evaluation mode").at(pos));
        }
        let mut ctx = None;
        let mut path = e.to_path(&a[0], &mut ctx)?;
        if StorePath::parse(&path).is_err()
            && let Ok(real) = std::fs::canonicalize(&path)
        {
            path = real.to_string_lossy().into_owned();
        }
        let object = path.strip_prefix("/nix/store/").and_then(|p| p.split('/').next());
        let object = object.and_then(|o| StorePath::from_base_name(o).ok());
        let object = object.ok_or_else(|| Error::new(format!("path '{path}' is not in the Nix store")))?;
        crate::value::join(&mut ctx, &context(CtxElem::Opaque(object.to_string().into())));
        Ok(Value::string(path, ctx))
    }),
    b("__stringLength", 1, |e, a, _| Ok(Value::Int(string(e, &a[0], true)?.0.len() as i64))),
    b("__sub", 2, |e, a, _| e.arithmetic(Op::Sub, &e.force(&a[0])?, &e.force(&a[1])?)),
    b("__substring", 3, |e, a, _| {
        let (start, len) = (e.force_int(&a[0])?, e.force_int(&a[1])?);
        let start =
            usize::try_from(start).map_err(|_| Error::new("negative start position in 'substring'"))?;
        if len == 0
            && let Value::Str(s) = e.force(&a[2])?
        {
            return Ok(Value::string("", s.ctx.clone()));
        }
        let (s, ctx) = string(e, &a[2], true)?;
        let start = start.min(s.len());
        // A negative length means up to the end.
        let end = usize::try_from(len).map_or(s.len(), |len| start.saturating_add(len).min(s.len()));
        Ok(Value::string(&s[start..end], ctx))
    }),
    b("__tail", 1, |e, a, _| match &e.force_list(&a[0])?[..] {
        [] => Err(Error::new("'builtins.tail' called on an empty list")),
        [_, rest @ ..] => Ok(Value::list(rest.to_vec())),
    }),
    b("=throw", 1, |e, a, _| Err(Error::with_code("eval.throw", e.to_text(&a[0])?))),
    b("__toFile", 2, |e, a, _| e.add_text(&e.force_plain(&a[0])?, &e.force_str(&a[1])?)),
    b("__toJSON", 1, |e, a, _| {
        let mut ctx = None;
        let json = e.to_json(&a[0], &mut ctx)?.dump();
        Ok(Value::string(json, ctx))
    }),
    b("__toPath", 1, |e, a, _| {
        let mut ctx = None;
        let path = e.to_path(&a[0], &mut ctx)?;
        Ok(Value::string(path, ctx))
    }),
    b("=toString", 1, |e, a, _| {
        let (mut out, mut ctx) = (Vec::new(), None);
        e.coerce(&a[0], Coerce { more: true, copy: false }, &mut out, &mut ctx)?;
        Ok(Value::string(out, ctx))
    }),
    b("__toXML", 1, |e, a, _| {
        let mut ctx = None;
        let xml = e.to_xml(&a[0], &mut ctx)?;
        Ok(Value::string(xml, ctx))
    }),
    b("__trace", 2, |e, a, _| {
        say(e, "trace", &a[0])?;
        e.force(&a[1])
    }),
    b("__traceVerbose", 2, |e, a, _| e.force(&a[1])),
    b("__tryEval", 1, |e, a, _| {
        let (value, success) = match e.force(&a[0]) {
            Ok(_) => (a[0].clone(), true),
            Err(error) if error.is_catchable() => (Value::Bool(false), false),
            Err(error) => return Err(error),
        };
        Ok(Value::set([("value", value), ("success", Value::Bool(success))]))
    }),
    b("__typeOf", 1, |e, a, _| Ok(Value::str(e.force(&a[0])?.type_name()))),
    b("__unsafeDiscardOutputDependency", 1, |e, a, _| {
        let (s, ctx) = string(e, &a[0], true)?;
        let plain = |elem: &CtxElem| match elem {
            CtxElem::Deep(path) => CtxElem::Opaque(path.clone()),
            elem => elem.clone(),
        };
        Ok(Value::string(s, ctx.map(|ctx| Rc::new(ctx.iter().map(plain).collect()))))
    }),
    b("__unsafeDiscardStringContext", 1, |e, a, _| Ok(Value::str(string(e, &a[0], true)?.0))),
    b("__unsafeGetAttrPos", 2, |e, a, pos| {
        let name = e.attr_name(&a[0])?;
        let set = e.force_attrs(&a[1], pos)?;
        Ok(set.find(name).map_or(Value::Null, |a| e.position(a.pos)))
    }),
    b("__warn", 2, |e, a, _| {
        e.force_str(&a[0])?;
        say(e, "evaluation warning", &a[0])?;
        e.force(&a[1])
    }),
    b("__zipAttrsWith", 2, |e, a, _| {
        let mut all: BTreeMap<Sym, Vec<Value>> = BTreeMap::new();
        let f = e.force_function(&a[0])?;
        for set in e.force_list(&a[1])?.iter() {
            for a in e.force_attrs(set, Pos::NONE)?.iter() {
                all.entry(a.name).or_default().push(a.value.clone());
            }
        }
        let attr = |(name, values): (Sym, _)| Attr {
            name,
            pos: Pos::NONE,
            value: Value::call_named(&f, name, Value::list(values)),
        };
        Ok(Value::attrs(all.into_iter().map(attr).collect()))
    }),
];

/// `builtins.fetchTree`
pub static FETCH_TREE: Builtin = b("=fetchTree", 1, fetch_tree);

/// Evaluates one of the files that belong to the evaluator.
static OWN_SOURCE: Builtin = b("own source", 1, |e, a, _| e.eval_str(&e.force_plain(&a[0])?, "/"));

const fn b(name: &'static str, arity: usize, run: fn(&Eval, Args, Pos) -> R) -> Builtin {
    Builtin { name, arity, run }
}

/// The variables that every file sees.
pub fn globals(options: &Options) -> FxMap<Sym, Value> {
    let mut all = Vec::new();
    let mut globals = FxMap::default();
    let mut add = |name: &str, value: Value| {
        // `__add` is `builtins.add`; `=map` is `map` in both.
        let plain = name.trim_start_matches(['_', '=']);
        globals.insert(Sym::new(name.trim_start_matches('=')), value.clone());
        all.push(Attr { name: Sym::new(plain), pos: Pos::NONE, value });
    };
    for builtin in BUILTINS {
        add(builtin.name, Value::Builtin(builtin));
    }
    let source = Value::str(include_str!("derivation.nix"));
    add("=derivation", Value::call(&Value::Builtin(&OWN_SOURCE), source));
    add("=true", Value::Bool(true));
    add("=false", Value::Bool(false));
    add("=null", Value::Null);
    add("__langVersion", Value::Int(LANG_VERSION));
    add("__nixVersion", Value::str(NIX_VERSION));
    add("__storeDir", Value::str(STORE_DIR));
    let entry = |(prefix, path): &(String, String)| {
        Value::set([("path", Value::str(path)), ("prefix", Value::str(prefix))])
    };
    add("__nixPath", Value::list(options.nix_path.iter().map(entry).collect()));
    if !options.pure {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        add("__currentTime", Value::Int(now.map_or(0, |t| t.as_secs() as i64)));
        add("__currentSystem", Value::str(&options.system));
    }
    // It has itself.
    let this = Rc::new(crate::value::Thunk::new(State::Busy));
    all.push(Attr { name: Sym::new("builtins"), pos: Pos::NONE, value: Value::Thunk(this.clone()) });
    let builtins = Value::attrs(all);
    this.finish(State::Done(builtins.clone()));
    globals.insert(Sym::new("builtins"), builtins);
    globals
}

fn fetch_tree(e: &Eval, a: Args, _: Pos) -> R {
    e.fetch_tree(&a[0])
}

fn unsupported(_: &Eval, _: Args, _: Pos) -> R {
    Err(Error::unsupported("to fetch, or to read flakes, during evaluation"))
}

/// The string for `v`, which may be a path or a set with `outPath`.
fn string(e: &Eval, v: &Value, copy: bool) -> R<(Vec<u8>, Ctx)> {
    let (mut out, mut ctx) = (Vec::new(), None);
    e.coerce(v, Coerce { more: false, copy }, &mut out, &mut ctx)?;
    Ok((out, ctx))
}

fn say(e: &Eval, what: &str, v: &Value) -> R<()> {
    let v = e.force(v)?;
    let text = match &v {
        Value::Str(s) => s.text().into_owned(),
        v => e.show(v),
    };
    eprintln!("{what}: {text}");
    Ok(())
}

/// Whether the function gives `wanted` for some element.
fn some(e: &Eval, a: Args, wanted: bool) -> R<bool> {
    let f = e.force_function(&a[0])?;
    for v in e.force_list(&a[1])?.iter() {
        if e.force_bool(&e.call(f.clone(), std::slice::from_ref(v), Pos::NONE)?)? == wanted {
            return Ok(true);
        }
    }
    Ok(false)
}

fn concat(lists: Vec<Rc<Vec<Value>>>) -> Value {
    let mut full = lists.iter().filter(|l| !l.is_empty());
    match (full.next(), full.next()) {
        (None, _) => Value::list(Vec::new()),
        (Some(only), None) => Value::List(only.clone()),
        _ => Value::list(lists.iter().flat_map(|l| l.iter().cloned()).collect()),
    }
}

fn round(e: &Eval, v: &Value, how: fn(f64) -> f64) -> R {
    match e.force(v)? {
        // Nix goes through a float and refuses what that would change.
        Value::Int(n) if n as f64 as i128 == i128::from(n) => Ok(Value::Int(n)),
        Value::Float(n) if (-(2f64.powi(63))..2f64.powi(63)).contains(&how(n)) => {
            Ok(Value::Int(how(n) as i64))
        }
        v @ (Value::Int(_) | Value::Float(_)) => {
            Err(Error::new(format!("{} is not in the range that can be rounded", e.show(&v))))
        }
        v => Err(e.expected("a float", &v)),
    }
}

fn digest(algo: &str, data: &[u8]) -> R {
    let unknown = || Error::new(format!("unknown hash algorithm '{algo}'"));
    let mut hasher = Hasher::new(algo).ok_or_else(unknown)?;
    hasher.write_all(data).expect("hashing cannot fail");
    Ok(Value::str(hash::hex(&hasher.finish())))
}

/// `fetchurl` and `fetchTarball`. Nothing is downloaded: with a hash, the
/// path is known, and what it has is read if it is there.
fn fetch(e: &Eval, arg: &Value, unpack: bool) -> R {
    let Value::Attrs(set) = e.force(arg)? else {
        return Err(Error::unsupported("to fetch without a hash"));
    };
    let get = |name: &str| set.get(Sym::new(name)).map(|v| e.force_plain(v)).transpose();
    let url = get("url")?.ok_or_else(|| missing(Sym::new("url"), &set))?;
    let sha256 = get("sha256")?.ok_or_else(|| Error::unsupported("to fetch without a hash"))?;
    let base = if unpack { "source" } else { url.rsplit('/').next().expect("the last part") };
    let name = get("name")?.unwrap_or_else(|| base.to_owned());
    let hash = store::parse_hash(&sha256, Some("sha256"))?.1;
    store::fixed(&name, unpack, &hash)
}

fn groups(groups: Vec<Option<&[u8]>>) -> Value {
    Value::list(groups.into_iter().map(|g| g.map_or(Value::Null, Value::str)).collect())
}

/// Stable, and fine with a `less` that is not an order.
fn sort(mut list: Vec<Value>, less: &impl Fn(&Value, &Value) -> R<bool>) -> R<Vec<Value>> {
    if list.len() < 2 {
        return Ok(list);
    }
    let right = sort(list.split_off(list.len() / 2), less)?;
    let left = sort(list, less)?;
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
    while let (Some(l), Some(r)) = (left.peek(), right.peek()) {
        out.extend(if less(r, l)? { right.next() } else { left.next() });
    }
    out.extend(left);
    out.extend(right);
    Ok(out)
}

fn generic_closure(e: &Eval, a: Args, pos: Pos) -> R {
    let set = e.force_attrs(&a[0], pos)?;
    let get = |name: &str| set.get(Sym::new(name)).ok_or_else(|| missing(Sym::new(name), &set));
    let start = e.force_list(get("startSet")?)?;
    if start.is_empty() {
        return Ok(Value::List(start));
    }
    let operator = e.force_function(get("operator")?)?;
    let mut todo: std::collections::VecDeque<_> = start.iter().cloned().collect();
    let mut out = Vec::new();
    // Sorted.
    let mut keys: Vec<Value> = Vec::new();
    while let Some(v) = todo.pop_front() {
        let element = e.force_attrs(&v, pos)?;
        let key = e.force(element.get(e.names.key).ok_or_else(|| missing(e.names.key, &element))?)?;
        let (mut from, mut to) = (0, keys.len());
        while from < to {
            let middle = usize::midpoint(from, to);
            if e.less(&keys[middle], &key)? { from = middle + 1 } else { to = middle }
        }
        if let Some(next) = keys.get(from)
            && !e.less(&key, next)?
        {
            continue;
        }
        keys.insert(from, key);
        out.push(v.clone());
        for new in e.force_list(&e.call(operator.clone(), &[v], pos)?)?.iter() {
            e.force(new)?;
            todo.push_back(new.clone());
        }
    }
    Ok(Value::list(out))
}

fn replace_strings(e: &Eval, a: Args, _: Pos) -> R {
    let (from, to) = (e.force_list(&a[0])?, e.force_list(&a[1])?);
    if from.len() != to.len() {
        let message = "'from' and 'to' arguments passed to builtins.replaceStrings have different lengths";
        return Err(Error::new(message));
    }
    let from: Vec<Rc<Str>> = from.iter().map(|s| e.force_str(s)).collect::<R<_>>()?;
    // Those that are not used are not evaluated.
    let mut replacements: Vec<Option<Rc<Str>>> = vec![None; from.len()];
    let text = e.force_str(&a[2])?;
    let (mut out, mut ctx) = (Vec::with_capacity(text.s.len()), text.ctx.clone());
    let mut at = 0;
    // Up to the end, where an empty string can still match.
    while at <= text.s.len() {
        let rest = &text.s[at..];
        let mut skip = 0;
        if let Some(i) = from.iter().position(|f| rest.starts_with(&f.s)) {
            if replacements[i].is_none() {
                let new = e.force_str(&to[i])?;
                crate::value::join(&mut ctx, &new.ctx);
                replacements[i] = Some(new);
            }
            out.extend_from_slice(&replacements[i].as_ref().expect("just set").s);
            skip = from[i].s.len();
        }
        if skip == 0 {
            out.extend(rest.first());
            skip = 1;
        }
        at += skip;
    }
    Ok(Value::string(out, ctx))
}

/// Takes the next part of a version: digits, or anything else up to a dot,
/// dash or digit.
fn component<'v>(rest: &mut &'v str) -> &'v str {
    let s = rest.trim_start_matches(['.', '-']);
    let digits = s.starts_with(|c: char| c.is_ascii_digit());
    let end = s.find(|c: char| c.is_ascii_digit() != digits || c == '.' || c == '-').unwrap_or(s.len());
    let (part, after) = s.split_at(end);
    *rest = after;
    part
}

fn compare_versions(a: &str, b: &str) -> i64 {
    fn less(a: &str, b: &str) -> bool {
        let (n, m) = (a.parse::<i32>().ok(), b.parse::<i32>().ok());
        match (n, m) {
            (Some(n), Some(m)) => n < m,
            _ if a.is_empty() && m.is_some() || a == "pre" && b != "pre" => true,
            _ if b == "pre" => false,
            // `2.3a` is older than `2.3.1`.
            (_, Some(_)) => true,
            (Some(_), _) => false,
            _ => a < b,
        }
    }
    let (mut a, mut b) = (a, b);
    while !a.is_empty() || !b.is_empty() {
        let (x, y) = (component(&mut a), component(&mut b));
        if less(x, y) {
            return -1;
        }
        if less(y, x) {
            return 1;
        }
    }
    0
}

fn add_drv_output_dependencies(e: &Eval, a: Args, _: Pos) -> R {
    let (s, ctx) = string(e, &a[0], true)?;
    let text = String::from_utf8_lossy(&s).into_owned();
    let elems: Vec<_> = ctx.iter().flat_map(|c| c.iter()).collect();
    let [elem] = &elems[..] else {
        let message =
            format!("context of string '{text}' must have exactly one element, but has {}", elems.len());
        return Err(Error::new(message));
    };
    match elem {
        CtxElem::Opaque(path) | CtxElem::Deep(path) if path.ends_with(".drv") => {
            Ok(Value::string(s, context(CtxElem::Deep(path.clone()))))
        }
        CtxElem::Built(_, output) => Err(Error::new(format!(
            "`addDrvOutputDependencies` can only act on derivations, not on a derivation output such as '{output}'"
        ))),
        CtxElem::Opaque(path) | CtxElem::Deep(path) => {
            Err(Error::new(format!("path '{path}' is not a derivation")))
        }
    }
}

fn get_context(e: &Eval, a: Args, _: Pos) -> R {
    /// Flags, and names of outputs.
    type About<'a> = (Vec<(&'a str, Value)>, Vec<Value>);
    let mut all: BTreeMap<Rc<str>, About> = BTreeMap::new();
    let s = e.force_str(&a[0])?;
    for elem in s.ctx.iter().flat_map(|c| c.iter()) {
        let (CtxElem::Opaque(path) | CtxElem::Deep(path) | CtxElem::Built(path, _)) = elem;
        let (flags, outputs) = all.entry(path.clone()).or_default();
        match elem {
            CtxElem::Opaque(_) => flags.push(("path", Value::Bool(true))),
            CtxElem::Deep(_) => flags.push(("allOutputs", Value::Bool(true))),
            CtxElem::Built(_, output) => outputs.push(Value::str(&**output)),
        }
    }
    let attr = |name: &str, value| Attr { name: Sym::new(name), pos: Pos::NONE, value };
    let entry = |(path, (mut about, outputs)): (Rc<str>, (Vec<_>, Vec<_>))| {
        if !outputs.is_empty() {
            about.push(("outputs", Value::list(outputs)));
        }
        attr(&path, Value::attrs(about.into_iter().map(|(name, v)| attr(name, v)).collect()))
    };
    Ok(Value::attrs(all.into_iter().map(entry).collect()))
}

fn append_context(e: &Eval, a: Args, pos: Pos) -> R {
    let s = e.force_str(&a[0])?;
    let mut ctx = s.ctx.as_deref().cloned().unwrap_or_default();
    for a in e.force_attrs(&a[1], pos)?.iter() {
        let path: Rc<str> = a.name.name().into();
        if StorePath::parse(&path).is_err() {
            return Err(Error::new(format!("context key '{path}' is not a store path")).at(a.pos));
        }
        let about = e.force_attrs(&a.value, a.pos)?;
        let flag = |name| about.get(Sym::new(name)).map_or(Ok(false), |v| e.force_bool(v));
        let outputs = match about.get(Sym::new("outputs")) {
            Some(list) => e.force_list(list)?,
            None => Rc::default(),
        };
        if flag("path")? {
            ctx.insert(CtxElem::Opaque(path.clone()));
        }
        let all = flag("allOutputs")?;
        if (all || !outputs.is_empty()) && !path.ends_with(".drv") {
            let message = format!("tried to add the context of outputs of {path}, which is not a derivation");
            return Err(Error::new(message).at(a.pos));
        }
        if all {
            ctx.insert(CtxElem::Deep(path.clone()));
        }
        for output in outputs.iter() {
            ctx.insert(CtxElem::Built(path.clone(), e.force_plain(output)?.into()));
        }
    }
    Ok(Value::string(&s.s, (!ctx.is_empty()).then(|| Rc::new(ctx))))
}

impl Eval {
    /// A set with `file`, `line` and `column`, or `null`.
    pub fn position(&self, pos: Pos) -> Value {
        match self.locate(pos) {
            Some((file, line, column)) if file.starts_with('/') => Value::set([
                ("file", Value::str(&*file)),
                ("line", Value::Int(line as i64)),
                ("column", Value::Int(column as i64)),
            ]),
            _ => Value::Null,
        }
    }

    fn regex(&self, pattern: &Value) -> R<Rc<Regex>> {
        let pattern = self.force_plain(pattern)?;
        if let Some(regex) = self.regexes.borrow().get(&pattern) {
            return Ok(regex.clone());
        }
        let invalid = || Error::new(format!("invalid regular expression '{pattern}'"));
        let regex = Rc::new(Regex::new(&pattern).ok_or_else(invalid)?);
        self.regexes.borrow_mut().insert(pattern, regex.clone());
        Ok(regex)
    }
}

pub type Regexes = HashMap<String, Rc<Regex>>;
