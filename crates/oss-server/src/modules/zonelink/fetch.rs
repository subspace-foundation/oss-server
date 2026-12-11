//! Fetching a feature bundle for `install_feature`, `update_feature` and
//! `check_feature`, and an owner's file for the owner writes (zone-link,
//! Sources): HTTPS GET with the TLS certificate checked against the web
//! PKI, at most [`MAX_REDIRECTS`] redirects, each to a listed origin,
//! status 200 only, within a time and a size ([`Limits`]). A body over the
//! size is refused as it is read, never held whole.
//!
//! A listed `http://` origin is always a loopback one (`localhost`,
//! `127.0.0.1` or `[::1]`, see [`origin`]): it is fetched in plain TCP from
//! that address on this machine, never through DNS, with the same redirect,
//! time and size rules. Being local earns it no trust: what it serves is
//! checked like anything else.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::features::{allowed, origin};

/// Most redirects followed.
pub const MAX_REDIRECTS: usize = 5;
/// The whole fetch, redirects included.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// Largest archive.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
/// Largest response head.
const MAX_HEAD: usize = 16 * 1024;

/// How long a fetch may take, redirects included, and the most bytes it
/// reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_bytes: usize,
    pub timeout: Duration,
}

impl Limits {
    /// A feature bundle's.
    pub const BUNDLE: Limits = Limits {
        max_bytes: MAX_BYTES,
        timeout: TIMEOUT,
    };
}

/// Why a fetch failed: `source_denied` or `fetch_failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchError {
    pub code: &'static str,
    pub message: String,
}

impl FetchError {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            code: "fetch_failed",
            message: message.into(),
        }
    }

    fn denied(url: &str) -> Self {
        Self {
            code: "source_denied",
            message: format!(
                "{url} is not from a source this zone fetches from ([Features] Sources)."
            ),
        }
    }
}

/// A fetch in progress.
pub type Fetching = Pin<Box<dyn Future<Output = Result<Vec<u8>, FetchError>> + Send>>;

/// Fetches a bundle or a file from one of `sources`.
pub trait Fetch: Send + Sync {
    /// Within [`Limits::BUNDLE`].
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching;

    /// Within `limits`. A fetcher that can't stop reading early is checked
    /// after the fact.
    fn fetch_limited(&self, url: String, sources: Vec<String>, limits: Limits) -> Fetching {
        let f = self.fetch(url, sources);
        Box::pin(async move {
            match tokio::time::timeout(limits.timeout, f).await {
                Err(_) => Err(too_slow(limits)),
                Ok(Ok(b)) if b.len() > limits.max_bytes => Err(too_big(limits)),
                Ok(r) => r,
            }
        })
    }
}

/// A connection a fetch reads from: TLS, or plain TCP to a loopback
/// address.
trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// The fetcher the zone uses: HTTPS to the web, and plain HTTP to a
/// loopback source.
pub struct Https;

impl Fetch for Https {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching {
        self.fetch_limited(url, sources, Limits::BUNDLE)
    }

    fn fetch_limited(&self, url: String, sources: Vec<String>, limits: Limits) -> Fetching {
        Box::pin(async move {
            let tls = match super::conn::tls() {
                Ok(c) => tokio_rustls::TlsConnector::from(Arc::new(c)),
                Err(e) => return Err(FetchError::failed(e)),
            };
            let connect = move |host: String, port: u16, secure: bool| {
                let tls = tls.clone();
                async move {
                    if !secure {
                        let tcp = loopback(&host, port).await?;
                        return Ok(Box::new(tcp) as Box<dyn Io>);
                    }
                    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
                        .await
                        .map_err(|e| FetchError::failed(format!("can't connect to {host}: {e}")))?;
                    let name = rustls::pki_types::ServerName::try_from(host.clone())
                        .map_err(|_| FetchError::failed(format!("{host} is not a host name")))?;
                    let s = tls
                        .connect(name, tcp)
                        .await
                        .map_err(|e| FetchError::failed(format!("TLS with {host} failed: {e}")))?;
                    Ok(Box::new(s) as Box<dyn Io>)
                }
            };
            limited(&url, &sources, limits, connect).await
        })
    }
}

