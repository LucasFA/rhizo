//! A client for Nix binary caches, and substitution into a store root.
//!
//! A binary cache is three functions over HTTP: `GET nix-cache-info`,
//! `GET <hash>.narinfo`, and `GET <url>` for the compressed NAR the narinfo
//! names. Only the narinfo's fingerprint is signed, so everything downloaded
//! is checked against the signed NAR hash before it becomes valid.

pub mod bzip2;
pub mod gzip;
pub mod keys;
mod netrc;
pub mod substitute;
pub mod tar;
pub mod zip;

use std::fmt;
use std::io::{self, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rhizo_core::StorePath;
use rhizo_core::json::{self, Json};
use rhizo_core::narinfo::{NarInfo, NarInfoError};

use netrc::Netrc;

pub const CACHE_NIXOS_ORG: &str = "https://cache.nixos.org";

/// How many requests for narinfos are in flight at a time.
pub const PARALLEL_REQUESTS: usize = 16;
/// The same for listings. There are tens of thousands to get, and nearly all
/// of the time is waiting.
const PARALLEL_LISTINGS: usize = 64;

#[derive(Debug)]
pub enum CacheError {
    Http {
        url: String,
        reason: String,
    },
    /// The cache doesn't have this path.
    NotFound {
        path: String,
    },
    NarInfo {
        path: String,
        error: NarInfoError,
    },
    Untrusted {
        path: String,
    },
    Unsupported(String),
    Io(io::Error),
    Integrity {
        path: String,
        reason: String,
    },
}

impl CacheError {
    /// A stable code for machine consumers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Http { .. } => "cache.http",
            Self::NotFound { .. } => "cache.not-found",
            Self::NarInfo { .. } => "cache.narinfo",
            Self::Untrusted { .. } => "cache.untrusted",
            Self::Unsupported(_) => "cache.unsupported",
            Self::Io(_) => "cache.io",
            Self::Integrity { .. } => "cache.integrity",
        }
    }
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { url, reason } => write!(f, "{url}: {reason}"),
            Self::NotFound { path } => write!(f, "{path} is not in the cache"),
            Self::NarInfo { path, error } => write!(f, "narinfo for {path}: {error}"),
            Self::Untrusted { path } => write!(f, "{path}: no signature by a trusted key"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Io(e) => e.fmt(f),
            Self::Integrity { path, reason } => write!(f, "{path}: {reason}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Gets URLs: `http://`, `https://`, and `file://` from disk.
pub struct Client {
    agent: ureq::Agent,
    netrc: Netrc,
}

/// The certificate authorities to trust: those in the file that Nix would
/// use, which a company's proxy may need, or else Mozilla's.
fn root_certs() -> ureq::tls::RootCerts {
    let from_file = |variable| {
        let pem = std::fs::read(std::env::var_os(variable)?).ok()?;
        let certs = ureq::tls::parse_pem(&pem).filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(cert)) => Some(cert),
            _ => None,
        });
        Some(certs.collect::<Vec<_>>()).filter(|certs| !certs.is_empty())
    };
    match ["NIX_SSL_CERT_FILE", "SSL_CERT_FILE"].into_iter().find_map(from_file) {
        Some(certs) => certs.into(),
        None => ureq::tls::RootCerts::WebPki,
    }
}

impl Default for Client {
    fn default() -> Self {
        // ureq uses the process-wide rustls provider; we build with `ring`.
        // Installing fails harmlessly if one is already installed. rustls
        // deprecates `ring` for lacking post-quantum key exchange; that is
        // acceptable here because downloads are trusted through the signed
        // narinfo and the NAR hash, or a fixed output's hash, not through TLS.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let agent = ureq::Agent::config_builder()
            .user_agent(concat!("rhizo/", env!("CARGO_PKG_VERSION")))
            .tls_config(ureq::tls::TlsConfig::builder().root_certs(root_certs()).build())
            .build()
            .into();
        Self { agent, netrc: Netrc::default() }
    }
}

impl Client {
    /// One that uses the names and passwords in a file, for private servers.
    pub fn with_netrc(text: &str) -> Client {
        Client { netrc: Netrc::parse(text), ..Client::default() }
    }

    /// The body of `url`, or `None` if there is nothing (404).
    pub fn get(&self, url: &str) -> Result<Option<Body>, CacheError> {
        self.get_with(url, None)
    }

    /// As `get`, with an `Authorization` that only this server gets.
    pub fn get_with(&self, url: &str, authorization: Option<&str>) -> Result<Option<Body>, CacheError> {
        self.follow(url, authorization).map(|(_, body)| body)
    }

