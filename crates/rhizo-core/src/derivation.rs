//! Derivations: the build recipes stored as `.drv` files, and the hashing
//! that turns them into store paths.
//!
//! A `.drv` file is a single ATerm:
//!
//! ```text
//! Derive([("out","/nix/store/…-hello","","")],      outputs: name, path, hash algo, hash
//!        [("/nix/store/…-bash.drv",["out"])],       input derivations and the outputs used
//!        ["/nix/store/…-builder.sh"],               input sources
//!        "x86_64-linux","/nix/store/…/bin/bash",    platform, builder
//!        ["-e","…"],                                arguments
//!        [("name","hello"),("out","/nix/store/…")]) environment
//! ```
//!
//! All maps and sets are sorted, so a derivation has exactly one encoding.
//!
//! Output paths of input-addressed derivations come from *hashing modulo
//! fixed outputs* ([`DrvHasher`]): each input derivation is replaced by its
//! own modulo hash, and a fixed-output derivation's hash depends only on its
//! declared output hash and path, not on how it is fetched. Changing a URL
//! therefore doesn't rebuild everything downstream.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use crate::hash::{self, Sha256Hash};
use crate::store_path::{self, IngestionMethod, StorePath, StorePathError};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    /// The output's store path; empty for floating content-addressed outputs.
    pub path: String,
    /// `sha256`, `r:sha256`, `text:sha256`, …; empty for input-addressed outputs.
    pub hash_algo: String,
    /// The expected hash in hex; empty unless the output is fixed.
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Derivation {
    pub outputs: BTreeMap<String, Output>,
    pub input_drvs: BTreeMap<String, BTreeSet<String>>,
    pub input_srcs: BTreeSet<String>,
    pub platform: String,
    pub builder: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// A fixed-output derivation's single output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedOutput<'a> {
    pub method: IngestionMethod,
    pub algo: &'a str,
    pub hash_hex: &'a str,
    pub path: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrvError {
    Parse {
        offset: usize,
        expected: &'static str,
    },
    Unsupported(String),
    /// JSON that doesn't describe a derivation.
    Json(String),
    StorePath(StorePathError),
    Load {
        path: String,
        reason: String,
    },
}

impl DrvError {
    /// A stable code for machine consumers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse { .. } => "drv.parse",
            Self::Unsupported(_) => "drv.unsupported",
            Self::Json(_) => "drv.json",
            Self::StorePath(_) => "drv.store-path",
            Self::Load { .. } => "drv.load",
        }
    }
}

impl fmt::Display for DrvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { offset, expected } => {
                write!(f, "invalid derivation at byte {offset}: expected {expected}")
            }
            Self::Json(why) => write!(f, "not a derivation: {why}"),
            Self::Unsupported(what) => write!(f, "unsupported derivation feature: {what}"),
            Self::StorePath(e) => e.fmt(f),
            Self::Load { path, reason } => write!(f, "cannot load {path}: {reason}"),
        }
    }
}

impl std::error::Error for DrvError {}

impl From<StorePathError> for DrvError {
    fn from(e: StorePathError) -> Self {
        Self::StorePath(e)
    }
}

