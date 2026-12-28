//! Evaluation. Everything here follows `eval.cc` of Nix, also in what is
//! evaluated when, since programs can tell.

use crate::code::{AttrsCode, Binding, Code, Key, LambdaCode, SelectCode, canonical};
use crate::value::{Attr, Attrs, Closure, Ctx, CtxElem, Env, Frame, State, Sym, Thunk, Value, frame, join};
use crate::{Error, Eval, Pos, R};
use rhizo_nix::ast::Op;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::rc::Rc;

/// As Nix's `max-call-depth`.
const MAX_DEPTH: u32 = 10_000;

macro_rules! names {
    ($($field:ident $(= $name:literal)?),* $(,)?) => {
        /// Names that the evaluator looks for.
        pub struct Names { $(pub $field: Sym),* }

        impl Names {
            pub fn new() -> Names {
                Names { $($field: Sym::new(names!(@ $field $($name)?))),* }
            }
        }
    };
    (@ $field:ident $name:literal) => { $name };
    (@ $field:ident) => { stringify!($field) };
}

names! {
    functor = "__functor",
    overrides = "__overrides",
    to_string = "__toString",
    out_path = "outPath",
    type_ = "type",
    name,
    value,
    key,
    path,
    prefix,
}

/// How to make a string of something else.
#[derive(Clone, Copy)]
pub struct Coerce {
    /// Also numbers, Booleans, `null` and lists.
    pub more: bool,
    /// Paths become paths in the store.
    pub copy: bool,
}

impl Eval {
    pub fn eval(&self, code: &'static Code, env: &Env) -> R {
        match code {
            Code::Const(v) => self.force(v),
            Code::Local(up, slot) => {
                self.force(frame(env, *up).slots[*slot as usize].get().expect("set before it is read"))
            }
            Code::With(name, frames, pos) => {
                for up in frames {
                    let set = frame(env, *up).slots[0].get().expect("set before it is read");
                    if let Some(v) = self.force_attrs(set, *pos)?.get(*name) {
                        return self.force(v).map_err(|e| e.at(*pos));
                    }
                }
                Err(Error::new(format!("undefined variable '{}'", name.name())).at(*pos))
            }
            Code::Concat(parts, string, pos) => self.concat(parts, *string, *pos, env),
            Code::Attrs(set) => Ok(Value::Attrs(Rc::new(self.attrs(set, env)?.0))),
            Code::List(list) => Ok(Value::list(list.iter().map(|c| self.delay(c, env)).collect())),
            Code::Select(select) => self.select(select, env),
            Code::HasAttr(from, path, pos) => {
                let mut v = self.eval(from, env)?;
                for key in path {
                    v = self.force(&v).map_err(|e| e.at(*pos))?;
                    let name = self.key(key, env)?;
                    let Value::Attrs(set) = &v else { return Ok(Value::Bool(false)) };
                    let Some(next) = set.get(name).cloned() else { return Ok(Value::Bool(false)) };
                    v = next;
                }
                Ok(Value::Bool(true))
            }
            Code::Lambda(code) => Ok(Value::Lambda(Rc::new(Closure { code, env: env.clone() }))),
            Code::Call(f, args, pos) => {
                let f = self.eval(f, env)?;
                if let [arg] = &**args {
                    return self.call(f, &[self.delay(arg, env)], *pos);
                }
                let args: Vec<_> = args.iter().map(|a| self.delay(a, env)).collect();
                self.call(f, &args, *pos)
            }
            Code::Let(set, body) => {
                let inner = self.scope(set, env);
                self.eval(body, &Some(inner))
            }
            Code::WithScope(parts, _) => {
                let inner = Frame::new(1, env);
                inner.set(0, self.delay(&parts[0], env));
                self.eval(&parts[1], &Some(inner))
            }
            Code::If(parts, pos) => {
                let [cond, yes, no] = &**parts;
                self.eval(if self.test(cond, env, *pos)? { yes } else { no }, env)
            }
            Code::Assert(parts, pos, text) => {
                if !self.test(&parts[0], env, *pos)? {
                    return Err(
                        Error::with_code("eval.assert", format!("assertion '{text}' failed")).at(*pos)
                    );
                }
                self.eval(&parts[1], env)
            }
            Code::Not(e, pos) => Ok(Value::Bool(!self.test(e, env, *pos)?)),
            Code::Neg(e, pos) => match self.eval(e, env)? {
                Value::Int(n) => match 0i64.checked_sub(n) {
                    Some(n) => Ok(Value::Int(n)),
                    None => Err(Error::new(format!("integer overflow in subtracting 0 - {n}")).at(*pos)),
                },
                Value::Float(n) => Ok(Value::Float(0.0 - n)),
                v => Err(self.expected("an integer", &v).at(*pos)),
            },
            Code::Bin(op, sides, pos) => self.bin(*op, sides, *pos, env),
        }
    }

