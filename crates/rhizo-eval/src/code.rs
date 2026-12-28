//! From syntax trees to code: variables become places in frames, names
//! become numbers, and paths absolute.

use crate::value::{FxMap, Sym, Value};
use crate::{Error, Eval, Pos, R};
use rhizo_nix::Span;
use rhizo_nix::ast::{self, AttrName, AttrNameKind, Expr, Kind, Op};

pub enum Code {
    Const(Value),
    /// How many frames up, and the slot there.
    Local(u32, u32),
    /// A name that may be in one of these frames of `with`, innermost first.
    With(Sym, Box<[u32]>, Pos),
    /// `true` if the result is always a string, as in `"${a}"`.
    Concat(Box<[(Code, Pos)]>, bool, Pos),
    Attrs(Box<AttrsCode>),
    List(Box<[Code]>),
    Select(Box<SelectCode>),
    HasAttr(Box<Code>, Box<[Key]>, Pos),
    Lambda(Box<LambdaCode>),
    Call(Box<Code>, Box<[Code]>, Pos),
    Let(Box<AttrsCode>, Box<Code>),
    WithScope(Box<[Code; 2]>, Pos),
    If(Box<[Code; 3]>, Pos),
    Assert(Box<[Code; 2]>, Pos, Box<str>),
    Not(Box<Code>, Pos),
    Neg(Box<Code>, Pos),
    Bin(Op, Box<[Code; 2]>, Pos),
}

pub enum Key {
    Static(Sym),
    Dynamic(Code, Pos),
}

pub struct SelectCode {
    pub from: Code,
    pub path: Box<[(Key, Pos)]>,
    pub default: Option<Code>,
}

/// If `rec` (or of a `let`), a frame has a slot for each of `attrs`, and one
/// for each of `from`.
pub struct AttrsCode {
    pub rec: bool,
    pub attrs: Box<[(Sym, Pos, Binding)]>,
    pub from: Box<[Code]>,
    pub dynamic: Box<[(Code, Code, Pos)]>,
}

pub enum Binding {
    /// In the scope of the set.
    Inner(Code),
    /// `inherit x;`: in the scope around it.
    Outer(Code),
    From(usize),
}

/// The frame of a call has a slot for each formal argument, and then one for
/// the whole argument.
pub struct LambdaCode {
    pub pos: Pos,
    /// The name of the whole argument.
    pub arg: Option<Sym>,
    pub formals: Option<Formals>,
    pub body: Code,
    /// The variable or attribute it was given to first, for messages.
    pub name: Option<Sym>,
}

pub struct Formals {
    /// Sorted by name.
    pub list: Box<[(Sym, Pos, Option<Code>)]>,
    pub ellipsis: bool,
}

pub enum Scope<'s> {
    Vars(FxMap<Sym, u32>, Option<&'s Scope<'s>>),
    With(Option<&'s Scope<'s>>),
}

type Up<'s> = Option<&'s Scope<'s>>;

pub struct Compiler<'c> {
    pub eval: &'c Eval,
    pub src: &'c str,
    /// The directory of the file.
    pub dir: &'c str,
    /// The position of the file's first byte.
    pub start: u32,
}