// ---------------------------------------------------------------------------
// Parsing

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn err<T>(&self, expected: &'static str) -> Result<T, DrvError> {
        Err(DrvError::Parse { offset: self.pos, expected })
    }

    fn eat(&mut self, token: &'static str) -> Result<(), DrvError> {
        if self.s[self.pos..].starts_with(token.as_bytes()) {
            self.pos += token.len();
            Ok(())
        } else {
            self.err(token)
        }
    }

    fn try_eat(&mut self, c: u8) -> bool {
        let hit = self.s.get(self.pos) == Some(&c);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn string(&mut self) -> Result<String, DrvError> {
        self.eat("\"")?;
        let mut out = Vec::new();
        loop {
            match self.s.get(self.pos) {
                None => return self.err("closing '\"'"),
                Some(b'"') => break,
                Some(b'\\') => {
                    let c = match self.s.get(self.pos + 1) {
                        Some(b'n') => b'\n',
                        Some(b'r') => b'\r',
                        Some(b't') => b'\t',
                        Some(&c) => c,
                        None => return self.err("escaped character"),
                    };
                    out.push(c);
                    self.pos += 2;
                }
                Some(&c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
        self.pos += 1;
        String::from_utf8(out).or_else(|_| self.err("UTF-8 string"))
    }

    /// `[item,item,…]`
    fn list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, DrvError>,
    ) -> Result<Vec<T>, DrvError> {
        self.eat("[")?;
        let mut v = Vec::new();
        if self.try_eat(b']') {
            return Ok(v);
        }
        loop {
            v.push(item(self)?);
            if self.try_eat(b']') {
                return Ok(v);
            }
            self.eat(",")?;
        }
    }

    fn strings(&mut self) -> Result<Vec<String>, DrvError> {
        self.list(Self::string)
    }
}

fn sorted_set(v: Vec<String>, offset: usize, what: &'static str) -> Result<BTreeSet<String>, DrvError> {
    let len = v.len();
    let set: BTreeSet<String> = v.into_iter().collect();
    if set.len() != len {
        return Err(DrvError::Parse { offset, expected: what });
    }
    Ok(set)
}

impl Derivation {
    /// Parses the ATerm contents of a `.drv` file.
    pub fn parse(s: &[u8]) -> Result<Self, DrvError> {
        let p = &mut Parser { s, pos: 0 };
        if s.starts_with(b"DrvWithVersion(") {
            return Err(DrvError::Unsupported("versioned derivation format (dynamic derivations)".into()));
        }
        p.eat("Derive(")?;
        let outputs = p.list(|p| {
            p.eat("(")?;
            let name = p.string()?;
            p.eat(",")?;
            let path = p.string()?;
            p.eat(",")?;
            let hash_algo = p.string()?;
            p.eat(",")?;
            let hash = p.string()?;
            p.eat(")")?;
            Ok((name, Output { path, hash_algo, hash }))
        })?;
        p.eat(",")?;
        let input_drvs = p.list(|p| {
            p.eat("(")?;
            let path = p.string()?;
            p.eat(",")?;
            let at = p.pos;
            let outs = sorted_set(p.strings()?, at, "unique output names")?;
            p.eat(")")?;
            Ok((path, outs))
        })?;
        p.eat(",")?;
        let at = p.pos;
        let input_srcs = sorted_set(p.strings()?, at, "unique input sources")?;
        p.eat(",")?;
        let platform = p.string()?;
        p.eat(",")?;
        let builder = p.string()?;
        p.eat(",")?;
        let args = p.strings()?;
        p.eat(",")?;
        let env = p.list(|p| {
            p.eat("(")?;
            let k = p.string()?;
            p.eat(",")?;
            let v = p.string()?;
            p.eat(")")?;
            Ok((k, v))
        })?;
        p.eat(")")?;
        if p.pos != s.len() {
            return p.err("end of input");
        }
        let n = (outputs.len(), input_drvs.len(), env.len());
        let drv = Self {
            outputs: outputs.into_iter().collect(),
            input_drvs: input_drvs.into_iter().collect(),
            input_srcs,
            platform,
            builder,
            args,
            env: env.into_iter().collect(),
        };
        if n != (drv.outputs.len(), drv.input_drvs.len(), drv.env.len()) {
            return Err(DrvError::Parse { offset: 0, expected: "unique keys" });
        }
        Ok(drv)
    }

    // -----------------------------------------------------------------------
    // Printing

    /// The ATerm encoding, exactly as Nix writes it to a `.drv` file.
    pub fn to_aterm(&self) -> String {
        self.aterm(false, &self.input_drvs)
    }

    fn aterm(&self, mask_outputs: bool, input_drvs: &BTreeMap<String, BTreeSet<String>>) -> String {
        let mut s = String::with_capacity(4096);
        s.push_str("Derive([");
        for (i, (name, o)) in self.outputs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('(');
            push_str(&mut s, name);
            s.push(',');
            push_str(&mut s, if mask_outputs { "" } else { &o.path });
            s.push(',');
            push_str(&mut s, &o.hash_algo);
            s.push(',');
            push_str(&mut s, &o.hash);
            s.push(')');
        }
        s.push_str("],[");
        for (i, (path, outs)) in input_drvs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('(');
            push_str(&mut s, path);
            s.push(',');
            push_list(&mut s, outs);
            s.push(')');
        }
        s.push_str("],");
        push_list(&mut s, &self.input_srcs);
        s.push(',');
        push_str(&mut s, &self.platform);
        s.push(',');
        push_str(&mut s, &self.builder);
        s.push(',');
        push_list(&mut s, &self.args);
        s.push_str(",[");
        for (i, (k, v)) in self.env.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('(');
            push_str(&mut s, k);
            s.push(',');
            let masked = mask_outputs && self.outputs.contains_key(k);
            push_str(&mut s, if masked { "" } else { v });
            s.push(')');
        }
        s.push_str("])");
        s
    }

    // -----------------------------------------------------------------------
    // Queries

    /// The single fixed output, if this is a fixed-output derivation.
    pub fn fixed_output(&self) -> Result<Option<FixedOutput<'_>>, DrvError> {
        let mut outs = self.outputs.iter();
        let (Some((name, o)), None) = (outs.next(), outs.next()) else {
            return Ok(None);
        };
        if o.hash.is_empty() {
            return Ok(None);
        }
        if name != "out" {
            return Err(DrvError::Unsupported(format!("fixed output named {name:?}")));
        }
        let (method, algo) = parse_method_algo(&o.hash_algo);
        Ok(Some(FixedOutput { method, algo, hash_hex: &o.hash, path: &o.path }))
    }

    fn check_supported(&self) -> Result<(), DrvError> {
        for (name, o) in &self.outputs {
            if o.path.is_empty() {
                return Err(DrvError::Unsupported(format!("content-addressed or deferred output {name:?}")));
            }
            if o.hash.is_empty() && !o.hash_algo.is_empty() {
                return Err(DrvError::Unsupported(format!("floating output {name:?}")));
            }
        }
        Ok(())
    }

    /// The store paths this derivation's `.drv` file references.
    pub fn references(&self) -> Result<Vec<StorePath>, DrvError> {
        self.input_srcs
            .iter()
            .chain(self.input_drvs.keys())
            .map(|p| StorePath::parse(p).map_err(DrvError::from))
            .collect()
    }

    /// The path of the `.drv` file for this derivation, given its name.
    pub fn drv_path(&self, name: &str) -> Result<StorePath, DrvError> {
        let refs = self.references()?;
        let h = hash::sha256(self.to_aterm());
        Ok(store_path::make_text(&format!("{name}.drv"), &h, &refs)?)
    }
}