    /// The value, or something that has it evaluated when needed.
    pub fn delay(&self, code: &'static Code, env: &Env) -> Value {
        match code {
            Code::Const(v) => return v.clone(),
            Code::Lambda(code) => return Value::Lambda(Rc::new(Closure { code, env: env.clone() })),
            Code::Local(up, slot) => {
                // Unless it is of the same `let` or `rec`, further down.
                if let Some(v) = frame(env, *up).slots[*slot as usize].get() {
                    return settled(v);
                }
            }
            Code::List(list) if list.is_empty() => return Value::list(Vec::new()),
            _ => {}
        }
        Value::thunk(State::Code(code, env.clone()))
    }

    /// To weak head normal form: never gives a `Thunk`.
    pub fn force(&self, v: &Value) -> R {
        match v {
            Value::Thunk(t) => self.force_thunk(t),
            v => Ok(v.clone()),
        }
    }

    fn force_thunk(&self, t: &Thunk) -> R {
        if let Some(v) = t.done() {
            return Ok(v);
        }
        let state = t.start();
        let result = match &state {
            State::Code(code, env) => self.eval(code, env),
            State::Call(call) => self.force(&call.0).and_then(|f| self.call(f, &call.1, Pos::NONE)),
            State::Named(call) => {
                let (f, name, value) = &**call;
                let args = [Value::str(name.name()), value.clone()];
                self.force(f).and_then(|f| self.call(f, &args, Pos::NONE))
            }
            State::Attr(attr) => self.attr(&attr.0, attr.1, attr.2),
            State::Same(v) => self.force(v),
            State::Busy => Err(Error::with_code("eval.recursion", "infinite recursion encountered")),
            State::Done(v) => Ok(v.clone()),
        };
        t.finish(match &result {
            Ok(v) => State::Done(v.clone()),
            Err(_) => state,
        });
        result
    }

    /// `set.name`
    pub fn attr(&self, set: &Value, name: Sym, pos: Pos) -> R {
        let set = self.force_attrs(set, pos)?;
        match set.get(name) {
            Some(v) => self.force(v),
            None => Err(missing(name, &set).at(pos)),
        }
    }

    /// Runs `f`, unless functions are already calling each other too deeply.
    pub fn deeper<T>(&self, f: impl FnOnce() -> R<T>) -> R<T> {
        let depth = self.depth.get();
        if depth > MAX_DEPTH {
            return Err(Error::with_code("eval.recursion", "stack overflow; max-call-depth exceeded"));
        }
        self.depth.set(depth + 1);
        let result = f();
        self.depth.set(depth);
        result
    }

    pub fn call(&self, f: Value, args: &[Value], pos: Pos) -> R {
        self.deeper(|| self.call_all(f, args, pos))
    }

