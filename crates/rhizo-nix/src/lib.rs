//! The Nix language: a parser that agrees with Nix's own, and a type checker
//! for the types in `#:` comments (OBJECTIVES.md D2).

pub mod ast;
mod check;
mod lex;
mod nixos;
mod outline;
mod parse;
mod prelude;
mod scope;
mod show;
pub mod types;
mod uses;

pub use check::{Diagnostic, Probe, Session};
pub use nixos::{LazyOptions, OptionType, Options};
pub use outline::{Outline, outline};
pub use parse::{File, parse};
pub use prelude::{Names, Prelude, Shape, nested};
pub use scope::{Definition, definition};
pub use show::show;
pub use uses::{Use, UseKind, uses};

/// A range of bytes in the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        let n = |n| u32::try_from(n).expect("`parse` refuses files this large");
        Span { start: n(start), end: n(end) }
    }

    pub fn to(self, end: Span) -> Self {
        Span { start: self.start, end: end.end }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub span: Span,
    pub message: String,
}

/// Line and column (in characters) of a byte in `src`, both from 1.
pub fn position(src: &str, at: u32) -> (usize, usize) {
    let before = &src[..(at as usize).min(src.len())];
    let line = before.rfind('\n').map_or(0, |i| i + 1);
    (before.matches('\n').count() + 1, before[line..].chars().count() + 1)
}
