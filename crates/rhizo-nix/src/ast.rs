//! Syntax trees. They keep what Nix's own keep, so that they can be compared
//! (see `show`), but operators are not rewritten to calls.

use crate::Span;
use std::collections::BTreeMap;
use std::rc::Rc;

pub type Name = Rc<str>;

#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub span: Span,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Var(Name),
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    /// As written: `./a`, `/a`, `a/b` or `~/a`.
    Path(Rc<str>),
    /// `<nixpkgs>`
    SearchPath(Rc<str>),
    /// `"a${b}"`, or a path with interpolations.
    Concat {
        parts: Vec<Expr>,
        path: bool,
    },
    Attrs(Box<Attrs>),
    List(Vec<Expr>),
    /// `from.a.b or default`
    Select(Box<Expr>, Vec<AttrName>, Option<Box<Expr>>),
    /// `from ? a.b`
    HasAttr(Box<Expr>, Vec<AttrName>),
    Lambda(Box<Lambda>),
    Call(Box<Expr>, Vec<Expr>),
    Let(Box<Attrs>, Box<Expr>),
    With(Box<Expr>, Box<Expr>),
    /// Condition, then, else.
    If(Box<[Expr; 3]>),
    Assert(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Bin(Op, Box<[Expr; 2]>),
    CurPos,
    /// An expression with a type comment, by its index in `File::comments`.
    Typed(usize, Box<Expr>),
}

impl Expr {
    /// The expressions directly inside of this one.
    pub fn children(&self) -> Vec<&Expr> {
        fn names(path: &[AttrName]) -> impl Iterator<Item = &Expr> {
            path.iter().filter_map(|name| match &name.kind {
                AttrNameKind::Dynamic(e) => Some(e),
                AttrNameKind::Static(_) => None,
            })
        }
        fn values(set: &Attrs) -> impl Iterator<Item = &Expr> {
            let values = set.attrs.values().filter_map(|a| match &a.value {
                Value::Expr(e) => Some(e),
                _ => None,
            });
            values.chain(&set.from).chain(set.dynamic.iter().flat_map(|(name, value)| [name, value]))
        }
        match &self.kind {
            Kind::Var(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_) | Kind::CurPos => Vec::new(),
            Kind::Path(_) | Kind::SearchPath(_) => Vec::new(),
            Kind::Concat { parts: all, .. } | Kind::List(all) => all.iter().collect(),
            Kind::Attrs(set) => values(set).collect(),
            Kind::Let(set, body) => values(set).chain([&**body]).collect(),
            Kind::Select(from, path, default) => {
                [&**from].into_iter().chain(names(path)).chain(default.as_deref()).collect()
            }
            Kind::HasAttr(from, path) => [&**from].into_iter().chain(names(path)).collect(),
            Kind::Lambda(l) => {
                let formals = l.formals.iter().flat_map(|f| &f.list);
                formals.filter_map(|f| f.default.as_ref()).chain([&l.body]).collect()
            }
            Kind::Call(f, args) => [&**f].into_iter().chain(args).collect(),
            Kind::With(a, b) | Kind::Assert(a, b) => vec![a, b],
            Kind::If(all) => all.iter().collect(),
            Kind::Bin(_, all) => all.iter().collect(),
            Kind::Not(e) | Kind::Neg(e) | Kind::Typed(_, e) => vec![e],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Impl,
    Or,
    And,
    Eq,
    NotEq,
    Less,
    Greater,
    LessEq,
    GreaterEq,
    Update,
    Add,
    Sub,
    Mul,
    Div,
    Concat,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttrName {
    pub span: Span,
    pub kind: AttrNameKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AttrNameKind {
    Static(Name),
    Dynamic(Expr),
}

/// The bindings of `{ }`, `rec { }` or `let`. `a.b = 1; a.c = 2;` has become
/// one nested set.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Attrs {
    pub rec: bool,
    pub attrs: BTreeMap<Name, Attr>,
    /// `e` of each `inherit (e) …`.
    pub from: Vec<Expr>,
    /// Name and value.
    pub dynamic: Vec<(Expr, Expr)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Attr {
    /// Where the name is, for `a.b = …` that of the whole path.
    pub span: Span,
    /// A type comment above it.
    pub comment: Option<usize>,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Expr(Expr),
    /// `inherit a;`: from the scope around the set.
    Inherit,
    /// `inherit (e) a;`: an index into `Attrs::from`.
    InheritFrom(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Lambda {
    /// `x` in `x: …` and `{ … } @ x: …`.
    pub arg: Option<(Name, Span)>,
    pub formals: Option<Formals>,
    pub body: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Formals {
    pub span: Span,
    /// As written.
    pub list: Vec<Formal>,
    pub ellipsis: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Formal {
    pub name: Name,
    pub span: Span,
    pub default: Option<Expr>,
    pub comment: Option<usize>,
}