    fn call_all(&self, mut f: Value, mut args: &[Value], pos: Pos) -> R {
        while let [arg, rest @ ..] = args {
            f = match &f {
                Value::Lambda(l) => {
                    args = rest;
                    let env =
                        self.bind(l, arg).map_err(|e| e.during(pos, || "calling it from here".into()))?;
                    self.eval(&l.code.body, &env).map_err(|e| {
                        e.during(pos, || match l.code.name {
                            Some(name) => format!("calling '{}'", name.name()),
                            None => "calling a function".into(),
                        })
                    })?
                }
                Value::Builtin(b) => {
                    if args.len() < b.arity {
                        return Ok(Value::Partial(Rc::new((b, args.to_vec()))));
                    }
                    let (now, later) = args.split_at(b.arity);
                    args = later;
                    (b.run)(self, now, pos).map_err(|e| e.at(pos))?
                }
                Value::Partial(p) => {
                    let (b, have) = &**p;
                    let need = b.arity - have.len();
                    let all = [have, &args[..need.min(args.len())]].concat();
                    if args.len() < need {
                        return Ok(Value::Partial(Rc::new((b, all))));
                    }
                    args = &args[need..];
                    (b.run)(self, &all, pos).map_err(|e| e.at(pos))?
                }
                Value::Attrs(set) => {
                    let Some(functor) = set.get(self.names.functor) else {
                        return Err(self.not_a_function(&f).at(pos));
                    };
                    args = rest;
                    self.call(self.force(functor)?, &[f.clone(), arg.clone()], pos)?
                }
                _ => return Err(self.not_a_function(&f).at(pos)),
            };
        }
        Ok(f)
    }

    fn not_a_function(&self, v: &Value) -> Box<Error> {
        Error::new(format!("attempt to call something which is not a function but {}", self.describe(v)))
    }

    /// The scope of a function's body.
    fn bind(&self, l: &Closure, arg: &Value) -> R<Env> {
        let LambdaCode { pos, arg: whole, formals, name, .. } = l.code;
        let Some(formals) = formals else {
            let frame = Frame::new(1, &l.env);
            frame.set(0, arg.clone());
            return Ok(Some(frame));
        };
        let set = self.force_attrs(arg, *pos)?;
        let frame = Frame::new(formals.list.len() + usize::from(whole.is_some()), &l.env);
        if whole.is_some() {
            frame.set(formals.list.len(), Value::Attrs(set.clone()));
        }
        let env = Some(frame.clone());
        let function = || name.map_or("anonymous lambda", Sym::name);
        let mut used = 0;
        for (i, (name, _, default)) in formals.list.iter().enumerate() {
            let value = match (set.get(*name), default) {
                (Some(v), _) => {
                    used += 1;
                    v.clone()
                }
                (None, Some(default)) => self.delay(default, &env),
                (None, None) => {
                    let (f, name) = (function(), name.name());
                    let message = format!("function '{f}' called without required argument '{name}'");
                    return Err(Error::new(message).at(*pos));
                }
            };
            frame.set(i, value);
        }
        if !formals.ellipsis && used != set.len() {
            let known = |a: &&Attr| formals.list.binary_search_by_key(&a.name, |f| f.0).is_ok();
            let extra = set.iter().find(|a| !known(a)).expect("more than was used").name.name();
            let message = format!("function '{}' called with unexpected argument '{extra}'", function());
            return Err(Error::new(message).at(*pos));
        }
        Ok(env)
    }

    /// The variables of a `let` or `rec`.
    fn scope(&self, set: &'static AttrsCode, env: &Env) -> Rc<Frame> {
        let frame = Frame::new(set.attrs.len() + set.from.len(), env);
        let inner = Some(frame.clone());
        for (i, from) in set.from.iter().enumerate() {
            frame.set(set.attrs.len() + i, self.delay(from, &inner));
        }
        for (i, (name, pos, binding)) in set.attrs.iter().enumerate() {
            frame.set(
                i,
                match binding {
                    Binding::Inner(code) => self.delay(code, &inner),
                    Binding::Outer(code) => self.delay(code, env),
                    Binding::From(from) => {
                        let from = frame.slots[set.attrs.len() + from].get().expect("just set");
                        inherit(from, *name, *pos)
                    }
                },
            );
        }
        frame
    }