impl Compiler<'_> {
    fn pos(&self, span: Span) -> Pos {
        Pos(self.start + span.start)
    }

    fn all<'e>(&self, list: impl IntoIterator<Item = &'e Expr>, scope: Up) -> R<Box<[Code]>> {
        list.into_iter().map(|e| self.expr(e, scope)).collect()
    }

    fn pair<const N: usize>(&self, list: [&Expr; N], scope: Up) -> R<Box<[Code; N]>> {
        let list: Vec<Code> = list.into_iter().map(|e| self.expr(e, scope)).collect::<R<_>>()?;
        Ok(Box::new(list.try_into().unwrap_or_else(|_| unreachable!("as many as before"))))
    }

    pub fn expr(&self, e: &Expr, scope: Up) -> R<Code> {
        let pos = self.pos(e.span);
        let boxed = |e| self.expr(e, scope).map(Box::new);
        Ok(match &e.kind {
            Kind::Var(name) => self.var(Sym::new(name), scope, pos)?,
            Kind::Int(n) => Code::Const(Value::Int(*n)),
            Kind::Float(n) => Code::Const(Value::Float(*n)),
            Kind::Str(s) => Code::Const(Value::str(s.as_bytes())),
            Kind::Path(p) => {
                let path = self.path(p);
                Code::Const(Value::path(if path.len() > 1 { path.trim_end_matches('/') } else { &path }))
            }
            Kind::SearchPath(p) => {
                let find = self.var(Sym::new("__findFile"), scope, pos)?;
                let path = self.var(Sym::new("__nixPath"), scope, pos)?;
                Code::Call(Box::new(find), Box::new([path, Code::Const(Value::str(p.as_bytes()))]), pos)
            }
            Kind::Concat { parts, path } => {
                let mut out = Vec::new();
                for (i, part) in parts.iter().enumerate() {
                    let code = match &part.kind {
                        // Its slash at the end stays: `/a/${b}`.
                        Kind::Path(p) if *path && i == 0 => Code::Const(Value::path(self.path(p))),
                        _ => self.expr(part, scope)?,
                    };
                    out.push((code, self.pos(part.span)));
                }
                Code::Concat(out.into(), !path, pos)
            }
            Kind::Attrs(set) => Code::Attrs(Box::new(self.attrs(set, set.rec, scope)?.0)),
            Kind::List(list) => Code::List(self.all(list, scope)?),
            Kind::Select(from, path, default) => {
                let default = default.as_ref().map(|d| self.expr(d, scope)).transpose()?;
                let (from, path) = (self.expr(from, scope)?, self.keys(path, scope)?);
                Code::Select(Box::new(SelectCode { from, path, default }))
            }
            Kind::HasAttr(from, path) => {
                let path = self.keys(path, scope)?.into_vec().into_iter().map(|(k, _)| k).collect();
                Code::HasAttr(boxed(from)?, path, pos)
            }
            Kind::Lambda(l) => Code::Lambda(Box::new(self.lambda(l, None, pos, scope)?)),
            Kind::Call(f, args) => Code::Call(boxed(f)?, self.all(args, scope)?, pos),
            Kind::Let(set, body) => {
                let (set, vars) = self.attrs(set, true, scope)?;
                let body = self.expr(body, Some(&Scope::Vars(vars, scope)))?;
                Code::Let(Box::new(set), Box::new(body))
            }
            Kind::With(set, body) => {
                let codes = [self.expr(set, scope)?, self.expr(body, Some(&Scope::With(scope)))?];
                Code::WithScope(Box::new(codes), self.pos(set.span))
            }
            Kind::If(parts) => Code::If(self.pair(parts.each_ref(), scope)?, self.pos(parts[0].span)),
            Kind::Assert(cond, body) => {
                let text = &self.src[cond.span.start as usize..cond.span.end as usize];
                Code::Assert(self.pair([cond, body], scope)?, self.pos(cond.span), text.into())
            }
            Kind::Not(e) => Code::Not(boxed(e)?, pos),
            Kind::Neg(e) => match self.expr(e, scope)? {
                Code::Const(Value::Int(n)) => Code::Const(Value::Int(-n)),
                e => Code::Neg(Box::new(e), pos),
            },
            Kind::Bin(Op::Add, sides) => {
                let side = |e: &Expr| self.expr(e, scope).map(|code| (code, self.pos(e.span)));
                Code::Concat(Box::new([side(&sides[0])?, side(&sides[1])?]), false, pos)
            }
            Kind::Bin(op, sides) => Code::Bin(*op, self.pair(sides.each_ref(), scope)?, pos),
            Kind::CurPos => Code::Const(self.eval.position(pos)),
            Kind::Typed(_, e) => self.expr(e, scope)?,
        })
    }

    fn var(&self, name: Sym, scope: Up, pos: Pos) -> R<Code> {
        let (mut up, mut here, mut withs) = (0, scope, Vec::new());
        while let Some(scope) = here {
            here = match scope {
                Scope::Vars(vars, out) => {
                    if let Some(slot) = vars.get(&name) {
                        return Ok(Code::Local(up, *slot));
                    }
                    *out
                }
                Scope::With(out) => {
                    withs.push(up);
                    *out
                }
            };
            up += 1;
        }
        if let Some(v) = self.eval.globals().get(&name) {
            return Ok(Code::Const(v.clone()));
        }
        if withs.is_empty() {
            return Err(Error::new(format!("undefined variable '{}'", name.name())).at(pos));
        }
        Ok(Code::With(name, withs.into(), pos))
    }

    /// A path as written, absolute. A slash at its end stays.
    fn path(&self, p: &str) -> String {
        let full = match p.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
            None if p.starts_with('/') => p.to_owned(),
            None => format!("{}/{p}", self.dir),
        };
        let slash = if p.ends_with('/') && p.len() > 1 { "/" } else { "" };
        canonical(&full) + slash
    }

    fn keys(&self, path: &[AttrName], scope: Up) -> R<Box<[(Key, Pos)]>> {
        path.iter()
            .map(|name| {
                let pos = self.pos(name.span);
                Ok(match &name.kind {
                    AttrNameKind::Static(name) => (Key::Static(Sym::new(name)), pos),
                    AttrNameKind::Dynamic(e) => (Key::Dynamic(self.expr(e, scope)?, pos), pos),
                })
            })
            .collect()
    }

    fn attrs(&self, set: &ast::Attrs, rec: bool, scope: Up) -> R<(AttrsCode, FxMap<Sym, u32>)> {
        let mut vars = FxMap::default();
        for (i, name) in set.attrs.keys().enumerate() {
            vars.insert(Sym::new(name), i as u32);
        }
        let own = Scope::Vars(vars, scope);
        let inner = if rec { Some(&own) } else { scope };
        let mut attrs = Vec::new();
        for (name, attr) in &set.attrs {
            let (name, pos) = (Sym::new(name), self.pos(attr.span));
            let binding = match &attr.value {
                ast::Value::Expr(Expr { span, kind: Kind::Lambda(l) }) => {
                    let l = self.lambda(l, Some(name), self.pos(*span), inner)?;
                    Binding::Inner(Code::Lambda(Box::new(l)))
                }
                ast::Value::Expr(e) => Binding::Inner(self.expr(e, inner)?),
                ast::Value::Inherit => Binding::Outer(self.var(name, scope, pos)?),
                ast::Value::InheritFrom(i) => Binding::From(*i),
            };
            attrs.push((name, pos, binding));
        }
        let from = self.all(&set.from, inner)?;
        let mut dynamic = Vec::new();
        for (name, value) in &set.dynamic {
            dynamic.push((self.expr(name, inner)?, self.expr(value, inner)?, self.pos(name.span)));
        }
        if !rec {
            attrs.sort_by_key(|(name, ..)| *name);
        }
        let Scope::Vars(vars, _) = own else { unreachable!() };
        Ok((AttrsCode { rec, attrs: attrs.into(), from, dynamic: dynamic.into() }, vars))
    }

    fn lambda(&self, l: &ast::Lambda, name: Option<Sym>, pos: Pos, scope: Up) -> R<LambdaCode> {
        let mut formals: Vec<_> = l.formals.iter().flat_map(|f| &f.list).collect();
        formals.sort_by_key(|f| Sym::new(&f.name));
        let mut vars = FxMap::default();
        for (i, f) in formals.iter().enumerate() {
            vars.insert(Sym::new(&f.name), i as u32);
        }
        if let Some((arg, _)) = &l.arg {
            vars.insert(Sym::new(arg), formals.len() as u32);
        }
        let inner = Scope::Vars(vars, scope);
        let list = formals
            .iter()
            .map(|f| {
                let default = f.default.as_ref().map(|d| self.expr(d, Some(&inner))).transpose()?;
                Ok((Sym::new(&f.name), self.pos(f.span), default))
            })
            .collect::<R<_>>()?;
        let formals = l.formals.as_ref().map(|f| Formals { list, ellipsis: f.ellipsis });
        let body = self.expr(&l.body, Some(&inner))?;
        Ok(LambdaCode { pos, arg: l.arg.as_ref().map(|(name, _)| Sym::new(name)), formals, body, name })
    }
}

/// An absolute path without `.`, `..` and double slashes.
pub fn canonical(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}