    /// The body of `url`, and the address that the server says will always
    /// have the same: `Link: <address>; rel="immutable"`.
    pub fn get_with_link(&self, url: &str) -> Result<(Option<String>, Body), CacheError> {
        let missing = || CacheError::Http { url: url.to_owned(), reason: "not found".into() };
        let (link, body) = self.follow(url, None)?;
        Ok((link, body.ok_or_else(missing)?))
    }

    /// Follows redirects, as each server gets its own `Authorization`, and may
    /// have a `Link`.
    fn follow(&self, url: &str, given: Option<&str>) -> Result<(Option<String>, Option<Body>), CacheError> {
        let failed = |reason: String| CacheError::Http { url: url.to_owned(), reason };
        if let Some(path) = url.strip_prefix("file://") {
            return match std::fs::File::open(path) {
                Ok(f) => Ok((None, Some(Box::new(f)))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((None, None)),
                Err(e) => Err(failed(e.to_string())),
            };
        }
        let (mut link, mut next) = (None, url.to_owned());
        for _ in 0..20 {
            let given = given.filter(|_| server(&next) == server(url)).map(str::to_owned);
            let authorization = given.or_else(|| self.netrc.authorization(&next));
            let request = || {
                let mut request = self.agent.get(&next);
                if let Some(value) = &authorization {
                    request = request.header("Authorization", value);
                }
                request.config().max_redirects(0).max_redirects_will_error(false).build()
            };
            let answer = match retry(|| request().call()) {
                Ok(answer) => answer,
                Err(ureq::Error::StatusCode(404)) => return Ok((link, None)),
                Err(e) => return Err(failed(e.to_string())),
            };
            let header = |name| answer.headers().get(name).and_then(|v| v.to_str().ok());
            if let Some(value) = header("link").and_then(immutable) {
                link = Some(value.to_owned());
            }
            if !answer.status().is_redirection() {
                return Ok((link, Some(Box::new(answer.into_body().into_reader()))));
            }
            let to = header("location").ok_or_else(|| failed("it redirects to nowhere".into()))?;
            next = redirect(&next, to);
        }
        Err(failed("it redirects too often".into()))
    }
}

/// Sends a request again if it may succeed later. As often as Nix does, and
/// with the same pauses.
fn retry<T>(mut send: impl FnMut() -> Result<T, ureq::Error>) -> Result<T, ureq::Error> {
    use ureq::Error::{ConnectionFailed, Io, StatusCode, Timeout};
    for attempt in 0..4 {
        match send() {
            Err(StatusCode(408 | 429 | 500 | 502..=504 | 506..=510 | 512..)) => {}
            Err(ConnectionFailed | Io(_) | Timeout(_)) => {}
            answer => return answer,
        }
        std::thread::sleep(Duration::from_millis(250 << attempt));
    }
    send()
}

/// What to read a download from.
pub type Body = Box<dyn Read + Send>;

fn immutable(link: &str) -> Option<&str> {
    let (address, rel) = link.trim().strip_prefix('<')?.split_once(">; ")?;
    rel.eq_ignore_ascii_case("rel=\"immutable\"").then_some(address)
}

/// The scheme, host and port.
fn server(url: &str) -> &str {
    let host = url.find("://").map_or(0, |i| i + 3);
    &url[..url[host..].find(['/', '?', '#']).map_or(url.len(), |i| host + i)]
}

/// Where `to` leads, which may leave out what it has in common with `from`.
fn redirect(from: &str, to: &str) -> String {
    let scheme = from.find("://").map_or(0, |i| i + 3);
    let host = from[scheme..].find('/').map_or(from.len(), |i| scheme + i);
    let path = from.split(['?', '#']).next().unwrap_or(from);
    match to {
        _ if to.contains("://") => to.to_owned(),
        _ if to.starts_with("//") => format!("{}{to}", &from[..scheme.saturating_sub(2)]),
        _ if to.starts_with('/') => format!("{}{to}", &from[..host]),
        _ => format!("{}/{to}", &path[..path.rfind('/').filter(|i| *i >= host).unwrap_or(host)]),
    }
}

/// An HTTP binary cache.
pub struct BinaryCache {
    base: String,
    client: Client,
}

impl BinaryCache {
    pub fn new(base_url: &str) -> Self {
        Self::with_client(base_url, Client::default())
    }