    fn attrs(&self, set: &'static AttrsCode, env: &Env) -> R<(Attrs, Env)> {
        let mut list = Vec::with_capacity(set.attrs.len() + set.dynamic.len());
        let mut inner = env.clone();
        if set.rec {
            let overrides = set.attrs.iter().any(|(name, ..)| *name == self.names.overrides);
            let frame = if overrides { self.overridden(set, env)? } else { self.scope(set, env) };
            for (i, (name, pos, _)) in set.attrs.iter().enumerate() {
                let value = frame.slots[i].get().expect("just set").clone();
                list.push(Attr { name: *name, pos: *pos, value });
            }
            if overrides {
                let all = Rc::new(Attrs::new(std::mem::take(&mut list)));
                let more = all.get(self.names.overrides).expect("it was found");
                let more = self.force_attrs(more, Pos::NONE)?;
                list = Attrs::update(&all, &more).iter().cloned().collect();
            }
            list.sort_unstable_by_key(|a| a.name);
            inner = Some(frame);
        } else {
            let from: Vec<_> = set.from.iter().map(|from| self.delay(from, env)).collect();
            for (name, pos, binding) in &set.attrs {
                let value = match binding {
                    Binding::Inner(code) | Binding::Outer(code) => self.delay(code, env),
                    Binding::From(i) => inherit(&from[*i], *name, *pos),
                };
                list.push(Attr { name: *name, pos: *pos, value });
            }
        }
        for (name, value, pos) in &set.dynamic {
            let name = match self.eval(name, &inner)? {
                Value::Null => continue,
                name => self.attr_name(&name).map_err(|e| e.at(*pos))?,
            };
            let Err(at) = list.binary_search_by_key(&name, |a| a.name) else {
                let message = format!("dynamic attribute '{}' already defined", name.name());
                return Err(Error::new(message).at(*pos));
            };
            list.insert(at, Attr { name, pos: *pos, value: self.delay(value, &inner) });
        }
        Ok((Attrs::sorted(list), inner))
    }

    /// The scope of a `rec` where `__overrides` replaces some of the
    /// attributes, also for the others.
    fn overridden(&self, set: &'static AttrsCode, env: &Env) -> R<Rc<Frame>> {
        let plain = self.scope(set, env);
        let frame = Frame::new(plain.slots.len(), env);
        let inner = Some(frame.clone());
        let mut thunks = Vec::new();
        for (i, slot) in plain.slots.iter().enumerate() {
            let state = match set.attrs.get(i) {
                Some((_, _, Binding::Inner(code))) => State::Code(code, inner.clone()),
                Some((name, pos, Binding::From(from))) => {
                    let from = Value::thunk(State::Code(&set.from[*from], inner.clone()));
                    State::Attr(Box::new((from, *name, *pos)))
                }
                _ => State::Same(slot.get().expect("just set").clone()),
            };
            let thunk = Rc::new(Thunk::new(state));
            frame.set(i, Value::Thunk(thunk.clone()));
            thunks.push(thunk);
        }
        let at = set.attrs.iter().position(|(name, ..)| *name == self.names.overrides);
        let overrides = self.force_thunk(&thunks[at.expect("the caller looked")])?;
        for a in self.force_attrs(&overrides, Pos::NONE)?.iter() {
            if let Some(i) = set.attrs.iter().position(|(name, ..)| *name == a.name) {
                thunks[i].finish(State::Same(a.value.clone()));
            }
        }
        Ok(frame)
    }

    fn select(&self, select: &'static SelectCode, env: &Env) -> R {
        let mut v = self.eval(&select.from, env)?;
        for (key, pos) in &select.path {
            let name = self.key(key, env)?;
            v = self.force(&v).map_err(|e| e.at(*pos))?;
            let next = match &v {
                Value::Attrs(set) => set.get(name).cloned(),
                _ => None,
            };
            v = match (next, &select.default, &v) {
                (Some(next), ..) => next,
                (None, Some(default), _) => return self.eval(default, env),
                (None, None, Value::Attrs(set)) => return Err(missing(name, set).at(*pos)),
                (None, None, v) => {
                    let what = || format!("selecting the attribute '{}'", name.name());
                    return Err(self.expected("a set", v).during(*pos, what));
                }
            };
        }
        self.force(&v).map_err(|e| {
            let (key, pos) = select.path.last().expect("a selection has a name");
            e.during(*pos, || match key {
                Key::Static(name) => format!("evaluating the attribute '{}'", name.name()),
                Key::Dynamic(..) => "evaluating an attribute".into(),
            })
        })
    }

    fn key(&self, key: &'static Key, env: &Env) -> R<Sym> {
        match key {
            Key::Static(name) => Ok(*name),
            Key::Dynamic(code, pos) => {
                self.eval(code, env).and_then(|v| self.attr_name(&v)).map_err(|e| e.at(*pos))
            }
        }
    }