/// Splits `r:sha256` into the ingestion method and the algorithm name.
pub fn parse_method_algo(s: &str) -> (IngestionMethod, &str) {
    if let Some(a) = s.strip_prefix("r:") {
        (IngestionMethod::Recursive, a)
    } else if let Some(a) = s.strip_prefix("text:") {
        (IngestionMethod::Text, a)
    } else {
        (IngestionMethod::Flat, s)
    }
}

fn push_str(s: &mut String, v: &str) {
    s.push('"');
    for c in v.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            c => s.push(c),
        }
    }
    s.push('"');
}

fn push_list<'a>(s: &mut String, items: impl IntoIterator<Item = &'a String>) {
    s.push('[');
    for (i, v) in items.into_iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        push_str(s, v);
    }
    s.push(']');
}

// ---------------------------------------------------------------------------
// Hashing modulo fixed outputs

/// Computes `hashDerivationModulo`, loading input derivations on demand and
/// remembering their hashes.
pub struct DrvHasher<L> {
    load: L,
    memo: HashMap<String, Sha256Hash>,
}

impl<L> DrvHasher<L>
where
    L: FnMut(&str) -> Result<Derivation, DrvError>,
{
    /// `load` reads and parses the derivation at a `.drv` store path.
    pub fn new(load: L) -> Self {
        Self { load, memo: HashMap::new() }
    }

    fn input_hash(&mut self, path: &str) -> Result<Sha256Hash, DrvError> {
        if let Some(h) = self.memo.get(path) {
            return Ok(*h);
        }
        let drv = (self.load)(path)?;
        let h = self.hash_modulo(&drv, false)?;
        self.memo.insert(path.to_owned(), h);
        Ok(h)
    }

    /// Takes `drv` as the derivation at `path`, which then need not be loaded.
    pub fn remember(&mut self, path: &str, drv: &Derivation) -> Result<(), DrvError> {
        let h = self.hash_modulo(drv, false)?;
        self.memo.insert(path.to_owned(), h);
        Ok(())
    }

    /// The hash of `drv` with every input derivation replaced by its own
    /// modulo hash. With `mask_outputs`, the derivation's own output paths
    /// are blanked, which is how they are computed in the first place.
    pub fn hash_modulo(&mut self, drv: &Derivation, mask_outputs: bool) -> Result<Sha256Hash, DrvError> {
        drv.check_supported()?;
        if let Some(fo) = drv.fixed_output()? {
            let (method, _) = parse_method_algo(&drv.outputs["out"].hash_algo);
            let prefix = match method {
                IngestionMethod::Flat => "",
                IngestionMethod::Recursive => "r:",
                IngestionMethod::Text => "text:",
            };
            return Ok(hash::sha256(format!("fixed:out:{prefix}{}:{}:{}", fo.algo, fo.hash_hex, fo.path)));
        }
        let mut inputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, outs) in &drv.input_drvs {
            let h = hash::hex(&self.input_hash(path)?);
            inputs.entry(h).or_default().extend(outs.iter().cloned());
        }
        Ok(hash::sha256(drv.aterm(mask_outputs, &inputs)))
    }

    /// The output paths `drv` should have, computed from scratch.
    pub fn output_paths(
        &mut self,
        drv: &Derivation,
        drv_name: &str,
    ) -> Result<BTreeMap<String, StorePath>, DrvError> {
        if let Some(fo) = drv.fixed_output()? {
            let raw = hash::from_hex(fo.hash_hex)
                .ok_or_else(|| DrvError::Unsupported(format!("non-hex output hash {:?}", fo.hash_hex)))?;
            let p = store_path::make_fixed_output(drv_name, fo.method, fo.algo, &raw)?;
            return Ok(BTreeMap::from([("out".to_owned(), p)]));
        }
        let h = self.hash_modulo(drv, true)?;
        drv.outputs
            .keys()
            .map(|o| {
                let name = store_path::output_path_name(drv_name, o);
                Ok((o.clone(), store_path::make(&format!("output:{o}"), &h, &name)?))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = r#"Derive([("out","/nix/store/0000000000000000000000000000000a-x","","")],[],["/nix/store/0000000000000000000000000000000b-s"],"x86_64-linux","/bin/sh",["-c","echo \"hi\"\n"],[("name","x"),("out","/nix/store/0000000000000000000000000000000a-x")])"#;

    #[test]
    fn parse_print_roundtrip() {
        let d = Derivation::parse(SIMPLE.as_bytes()).unwrap();
        assert_eq!(d.args[1], "echo \"hi\"\n");
        assert_eq!(d.to_aterm(), SIMPLE);
    }

    #[test]
    fn parse_errors_have_offsets() {
        let e = Derivation::parse(b"Derive([)").unwrap_err();
        assert_eq!(e.code(), "drv.parse");
        assert!(matches!(e, DrvError::Parse { offset: 8, .. }), "{e:?}");
        assert!(Derivation::parse(format!("{SIMPLE} ").as_bytes()).is_err());
    }

    #[test]
    fn masking_blanks_outputs() {
        let d = Derivation::parse(SIMPLE.as_bytes()).unwrap();
        let masked = d.aterm(true, &d.input_drvs);
        assert!(masked.starts_with(r#"Derive([("out","","","")]"#));
        assert!(masked.ends_with(r#"("out","")])"#));
    }
}