    pub fn with_client(base_url: &str, client: Client) -> Self {
        Self { base: base_url.trim_end_matches('/').to_owned(), client }
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Fetches `rel` relative to the cache. `file://` caches (as written by
    /// `nix copy --to file://DIR`) are read from disk.
    fn get(&self, rel: &str) -> Result<Option<Box<dyn Read + Send>>, CacheError> {
        let url = format!("{}/{rel}", self.base);
        if rel.starts_with('/') || rel.split('/').any(|c| c == "..") {
            return Err(CacheError::Http { url, reason: "path escapes the cache".into() });
        }
        self.client.get(&url)
    }

    /// The narinfo for `path`, or `None` if the cache doesn't have it. The
    /// result is parsed but its signatures are not checked yet.
    pub fn narinfo(&self, path: &StorePath) -> Result<Option<NarInfo>, CacheError> {
        let digest = &path.base_name()[..32];
        let Some(body) = self.get(&format!("{digest}.narinfo"))? else {
            return Ok(None);
        };
        let mut text = String::new();
        // A narinfo is a few hundred bytes; refuse anything absurd.
        body.take(1 << 20).read_to_string(&mut text).map_err(|e| CacheError::Http {
            url: format!("{}/{digest}.narinfo", self.base),
            reason: e.to_string(),
        })?;
        let info =
            NarInfo::parse(&text).map_err(|error| CacheError::NarInfo { path: path.to_string(), error })?;
        if info.store_path != *path {
            return Err(CacheError::Integrity {
                path: path.to_string(),
                reason: format!("cache answered with {}", info.store_path),
            });
        }
        Ok(Some(info))
    }

    /// [`narinfo`](Self::narinfo) for many paths at once. Results are in the
    /// order asked; the first error wins.
    pub fn narinfos(&self, paths: &[StorePath]) -> Result<Vec<Option<NarInfo>>, CacheError> {
        parallel(PARALLEL_REQUESTS, paths, |p| self.narinfo(p))
    }

    /// The files in `path`, as Hydra lists them next to what it uploads, or
    /// `None` if there is no list, or one that is compressed with Brotli (a
    /// few in a thousand).
    pub fn listing(&self, path: &StorePath) -> Result<Option<Json>, CacheError> {
        let file = format!("{}.ls", &path.base_name()[..32]);
        let Some(mut body) = self.get(&file)? else { return Ok(None) };
        let failed = |reason: String| CacheError::Http { url: format!("{}/{file}", self.base), reason };
        // The server compresses it without being asked to.
        let mut start = Vec::new();
        body.by_ref().take(4).read_to_end(&mut start).map_err(|e| failed(e.to_string()))?;
        let compression = match start[..] {
            [b'{', ..] => "none",
            [0x28, 0xb5, 0x2f, 0xfd] => "zstd",
            [0x1f, 0x8b, ..] => "gzip",
            _ => return Ok(None),
        };
        let mut text = String::new();
        let body = decompress(compression, Box::new(io::Cursor::new(start).chain(body)))?;
        body.take(1 << 30).read_to_string(&mut text).map_err(|e| failed(e.to_string()))?;
        json::parse(&text).map(Some).map_err(failed)
    }

    /// [`listing`](Self::listing) for many paths at once, reduced by `f`.
    pub fn listings<T: Send>(
        &self,
        paths: &[StorePath],
        f: impl Fn(&Json) -> T + Sync,
    ) -> Result<Vec<Option<T>>, CacheError> {
        parallel(PARALLEL_LISTINGS, paths, |p| Ok(self.listing(p)?.as_ref().map(&f)))
    }

    /// A reader over the *decompressed* NAR that `info` describes.
    pub fn nar(&self, info: &NarInfo) -> Result<Box<dyn Read + Send>, CacheError> {
        let body = self.get(&info.url)?.ok_or_else(|| CacheError::Http {
            url: format!("{}/{}", self.base, info.url),
            reason: "not found".into(),
        })?;
        decompress(&info.compression, body)
    }
}

/// Asks about each of `paths`, on up to `most` connections.
fn parallel<T: Send>(
    most: usize,
    paths: &[StorePath],
    ask: impl Fn(&StorePath) -> Result<T, CacheError> + Sync,
) -> Result<Vec<T>, CacheError> {
    let next = AtomicUsize::new(0);
    let workers = paths.len().min(most);
    let mut results: Vec<(usize, Result<T, CacheError>)> = std::thread::scope(|s| {
        let work = || {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(p) = paths.get(i) else { return done };
                let r = ask(p);
                let failed = r.is_err();
                done.push((i, r));
                if failed {
                    // Stop handing out work; others finish theirs.
                    next.store(paths.len(), Ordering::Relaxed);
                    return done;
                }
            }
        };
        let handles: Vec<_> = (0..workers).map(|_| s.spawn(work)).collect();
        handles.into_iter().flat_map(|h| h.join().expect("a request panicked")).collect()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

/// Memory for decoding xz, which the file itself asks for. `xz -9` needs 65 MiB.
const XZ_MEMORY_KIB: u32 = 128 * 1024;

/// Wraps `r` in a decoder for `compression` (`none`, `zstd`, `xz`, `gzip`
/// or `bzip2`).
pub fn decompress(compression: &str, r: Box<dyn Read + Send>) -> Result<Box<dyn Read + Send>, CacheError> {
    match compression {
        "none" | "" => Ok(r),
        "zstd" => Ok(Box::new(ZstdFrames { decoder: None, source: Some(r) })),
        "xz" => Ok(Box::new(lzma_rust2::XzReader::new_mem_limit(r, true, XZ_MEMORY_KIB))),
        "gzip" => Ok(Box::new(gzip::Gzip::new(r))),
        "bzip2" => Ok(Box::new(bzip2::Bzip2::new(r))),
        other => Err(CacheError::Unsupported(format!("compression {other:?}"))),
    }
}

/// Decodes a stream of one or more concatenated zstd frames.
struct ZstdFrames {
    decoder: Option<ruzstd::decoding::StreamingDecoder<Box<dyn Read + Send>, ruzstd::decoding::FrameDecoder>>,
    source: Option<Box<dyn Read + Send>>,
}

impl Read for ZstdFrames {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(d) = &mut self.decoder {
                let n = d.read(buf)?;
                if n > 0 || buf.is_empty() {
                    return Ok(n);
                }
                // This frame is done; another may follow.
                let d = self.decoder.take().expect("decoder present");
                self.source = Some(d.into_inner());
            }
            let mut src = self.source.take().expect("source present");
            let mut probe = [0u8; 1];
            if src.read(&mut probe)? == 0 {
                self.source = Some(src);
                return Ok(0);
            }
            let chained: Box<dyn Read + Send> = Box::new(io::Cursor::new(probe).chain(src));
            let d = ruzstd::decoding::StreamingDecoder::new(chained)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("zstd: {e}")))?;
            self.decoder = Some(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_failures_are_retried() {
        let answers = |codes: &'static [u16]| {
            let mut asked = 0;
            let result = retry(|| {
                asked += 1;
                codes.get(asked - 1).map_or(Ok(()), |code| Err(ureq::Error::StatusCode(*code)))
            });
            (result.is_ok(), asked)
        };
        assert_eq!(answers(&[503, 429]), (true, 3));
        assert_eq!(answers(&[404]), (false, 1));
        assert_eq!(answers(&[500; 5]), (false, 5));
    }

    /// A redirect may lead to a server that must not see the token.
    #[test]
    fn authorization_stays_with_its_server() {
        use std::net::TcpListener;
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = TcpListener::bind("127.0.0.1:0").unwrap();
        let [from, to] = [&first, &second].map(|l| l.local_addr().unwrap().port());
        let serve = |listener: TcpListener, answer: String| {
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0].into());
                }
                io::Write::write_all(&mut stream, answer.as_bytes()).unwrap();
                request.to_lowercase()
            })
        };
        let redirect = format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{to}/b\r\n");
        let first = serve(first, format!("{redirect}Content-Length: 0\r\nConnection: close\r\n\r\n"));
        let second = serve(second, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".into());
        let url = format!("http://127.0.0.1:{from}/a");
        let body = Client::default().get_with(&url, Some("token secret")).unwrap().unwrap();
        assert_eq!(io::read_to_string(body).unwrap(), "hi");
        let (first, second) = (first.join().unwrap(), second.join().unwrap());
        assert!(first.contains("authorization: token secret\r\n"), "{first}");
        assert!(second.starts_with("get /b ") && !second.contains("secret"), "{second}");
    }

    #[test]
    fn xz_that_asks_for_too_much_memory() {
        // "small", compressed by `xz -0`, with the dictionary size in its
        // header (and the header's CRC) changed to 1 GiB.
        let file = b"\xfd\x37\x7a\x58\x5a\x00\x00\x01\x69\x22\xde\x36\x02\x00\x21\x01\x24\x00\x00\x00\
          \x5e\x1f\xc7\xf9\x01\x00\x04\x73\x6d\x61\x6c\x6c\x00\x00\x00\x00\x13\xea\x45\x75\
          \x00\x01\x19\x05\xbc\xe8\xec\xcb\x90\x42\x99\x0d\x01\x00\x00\x00\x00\x01\x59\x5a";
        let mut out = Vec::new();
        let e = decompress("xz", Box::new(&file[..])).unwrap().read_to_end(&mut out).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory, "{e}");
    }
}