    pub fn attr_name(&self, v: &Value) -> R<Sym> {
        Ok(Sym::new(&self.force_plain(v)?))
    }

    fn concat(&self, parts: &'static [(Code, Pos)], string: bool, pos: Pos, env: &Env) -> R {
        let mut parts = parts.iter();
        let (mut out, mut ctx) = (Vec::new(), None);
        let (mut as_path, mut copy) = (false, true);
        if !string {
            let (code, at) = parts.next().expect("an addition has two sides");
            let first = self.eval(code, env)?;
            match first {
                Value::Int(_) | Value::Float(_) => {
                    return parts.try_fold(first, |sum, (code, at)| {
                        let v = self.eval(code, env)?;
                        self.arithmetic(Op::Add, &sum, &v).map_err(|e| e.at(*at))
                    });
                }
                Value::Path(p) => {
                    (as_path, copy) = (true, false);
                    out.extend(p.as_bytes());
                }
                v => {
                    // Paths go to the store, but only when added to a string.
                    copy = matches!(v, Value::Str(_));
                    self.coerce(&v, Coerce { more: false, copy }, &mut out, &mut ctx)
                        .map_err(|e| e.at(*at))?;
                }
            }
        }
        let how = Coerce { more: false, copy };
        for (code, at) in parts {
            let v = self.eval(code, env)?;
            self.coerce(&v, how, &mut out, &mut ctx).map_err(|e| e.at(*at))?;
        }
        if !as_path {
            return Ok(Value::string(out, ctx));
        }
        if ctx.is_some() {
            let message = "a string that refers to a store path cannot be appended to a path";
            return Err(Error::new(message).at(pos));
        }
        Ok(Value::path(canonical(&String::from_utf8_lossy(&out))))
    }

    /// The string for `v`, added to `out` and `ctx`.
    pub fn coerce(&self, v: &Value, how: Coerce, out: &mut Vec<u8>, ctx: &mut Ctx) -> R<()> {
        self.deeper(|| {
            match self.force(v)? {
                Value::Str(s) => {
                    out.extend_from_slice(&s.s);
                    join(ctx, &s.ctx);
                }
                Value::Path(p) if how.copy => {
                    let path = self.copy_to_store(&p)?;
                    out.extend(path.as_bytes());
                    join(ctx, &Some(Rc::new(BTreeSet::from([CtxElem::Opaque(path)]))));
                }
                Value::Path(p) => out.extend(p.as_bytes()),
                Value::Attrs(set) => {
                    if let Some(f) = set.get(self.names.to_string) {
                        let s = self.call(self.force(f)?, &[Value::Attrs(set.clone())], Pos::NONE)?;
                        return self.coerce(&s, how, out, ctx);
                    }
                    match set.get(self.names.out_path) {
                        Some(path) => return self.coerce(path, how, out, ctx),
                        None => return Err(self.no_string(&Value::Attrs(set))),
                    }
                }
                Value::Bool(true) if how.more => out.push(b'1'),
                Value::Bool(false) | Value::Null if how.more => {}
                Value::Int(n) if how.more => out.extend(n.to_string().bytes()),
                Value::Float(n) if how.more => out.extend(fixed(n).bytes()),
                Value::List(list) if how.more => {
                    for (i, v) in list.iter().enumerate() {
                        self.coerce(v, how, out, ctx)?;
                        let empty = matches!(self.force(v)?, Value::List(l) if l.is_empty());
                        if i + 1 < list.len() && !empty {
                            out.push(b' ');
                        }
                    }
                }
                v => return Err(self.no_string(&v)),
            }
            Ok(())
        })
    }

    fn no_string(&self, v: &Value) -> Box<Error> {
        Error::new(format!("cannot coerce {} to a string", self.describe(v)))
    }

    fn test(&self, code: &'static Code, env: &Env, pos: Pos) -> R<bool> {
        match self.eval(code, env)? {
            Value::Bool(b) => Ok(b),
            v => Err(self.expected("a Boolean", &v).at(pos)),
        }
    }

