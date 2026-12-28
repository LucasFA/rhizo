//! Values, and what they are made of.

use crate::code::{Code, LambdaCode};
use crate::{Eval, Pos, R};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

/// A fast hash for short keys. Keys come from the user's own files, so nobody
/// gains from making them collide.
#[derive(Default)]
pub struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(n.into());
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

pub type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

/// The name of an attribute or variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sym(u32);

#[derive(Default)]
struct Interner {
    names: Vec<&'static str>,
    ids: FxMap<&'static str, u32>,
}

thread_local!(static INTERNER: RefCell<Interner> = RefCell::default());

impl Sym {
    pub fn new(name: &str) -> Sym {
        INTERNER.with_borrow_mut(|i| {
            if let Some(id) = i.ids.get(name) {
                return Sym(*id);
            }
            let name: &'static str = Box::leak(name.into());
            let id = i.names.len() as u32;
            i.names.push(name);
            i.ids.insert(name, id);
            Sym(id)
        })
    }

    pub fn name(self) -> &'static str {
        INTERNER.with_borrow(|i| i.names[self.0 as usize])
    }
}

/// What a string refers to in the store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum CtxElem {
    /// A path in the store.
    Opaque(Rc<str>),
    /// A derivation with everything it needs, as `drvPath` has.
    Deep(Rc<str>),
    /// An output of a derivation.
    Built(Rc<str>, Rc<str>),
}

/// `None` is the usual, empty one.
pub type Ctx = Option<Rc<BTreeSet<CtxElem>>>;

pub fn join(into: &mut Ctx, more: &Ctx) {
    let Some(more) = more else { return };
    match into {
        None => *into = Some(more.clone()),
        Some(have) if Rc::ptr_eq(have, more) || more.is_subset(have) => {}
        Some(have) => Rc::make_mut(have).extend(more.iter().cloned()),
    }
}

/// Bytes, as in Nix, not always UTF-8.
#[derive(Debug)]
pub struct Str {
    pub s: Box<[u8]>,
    pub ctx: Ctx,
}

impl Str {
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.s)
    }
}