/// Plain TCP to a loopback host as an origin writes it, at its fixed
/// address (`localhost` is 127.0.0.1, then ::1), never looked up.
async fn loopback(host: &str, port: u16) -> Result<tokio::net::TcpStream, FetchError> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    let addrs: &[SocketAddr] = match host {
        "localhost" => &[v4, v6],
        "127.0.0.1" => &[v4],
        "[::1]" => &[v6],
        _ => {
            return Err(FetchError::failed(format!(
                "{host} is not a loopback host; plain http is only for one."
            )));
        }
    };
    let mut last = None;
    for a in addrs {
        match tokio::net::TcpStream::connect(a).await {
            Ok(t) => return Ok(t),
            Err(e) => last = Some(e),
        }
    }
    Err(FetchError::failed(format!(
        "can't connect to {host}:{port}: {}",
        last.map_or_else(String::new, |e| e.to_string())
    )))
}

/// A fetch through `connect` (host, port, TLS or not → a stream), within
/// `limits`.
async fn limited<C, F, S>(
    url: &str,
    sources: &[String],
    limits: Limits,
    connect: C,
) -> Result<Vec<u8>, FetchError>
where
    C: Fn(String, u16, bool) -> F,
    F: Future<Output = Result<S, FetchError>>,
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(
        limits.timeout,
        follow(url, sources, limits.max_bytes, connect),
    )
    .await
    .unwrap_or_else(|_| Err(too_slow(limits)))
}

fn too_slow(limits: Limits) -> FetchError {
    FetchError::failed(format!(
        "The fetch took over {} seconds.",
        limits.timeout.as_secs()
    ))
}

async fn follow<C, F, S>(
    url: &str,
    sources: &[String],
    max: usize,
    connect: C,
) -> Result<Vec<u8>, FetchError>
where
    C: Fn(String, u16, bool) -> F,
    F: Future<Output = Result<S, FetchError>>,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        if !allowed(&url, sources) {
            return Err(FetchError::denied(&url));
        }
        let t = split(&url).ok_or_else(|| FetchError::denied(&url))?;
        let stream = connect(t.host.clone(), t.port, t.tls).await?;
        match get(stream, &t.host, &t.authority, &t.target, max).await? {
            Reply::Body(b) => return Ok(b),
            Reply::Redirect(to) => {
                url = resolve(&url, &to).ok_or_else(|| FetchError::denied(&to))?
            }
        }
    }
    Err(FetchError::failed(format!(
        "More than {MAX_REDIRECTS} redirects."
    )))
}

/// Where a URL's request goes.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    /// `https`, or plain `http` to a loopback host.
    tls: bool,
    /// As its origin has it (A-labels, lower case; `[::1]` in brackets).
    host: String,
    port: u16,
    /// The origin's `host[:port]`, for the `Host` header.
    authority: String,
    /// The request target.
    target: String,
}

/// Where a listed URL's request goes.
fn split(url: &str) -> Option<Target> {
    let o = origin(url)?;
    let (tls, authority, default) = match o.strip_prefix("https://") {
        Some(a) => (true, a, 443),
        None => (false, o.strip_prefix("http://")?, 80),
    };
    let (host, port) = match authority.rfind(':') {
        Some(i) if !authority[i..].contains(']') => {
            (authority[..i].to_owned(), authority[i + 1..].parse().ok()?)
        }
        _ => (authority.to_owned(), default),
    };
    let rest = &url.split_once("://")?.1;
    let start = rest.find(['/', '?']).unwrap_or(rest.len());
    let end = rest.find('#').unwrap_or(rest.len());
    let target = if start >= end { "/" } else { &rest[start..end] };
    let target = if target.starts_with('?') {
        format!("/{target}")
    } else {
        target.to_owned()
    };
    Some(Target {
        tls,
        host,
        port,
        authority: authority.to_owned(),
        target: encode(&target),
    })
}