    fn bin(&self, op: Op, sides: &'static [Code; 2], pos: Pos, env: &Env) -> R {
        let [a, b] = sides;
        let yes = |b| Ok(Value::Bool(b));
        match op {
            Op::And => return yes(self.test(a, env, pos)? && self.test(b, env, pos)?),
            Op::Or => return yes(self.test(a, env, pos)? || self.test(b, env, pos)?),
            Op::Impl => return yes(!self.test(a, env, pos)? || self.test(b, env, pos)?),
            _ => {}
        }
        let (a, b) = (self.eval(a, env)?, self.eval(b, env)?);
        let result = match op {
            Op::Eq => self.equal(&a, &b).map(Value::Bool),
            Op::NotEq => self.equal(&a, &b).map(|e| Value::Bool(!e)),
            Op::Less => self.less(&a, &b).map(Value::Bool),
            Op::Greater => self.less(&b, &a).map(Value::Bool),
            Op::LessEq => self.less(&b, &a).map(|l| Value::Bool(!l)),
            Op::GreaterEq => self.less(&a, &b).map(|l| Value::Bool(!l)),
            Op::Update => match (&a, &b) {
                (Value::Attrs(x), Value::Attrs(y)) => Ok(match (x.is_empty(), y.is_empty()) {
                    (true, _) => b,
                    (_, true) => a,
                    _ => Value::Attrs(Rc::new(Attrs::update(x, y))),
                }),
                (Value::Attrs(_), v) | (v, _) => Err(self.expected("a set", v)),
            },
            Op::Concat => match (&a, &b) {
                (Value::List(x), Value::List(y)) => Ok(match (x.is_empty(), y.is_empty()) {
                    (true, _) => b,
                    (_, true) => a,
                    _ => Value::list([x.as_slice(), y.as_slice()].concat()),
                }),
                (Value::List(_), v) | (v, _) => Err(self.expected("a list", v)),
            },
            op => self.arithmetic(op, &a, &b),
        };
        result.map_err(|e| e.at(pos))
    }

    /// Of values that are evaluated already.
    pub fn arithmetic(&self, op: Op, a: &Value, b: &Value) -> R {
        let (x, y) = match (a, b) {
            (Value::Int(x), Value::Int(y)) => {
                let (n, what) = match op {
                    Op::Add => (x.checked_add(*y), "adding"),
                    Op::Sub => (x.checked_sub(*y), "subtracting"),
                    Op::Mul => (x.checked_mul(*y), "multiplying"),
                    _ if *y == 0 => return Err(Error::new("division by zero")),
                    _ => (x.checked_div(*y), "dividing"),
                };
                let error = || Error::new(format!("integer overflow in {what} {x} and {y}"));
                return n.map(Value::Int).ok_or_else(error);
            }
            (Value::Int(x), Value::Float(y)) => (*x as f64, *y),
            (Value::Float(x), Value::Int(y)) => (*x, *y as f64),
            (Value::Float(x), Value::Float(y)) => (*x, *y),
            (Value::Int(_) | Value::Float(_), v) | (v, _) => return Err(self.expected("a number", v)),
        };
        Ok(Value::Float(match op {
            Op::Add => x + y,
            Op::Sub => x - y,
            Op::Mul => x * y,
            _ if y == 0.0 => return Err(Error::new("division by zero")),
            _ => x / y,
        }))
    }

    /// As `equal`, for values that are in something. Nix compares addresses
    /// first there, so a function is equal to itself, but not to a copy of it:
    /// `[ f ] == [ f ]`, and `[ s.f ] != [ s.f ]`.
    pub fn same(&self, a: &Value, b: &Value) -> R<bool> {
        let (x, y) = (self.force(a)?, self.force(b)?);
        Ok(match (&x, &y, a, b) {
            (_, _, Value::Thunk(a), Value::Thunk(b)) if Rc::ptr_eq(a, b) => true,
            (Value::List(x), Value::List(y), ..) if Rc::ptr_eq(x, y) => true,
            (Value::Attrs(x), Value::Attrs(y), ..) if Rc::ptr_eq(x, y) => true,
            (_, _, Value::Lambda(a), Value::Lambda(b)) => Rc::ptr_eq(a, b),
            (_, _, Value::Partial(a), Value::Partial(b)) => Rc::ptr_eq(a, b),
            (_, _, Value::Builtin(a), Value::Builtin(b)) => std::ptr::eq(*a, *b),
            _ => self.equal(&x, &y)?,
        })
    }