#[derive(Clone)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<Str>),
    /// Absolute, without `.` and `..`.
    Path(Rc<String>),
    List(Rc<Vec<Value>>),
    Attrs(Rc<Attrs>),
    Lambda(Rc<Closure>),
    Builtin(&'static Builtin),
    /// A builtin with some of its arguments.
    Partial(Rc<(&'static Builtin, Vec<Value>)>),
    /// Not evaluated yet, or perhaps it is. Never what `Eval::force` gives.
    Thunk(Rc<Thunk>),
}

pub struct Builtin {
    pub name: &'static str,
    pub arity: usize,
    pub run: fn(&Eval, &[Value], Pos) -> R,
}

pub struct Closure {
    pub code: &'static LambdaCode,
    pub env: Env,
}

#[derive(Clone)]
pub struct Attr {
    pub name: Sym,
    pub pos: Pos,
    pub value: Value,
}

/// Sorted by `Sym`, which is not alphabetical.
#[derive(Default)]
pub struct Attrs(Box<[Attr]>);

impl Attr {
    pub fn new(name: &str, value: Value) -> Attr {
        Attr { name: Sym::new(name), pos: Pos::NONE, value }
    }
}

impl Attrs {
    /// Of attributes with different names.
    pub fn new(mut list: Vec<Attr>) -> Attrs {
        list.sort_unstable_by_key(|a| a.name);
        Attrs(list.into())
    }

    /// Of attributes in order already.
    pub fn sorted(list: Vec<Attr>) -> Attrs {
        debug_assert!(list.is_sorted_by(|a, b| a.name < b.name));
        Attrs(list.into())
    }

    pub fn find(&self, name: Sym) -> Option<&Attr> {
        self.0.binary_search_by_key(&name, |a| a.name).ok().map(|i| &self.0[i])
    }

    pub fn get(&self, name: Sym) -> Option<&Value> {
        self.find(name).map(|a| &a.value)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Attr> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// In the order that programs see.
    pub fn by_name(&self) -> Vec<&Attr> {
        INTERNER.with_borrow(|i| {
            let mut all: Vec<_> = self.0.iter().collect();
            all.sort_unstable_by_key(|a| i.names[a.name.0 as usize]);
            all
        })
    }

    /// `self // other`
    pub fn update(&self, other: &Attrs) -> Attrs {
        let mut out = Vec::with_capacity(self.len() + other.len());
        let (mut a, mut b) = (self.0.iter().peekable(), other.0.iter().peekable());
        while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
            if x.name < y.name {
                out.extend(a.next().cloned());
            } else {
                if x.name == y.name {
                    a.next();
                }
                out.extend(b.next().cloned());
            }
        }
        out.extend(a.cloned());
        out.extend(b.cloned());
        Attrs(out.into())
    }
}

/// The variables of a function call, `let`, `rec` or `with`, and those around.
pub type Env = Option<Rc<Frame>>;

pub struct Frame {
    pub slots: Box<[OnceCell<Value>]>,
    pub up: Env,
}

impl Frame {
    pub fn new(slots: usize, up: &Env) -> Rc<Frame> {
        let slots = std::iter::repeat_with(OnceCell::new).take(slots).collect();
        Rc::new(Frame { slots, up: up.clone() })
    }

    /// Each slot is set once, before anything reads it.
    pub fn set(&self, slot: usize, value: Value) {
        let old = self.slots[slot].set(value);
        debug_assert!(old.is_ok());
    }
}

/// The frame `up` levels out.
pub fn frame(env: &Env, up: u32) -> &Frame {
    let mut f = env.as_ref().expect("the compiler counted the scopes");
    for _ in 0..up {
        f = f.up.as_ref().expect("the compiler counted the scopes");
    }
    f
}

pub struct Thunk(Cell<State>);

/// There are millions of these, so they are kept small.
pub enum State {
    Code(&'static Code, Env),
    /// A function and its arguments.
    Call(Box<(Value, [Value; 1])>),
    /// A function, called with a name and a value.
    Named(Box<(Value, Sym, Value)>),
    /// An attribute of a set.
    Attr(Box<(Value, Sym, Pos)>),
    /// Another value, maybe not evaluated.
    Same(Value),
    /// Being evaluated. To need it now is infinite recursion.
    Busy,
    Done(Value),
}

impl Thunk {
    pub fn new(state: State) -> Thunk {
        Thunk(Cell::new(state))
    }

    /// Its value, if it is known.
    pub fn done(&self) -> Option<Value> {
        let state = self.0.replace(State::Busy);
        let value = if let State::Done(v) = &state { Some(v.clone()) } else { None };
        self.0.set(state);
        value
    }

    pub fn start(&self) -> State {
        self.0.replace(State::Busy)
    }

    pub fn finish(&self, state: State) {
        self.0.set(state);
    }
}

impl Value {
    pub fn thunk(state: State) -> Value {
        Value::Thunk(Rc::new(Thunk::new(state)))
    }

    /// `f arg`, when it is needed.
    pub fn call(f: &Value, arg: Value) -> Value {
        Value::thunk(State::Call(Box::new((f.clone(), [arg]))))
    }

    /// `f "name" value`, when it is needed.
    pub fn call_named(f: &Value, name: Sym, value: Value) -> Value {
        Value::thunk(State::Named(Box::new((f.clone(), name, value))))
    }

    pub fn str(s: impl AsRef<[u8]>) -> Value {
        Value::string(s, None)
    }

    pub fn string(s: impl AsRef<[u8]>, ctx: Ctx) -> Value {
        Value::Str(Rc::new(Str { s: s.as_ref().into(), ctx }))
    }

    pub fn path(path: impl Into<String>) -> Value {
        Value::Path(Rc::new(path.into()))
    }

    pub fn list(list: Vec<Value>) -> Value {
        Value::List(Rc::new(list))
    }

    pub fn attrs(list: Vec<Attr>) -> Value {
        Value::Attrs(Rc::new(Attrs::new(list)))
    }

    /// A set from names that are known here.
    pub fn set<const N: usize>(entries: [(&str, Value); N]) -> Value {
        Value::attrs(entries.into_iter().map(|(name, value)| Attr::new(name, value)).collect())
    }

    /// As `builtins.typeOf`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "string",
            Value::Path(_) => "path",
            Value::List(_) => "list",
            Value::Attrs(_) => "set",
            Value::Lambda(_) | Value::Builtin(_) | Value::Partial(_) => "lambda",
            Value::Thunk(_) => "thunk",
        }
    }

    /// As error messages say it.
    pub fn kind(&self) -> String {
        match self {
            Value::Null => "null".into(),
            Value::Bool(_) => "a Boolean".into(),
            Value::Int(_) => "an integer".into(),
            Value::Float(_) => "a float".into(),
            Value::Str(s) if s.ctx.is_some() => "a string with context".into(),
            Value::Str(_) => "a string".into(),
            Value::Path(_) => "a path".into(),
            Value::List(_) => "a list".into(),
            Value::Attrs(_) => "a set".into(),
            Value::Lambda(_) => "a function".into(),
            Value::Builtin(b) => format!("the built-in function '{}'", b.name),
            Value::Partial(p) => format!("the partially applied built-in function '{}'", p.0.name),
            Value::Thunk(_) => "a thunk".into(),
        }
    }
}