/// Percent-encodes what may not appear in a request target as is.
fn encode(target: &str) -> String {
    let mut out = String::with_capacity(target.len());
    for b in target.bytes() {
        if b.is_ascii_graphic() {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A `Location` against the URL that sent it: an absolute URL, or a path
/// on the same origin.
fn resolve(base: &str, location: &str) -> Option<String> {
    if location.contains("://") {
        return Some(location.to_owned());
    }
    if location.starts_with('/') && !location.starts_with("//") {
        return Some(format!("{}{location}", origin(base)?));
    }
    None
}

#[derive(Debug)]
enum Reply {
    Body(Vec<u8>),
    Redirect(String),
}

/// One GET on a connection: status 200 gives the body, a redirect its
/// `Location`, anything else fails.
async fn get<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    host: &str,
    host_header: &str,
    target: &str,
    max: usize,
) -> Result<Reply, FetchError> {
    let too_big = || too_big_n(max);
    let req = format!(
        "GET {target} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: oss-server/{}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    let io = |e: std::io::Error| FetchError::failed(format!("reading from {host}: {e}"));
    s.write_all(req.as_bytes()).await.map_err(io)?;
    s.flush().await.map_err(io)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let (status, len, chunked, location, head) = loop {
        let n = s.read(&mut chunk).await.map_err(io)?;
        if n == 0 {
            return Err(FetchError::failed(format!(
                "{host} closed the connection early."
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut resp = httparse::Response::new(&mut headers);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(head)) => {
                let status = resp.code.unwrap_or(0);
                let get = |name: &str| {
                    resp.headers
                        .iter()
                        .find(|h| h.name.eq_ignore_ascii_case(name))
                        .and_then(|h| std::str::from_utf8(h.value).ok())
                        .map(str::trim)
                };
                let len = match get("content-length") {
                    Some(v) => Some(v.parse::<usize>().map_err(|_| {
                        FetchError::failed(format!("{host} sent a bad Content-Length."))
                    })?),
                    None => None,
                };
                let chunked =
                    get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
                let location = get("location").map(str::to_owned);
                break (status, len, chunked, location, head);
            }
            Ok(httparse::Status::Partial) if buf.len() <= MAX_HEAD => {}
            _ => return Err(FetchError::failed(format!("{host} sent a bad response."))),
        }
    };
    match status {
        200 => {}
        301 | 302 | 303 | 307 | 308 => {
            return location.map(Reply::Redirect).ok_or_else(|| {
                FetchError::failed(format!("{host} redirected without a Location."))
            });
        }
        _ => return Err(FetchError::failed(format!("{host} answered {status}."))),
    }
    if len.is_some_and(|l| l > max) {
        return Err(too_big());
    }
    let mut body = buf.split_off(head);
    loop {
        if body.len() > max + if chunked { 64 * 1024 } else { 0 } {
            return Err(too_big());
        }
        if !chunked && len.is_some_and(|l| body.len() >= l) {
            break;
        }
        let n = s.read(&mut chunk).await.map_err(io)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let body = if chunked {
        match dechunk(&body, max) {
            Chunked::Body(b) => b,
            Chunked::TooBig => return Err(too_big()),
            Chunked::Bad => {
                return Err(FetchError::failed(format!(
                    "{host} sent a bad chunked body."
                )));
            }
        }
    } else {
        if let Some(l) = len {
            if body.len() < l {
                return Err(FetchError::failed(format!(
                    "{host} closed the connection early."
                )));
            }
            body.truncate(l);
        }
        body
    };
    if body.len() > max {
        return Err(too_big());
    }
    Ok(Reply::Body(body))
}

fn too_big(limits: Limits) -> FetchError {
    too_big_n(limits.max_bytes)
}

fn too_big_n(max: usize) -> FetchError {
    if max == MAX_BYTES {
        FetchError::failed("The archive is over 8 MiB.")
    } else {
        FetchError::failed(format!("The file is over {max} bytes."))
    }
}

/// What a chunked body holds.
#[derive(Debug, PartialEq, Eq)]
enum Chunked {
    Body(Vec<u8>),
    /// Its chunks add up to more than the limit.
    TooBig,
    /// Cut short or malformed.
    Bad,
}

/// A chunked body's data. A chunk size is checked against what is left of
/// `max` before any arithmetic on it: a size near `usize::MAX` is refused,
/// never added to.
fn dechunk(mut b: &[u8], max: usize) -> Chunked {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = b.windows(2).position(|w| w == b"\r\n") else {
            return Chunked::Bad;
        };
        let Some(size) = std::str::from_utf8(&b[..line_end])
            .ok()
            .and_then(|l| l.split(';').next())
            .and_then(|s| u64::from_str_radix(s.trim(), 16).ok())
        else {
            return Chunked::Bad;
        };
        b = &b[line_end + 2..];
        if size == 0 {
            return Chunked::Body(out);
        }
        let size = match usize::try_from(size) {
            Ok(n) if n <= max - out.len() => n,
            _ => return Chunked::TooBig,
        };
        let Some(end) = size.checked_add(2) else {
            return Chunked::TooBig;
        };
        if b.len() < end || &b[size..end] != b"\r\n" {
            return Chunked::Bad;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[end..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huge_chunk_size_is_too_big_not_a_panic() {
        for size in [
            "ffffffffffffffff",
            "fffffffffffffffe",
            "800001",
            "ffffffffffffffffff",
        ] {
            let body = format!("{size}\r\nab\r\n0\r\n\r\n");
            let got = dechunk(body.as_bytes(), MAX_BYTES);
            assert!(
                got == Chunked::TooBig || got == Chunked::Bad,
                "{size}: {got:?}"
            );
        }
        assert_eq!(
            dechunk(b"ffffffffffffffff\r\nab\r\n", MAX_BYTES),
            Chunked::TooBig
        );
        // chunks that only together go over the cap
        let half = MAX_BYTES / 2 + 1;
        let mut body = Vec::new();
        for _ in 0..2 {
            body.extend_from_slice(format!("{half:x}\r\n").as_bytes());
            body.extend(std::iter::repeat_n(b'x', half));
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"0\r\n\r\n");
        assert_eq!(dechunk(&body, MAX_BYTES), Chunked::TooBig);
        assert_eq!(
            dechunk(b"2\r\nab\r\n1;x=y\r\nc\r\n0\r\n\r\n", MAX_BYTES),
            Chunked::Body(b"abc".to_vec())
        );
        assert_eq!(dechunk(b"2\r\nab", MAX_BYTES), Chunked::Bad);
        assert_eq!(dechunk(b"zz\r\n", MAX_BYTES), Chunked::Bad);
    }

    #[tokio::test]
    async fn a_server_sending_a_huge_chunk_size_is_refused() {
        let (r, _) = answer(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n0\r\n\r\n",
        )
        .await;
        let e = r.expect_err("refused");
        assert_eq!(e.code, "fetch_failed");
        assert!(e.message.contains("8 MiB"), "{}", e.message);
    }

    async fn answer(reply: &'static [u8]) -> (Result<Reply, FetchError>, String) {
        let (a, mut b) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let mut req = vec![0u8; 4096];
            let n = b.read(&mut req).await.unwrap();
            b.write_all(reply).await.unwrap();
            drop(b);
            String::from_utf8_lossy(&req[..n]).into_owned()
        });
        let r = get(
            a,
            "bundles.example",
            "bundles.example",
            "/a/b.zip",
            MAX_BYTES,
        )
        .await;
        (r, server.await.unwrap())
    }

    #[tokio::test]
    async fn a_200_gives_the_body() {
        let (r, req) = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA").await;
        assert!(
            req.starts_with("GET /a/b.zip HTTP/1.1\r\nHost: bundles.example\r\n"),
            "{req}"
        );
        assert!(matches!(r, Ok(Reply::Body(b)) if b == b"hello"));
        let (r, _) = answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nhel\r\n2;x=y\r\nlo\r\n0\r\n\r\n").await;
        assert!(matches!(r, Ok(Reply::Body(b)) if b == b"hello"));
        let (r, _) = answer(b"HTTP/1.1 200 OK\r\n\r\nto the end").await;
        assert!(matches!(r, Ok(Reply::Body(b)) if b == b"to the end"));
    }

    #[tokio::test]
    async fn other_answers_fail_or_redirect() {
        let (r, _) = answer(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
        assert_eq!(r.err().map(|e| e.code), Some("fetch_failed"));
        let (r, _) = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").await;
        assert_eq!(r.err().map(|e| e.code), Some("fetch_failed"));
        let (r, _) = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n").await;
        assert_eq!(
            r.err().map(|e| e.message),
            Some("The archive is over 8 MiB.".into())
        );
        let (r, _) = answer(b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\n\r\n").await;
        assert!(matches!(r, Ok(Reply::Redirect(l)) if l == "/elsewhere"));
        let (r, _) = answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel").await;
        assert_eq!(r.err().map(|e| e.code), Some("fetch_failed"));
    }

    #[test]
    fn targets_and_locations() {
        let t = |tls: bool, host: &str, port: u16, authority: &str, target: &str| {
            Some(Target {
                tls,
                host: host.into(),
                port,
                authority: authority.into(),
                target: target.into(),
            })
        };
        assert_eq!(
            split("https://Bücher.example:8443/a b/ü?q=1#frag"),
            t(
                true,
                "xn--bcher-kva.example",
                8443,
                "xn--bcher-kva.example:8443",
                "/a%20b/%C3%BC?q=1"
            )
        );
        assert_eq!(
            split("https://x.example"),
            t(true, "x.example", 443, "x.example", "/")
        );
        assert_eq!(
            split("https://x.example?q"),
            t(true, "x.example", 443, "x.example", "/?q")
        );
        assert_eq!(
            split("http://LOCALHOST:8080/f/a.zip"),
            t(false, "localhost", 8080, "localhost:8080", "/f/a.zip")
        );
        assert_eq!(
            split("http://127.0.0.1/a"),
            t(false, "127.0.0.1", 80, "127.0.0.1", "/a")
        );
        assert_eq!(
            split("http://[::1]:3000/a"),
            t(false, "[::1]", 3000, "[::1]:3000", "/a")
        );
        assert_eq!(
            split("http://[::1]/a"),
            t(false, "[::1]", 80, "[::1]", "/a")
        );
        assert_eq!(split("http://files.example/a"), None);
        assert_eq!(
            resolve("https://a.example/x/y", "/z").as_deref(),
            Some("https://a.example/z")
        );
        assert_eq!(
            resolve("https://a.example/x", "https://b.example/z").as_deref(),
            Some("https://b.example/z")
        );
        assert_eq!(resolve("https://a.example/x", "z"), None);
        assert_eq!(resolve("https://a.example/x", "//b.example/z"), None);
    }

    #[tokio::test]
    async fn a_url_off_the_list_is_denied_before_dialling() {
        let r = Https
            .fetch(
                "https://other.example/b.zip".into(),
                vec!["https://a.example".into()],
            )
            .await;
        assert_eq!(r.err().map(|e| e.code), Some("source_denied"));
        let r = Https
            .fetch(
                "http://a.example/b.zip".into(),
                vec!["https://a.example".into()],
            )
            .await;
        assert_eq!(r.err().map(|e| e.code), Some("source_denied"));
    }

    /// A local test server: answers each connection with what `reply`
    /// writes, and tells which hosts were asked for.
    async fn server<R, Fut>(reply: R) -> std::net::SocketAddr
    where
        R: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let reply = reply.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let _ = c.read(&mut req).await;
                    reply(c).await;
                });
            }
        });
        addr
    }

    /// A test connection being made.
    type Dialling = Pin<Box<dyn Future<Output = Result<tokio::net::TcpStream, FetchError>> + Send>>;

    /// Every host reaches the local server, in plain TCP; the hosts dialled
    /// are kept.
    fn to_local(
        addr: std::net::SocketAddr,
        dialled: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> impl Fn(String, u16, bool) -> Dialling {
        move |host, _port, _tls| {
            dialled.lock().unwrap().push(host);
            Box::pin(async move {
                tokio::net::TcpStream::connect(addr)
                    .await
                    .map_err(|e| FetchError::failed(e.to_string()))
            })
        }
    }

    fn limits(max_bytes: usize, secs: u64) -> Limits {
        Limits {
            max_bytes,
            timeout: Duration::from_secs(secs),
        }
    }

    const SRC: &str = "https://files.example";

    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_while_it_is_read() {
        // a server that would send 256 MiB, with no Content-Length
        let addr = server(|mut c| async move {
            let _ = c.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..4096 {
                if c.write_all(&chunk).await.is_err() {
                    return;
                }
            }
        })
        .await;
        let d = Arc::new(std::sync::Mutex::new(Vec::new()));
        let start = std::time::Instant::now();
        let r = limited(
            "https://files.example/a.lvz",
            &[SRC.into()],
            limits(1000, 30),
            to_local(addr, d.clone()),
        )
        .await;
        let e = r.expect_err("refused");
        assert_eq!(e.code, "fetch_failed");
        assert!(e.message.contains("1000 bytes"), "{}", e.message);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "it stopped reading"
        );
        // a Content-Length over the limit is refused before the body
        let addr = server(|mut c| async move {
            let _ = c
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\n\r\n")
                .await;
        })
        .await;
        let r = limited(
            "https://files.example/a.lvz",
            &[SRC.into()],
            limits(1000, 30),
            to_local(addr, d.clone()),
        )
        .await;
        assert_eq!(r.err().map(|e| e.code), Some("fetch_failed"));
        // at the limit is fine
        let addr = server(|mut c| async move {
            let _ = c
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd")
                .await;
        })
        .await;
        let r = limited(
            "https://files.example/a.lvz",
            &[SRC.into()],
            limits(4, 30),
            to_local(addr, d),
        )
        .await;
        assert_eq!(r.ok(), Some(b"abcd".to_vec()));
    }

    #[tokio::test]
    async fn a_slow_server_runs_out_of_time() {
        let addr = server(|mut c| async move {
            let _ = c
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
                .await;
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if c.write_all(b"x").await.is_err() {
                    return;
                }
            }
        })
        .await;
        let d = Arc::new(std::sync::Mutex::new(Vec::new()));
        let start = std::time::Instant::now();
        let r = limited(
            "https://files.example/a.lvz",
            &[SRC.into()],
            limits(1000, 1),
            to_local(addr, d),
        )
        .await;
        let e = r.expect_err("refused");
        assert_eq!(e.code, "fetch_failed");
        assert!(e.message.contains("over 1 seconds"), "{}", e.message);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn redirects_go_only_to_listed_origins() {
        let addr = server(|mut c| async move {
            let _ = c
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://elsewhere.example/a.lvz\r\n\r\n",
                )
                .await;
        })
        .await;
        let d = Arc::new(std::sync::Mutex::new(Vec::new()));
        let r = limited(
            "https://files.example/a.lvz",
            &[SRC.into()],
            limits(1000, 30),
            to_local(addr, d.clone()),
        )
        .await;
        assert_eq!(r.err().map(|e| e.code), Some("source_denied"));
        assert_eq!(
            *d.lock().unwrap(),
            ["files.example"],
            "never dialled elsewhere"
        );
        // to a listed one it follows
        let r = limited(
            "https://files.example/a.lvz",
            &[SRC.into(), "https://elsewhere.example".into()],
            limits(1000, 30),
            to_local(addr, d.clone()),
        )
        .await;
        assert!(r.is_err(), "the test server only redirects");
        assert!(d.lock().unwrap().iter().any(|h| h == "elsewhere.example"));
    }

    #[tokio::test]
    async fn ip_literals_and_plain_http_are_never_dialled() {
        let d = Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        for url in [
            "https://127.0.0.1/a.lvz",
            "https://[::1]/a.lvz",
            "https://0x7f000001/a.lvz",
            "http://files.example/a.lvz",
            "https://user@files.example/a.lvz",
        ] {
            let r = limited(
                url,
                &[SRC.into()],
                limits(1000, 30),
                to_local(addr, d.clone()),
            )
            .await;
            assert_eq!(r.err().map(|e| e.code), Some("source_denied"), "{url}");
        }
        assert!(d.lock().unwrap().is_empty());
    }

    /// A local server that answers every request with `reply` and keeps
    /// each request's head.
    async fn http_server(reply: &'static [u8]) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
        let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = heads.clone();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let kept = kept.clone();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let n = c.read(&mut req).await.unwrap_or(0);
                    kept.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&req[..n]).into_owned());
                    let _ = c.write_all(reply).await;
                });
            }
        });
        (port, heads)
    }

    #[tokio::test]
    async fn a_loopback_http_source_is_fetched_in_plain_tcp() {
        let (port, heads) =
            http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nbundle").await;
        for host in ["127.0.0.1", "localhost"] {
            let src = format!("http://{host}:{port}");
            let r = Https
                .fetch(format!("{src}/f/a.zip"), vec![src.clone()])
                .await;
            assert_eq!(r.ok(), Some(b"bundle".to_vec()), "{host}");
            let head = heads.lock().unwrap().pop().unwrap();
            assert!(
                head.starts_with(&format!("GET /f/a.zip HTTP/1.1\r\nHost: {host}:{port}\r\n")),
                "{head}"
            );
        }
        // the same address over https, or a port not listed, is not a source
        let src = format!("http://127.0.0.1:{port}");
        for url in [
            format!("https://127.0.0.1:{port}/f/a.zip"),
            format!("http://127.0.0.1:{}/f/a.zip", port.wrapping_add(1)),
        ] {
            let r = Https.fetch(url.clone(), vec![src.clone()]).await;
            assert_eq!(r.err().map(|e| e.code), Some("source_denied"), "{url}");
        }
    }

    #[tokio::test]
    async fn a_loopback_source_redirects_only_to_listed_origins() {
        let (port, heads) =
            http_server(b"HTTP/1.1 302 Found\r\nLocation: https://elsewhere.example/a.zip\r\n\r\n")
                .await;
        let src = format!("http://127.0.0.1:{port}");
        let r = Https.fetch(format!("{src}/a.zip"), vec![src.clone()]).await;
        let e = r.expect_err("refused");
        assert_eq!(e.code, "source_denied");
        assert!(e.message.contains("elsewhere.example"), "{}", e.message);
        assert_eq!(heads.lock().unwrap().len(), 1);
        // nor to another loopback port that isn't listed
        let (port2, heads2) = http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi").await;
        let (port3, _) = http_server(Box::leak(
            format!("HTTP/1.1 307 Moved\r\nLocation: http://127.0.0.1:{port2}/a.zip\r\n\r\n")
                .into_bytes()
                .into_boxed_slice(),
        ))
        .await;
        let src3 = format!("http://127.0.0.1:{port3}");
        let r = Https
            .fetch(format!("{src3}/a.zip"), vec![src3.clone()])
            .await;
        assert_eq!(r.err().map(|e| e.code), Some("source_denied"));
        assert!(heads2.lock().unwrap().is_empty(), "never dialled");
        // and follows to it once it is listed
        let r = Https
            .fetch(
                format!("{src3}/a.zip"),
                vec![src3, format!("http://127.0.0.1:{port2}")],
            )
            .await;
        assert_eq!(r.ok(), Some(b"hi".to_vec()));
    }

    #[tokio::test]
    async fn the_size_limit_holds_for_a_loopback_source() {
        let (port, _) = http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\n\r\n").await;
        let src = format!("http://127.0.0.1:{port}");
        let r = Https
            .fetch_limited(format!("{src}/a.lvz"), vec![src], limits(1000, 30))
            .await;
        let e = r.expect_err("refused");
        assert!(e.message.contains("1000 bytes"), "{}", e.message);
    }
}