    pub fn equal(&self, a: &Value, b: &Value) -> R<bool> {
        self.deeper(|| {
            Ok(match (&self.force(a)?, &self.force(b)?) {
                (Value::Null, Value::Null) => true,
                (Value::Bool(a), Value::Bool(b)) => a == b,
                (Value::Int(a), Value::Int(b)) => a == b,
                (Value::Int(a), Value::Float(b)) => *a as f64 == *b,
                (Value::Float(a), Value::Int(b)) => *a == *b as f64,
                (Value::Float(a), Value::Float(b)) => a == b,
                (Value::Str(a), Value::Str(b)) => a.s == b.s,
                (Value::Path(a), Value::Path(b)) => a == b,
                (Value::List(a), Value::List(b)) => {
                    if a.len() != b.len() {
                        return Ok(false);
                    }
                    for (a, b) in a.iter().zip(b.iter()) {
                        if !self.same(a, b)? {
                            return Ok(false);
                        }
                    }
                    true
                }
                (Value::Attrs(a), Value::Attrs(b)) => {
                    if self.is_derivation(a)? && self.is_derivation(b)? {
                        let path = |s: &Attrs| s.get(self.names.out_path).cloned();
                        if let (Some(a), Some(b)) = (path(a), path(b)) {
                            return self.same(&a, &b);
                        }
                    }
                    if a.len() != b.len() {
                        return Ok(false);
                    }
                    for (a, b) in a.iter().zip(b.iter()) {
                        if a.name != b.name || !self.same(&a.value, &b.value)? {
                            return Ok(false);
                        }
                    }
                    true
                }
                _ => false,
            })
        })
    }

    pub fn is_derivation(&self, set: &Attrs) -> R<bool> {
        match set.get(self.names.type_) {
            Some(v) => Ok(matches!(self.force(v)?, Value::Str(s) if &*s.s == b"derivation")),
            None => Ok(false),
        }
    }

    pub fn less(&self, a: &Value, b: &Value) -> R<bool> {
        let (a, b) = (self.force(a)?, self.force(b)?);
        Ok(match (&a, &b) {
            (Value::Int(a), Value::Int(b)) => a < b,
            (Value::Int(a), Value::Float(b)) => (*a as f64) < *b,
            (Value::Float(a), Value::Int(b)) => *a < *b as f64,
            (Value::Float(a), Value::Float(b)) => a < b,
            (Value::Str(a), Value::Str(b)) => a.s < b.s,
            (Value::Path(a), Value::Path(b)) => a < b,
            (Value::List(x), Value::List(y)) => {
                for (x, y) in x.iter().zip(y.iter()) {
                    if !self.equal(x, y)? {
                        return self.less(x, y);
                    }
                }
                x.len() < y.len()
            }
            _ => {
                let (a, b) = (self.describe(&a), self.describe(&b));
                return Err(Error::new(format!("cannot compare {a} with {b}")));
            }
        })
    }

    pub fn order(&self, a: &Value, b: &Value) -> R<Ordering> {
        Ok(if self.less(a, b)? {
            Ordering::Less
        } else if self.less(b, a)? {
            Ordering::Greater
        } else {
            Ordering::Equal
        })
    }

    /// Evaluates everything in it.
    pub fn force_deep(&self, v: &Value) -> R {
        let mut seen = std::collections::HashSet::new();
        self.deep(v, &mut seen)
    }

    fn deep(&self, v: &Value, seen: &mut std::collections::HashSet<*const ()>) -> R {
        self.deeper(|| {
            let v = self.force(v)?;
            match &v {
                Value::Attrs(set) if seen.insert(Rc::as_ptr(set).cast()) => {
                    for a in set.iter() {
                        let what = || format!("evaluating the attribute '{}'", a.name.name());
                        self.deep(&a.value, seen).map_err(|e| e.during(a.pos, what))?;
                    }
                }
                Value::List(list) if seen.insert(Rc::as_ptr(list).cast()) => {
                    for v in list.iter() {
                        self.deep(v, seen)?;
                    }
                }
                _ => {}
            }
            Ok(v)
        })
    }

    pub fn expected(&self, what: &str, v: &Value) -> Box<Error> {
        Error::new(format!("expected {what} but found {}", self.describe(v)))
    }

    pub fn force_attrs(&self, v: &Value, pos: Pos) -> R<Rc<Attrs>> {
        match self.force(v).map_err(|e| e.at(pos))? {
            Value::Attrs(set) => Ok(set),
            v => Err(self.expected("a set", &v).at(pos)),
        }
    }

    pub fn force_list(&self, v: &Value) -> R<Rc<Vec<Value>>> {
        match self.force(v)? {
            Value::List(list) => Ok(list),
            v => Err(self.expected("a list", &v)),
        }
    }

    pub fn force_int(&self, v: &Value) -> R<i64> {
        match self.force(v)? {
            Value::Int(n) => Ok(n),
            v => Err(self.expected("an integer", &v)),
        }
    }

    pub fn force_bool(&self, v: &Value) -> R<bool> {
        match self.force(v)? {
            Value::Bool(b) => Ok(b),
            v => Err(self.expected("a Boolean", &v)),
        }
    }

    pub fn force_str(&self, v: &Value) -> R<Rc<crate::Str>> {
        match self.force(v)? {
            Value::Str(s) => Ok(s),
            v => Err(self.expected("a string", &v)),
        }
    }

    /// Of a string that refers to nothing in the store.
    pub fn force_plain(&self, v: &Value) -> R<String> {
        let s = self.force_str(v)?;
        if let Some(path) = s.ctx.as_ref().and_then(|c| c.first()) {
            let (CtxElem::Opaque(p) | CtxElem::Deep(p) | CtxElem::Built(p, _)) = path;
            let text = s.text();
            let message =
                format!("the string '{text}' is not allowed to refer to a store path (such as '{p}')");
            return Err(Error::new(message));
        }
        Ok(s.text().into_owned())
    }

    pub fn force_function(&self, v: &Value) -> R {
        match self.force(v)? {
            v @ (Value::Lambda(_) | Value::Builtin(_) | Value::Partial(_)) => Ok(v),
            Value::Attrs(set) if set.get(self.names.functor).is_some() => Ok(Value::Attrs(set)),
            v => Err(self.expected("a function", &v)),
        }
    }
}

/// `v` without the thunk around it, if it is evaluated. A function keeps it,
/// since that is what makes it equal to itself (see `Eval::same`).
fn settled(v: &Value) -> Value {
    match v {
        Value::Thunk(t) => match t.done() {
            None | Some(Value::Lambda(_) | Value::Partial(_) | Value::Builtin(_)) => v.clone(),
            Some(v) => v,
        },
        v => v.clone(),
    }
}

/// `inherit (from) name`
fn inherit(from: &Value, name: Sym, pos: Pos) -> Value {
    if let Value::Attrs(set) = settled(from)
        && let Some(v) = set.get(name).map(settled)
        && !matches!(v, Value::Thunk(_) | Value::Lambda(_) | Value::Partial(_) | Value::Builtin(_))
    {
        return v;
    }
    Value::thunk(State::Attr(Box::new((from.clone(), name, pos))))
}

/// As C's `%f`.
fn fixed(n: f64) -> String {
    if n.is_nan() {
        return if n.is_sign_negative() { "-nan" } else { "nan" }.into();
    }
    format!("{n:.6}")
}

pub fn missing(name: Sym, set: &Attrs) -> Box<Error> {
    let name = name.name();
    let close = |a: &&Attr| {
        let other = a.name.name();
        other.eq_ignore_ascii_case(name) || (name.len() > 3 && one_edit(name, other))
    };
    let hint = match set.iter().find(close) {
        Some(a) => format!("; did you mean '{}'?", a.name.name()),
        None => String::new(),
    };
    Error::new(format!("attribute '{name}' missing{hint}"))
}

/// Whether one letter was added, removed or changed.
fn one_edit(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let end = a[start..].iter().rev().zip(b[start..].iter().rev()).take_while(|(x, y)| x == y).count();
    a.len().max(b.len()) - start - end <= 1
}
