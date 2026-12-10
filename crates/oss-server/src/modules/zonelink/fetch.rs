//! Fetching a feature bundle for `install_feature`, `update_feature` and
//! `check_feature` (zone-link, Sources): HTTPS GET with the TLS certificate
//! checked against the web PKI, at most [`MAX_REDIRECTS`] redirects, each
//! to a listed origin, status 200 only, within [`TIMEOUT`] and
//! [`MAX_BYTES`].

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

/// Fetches a bundle from one of `sources`.
pub trait Fetch: Send + Sync {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching;
}

/// The fetcher the zone uses: HTTPS to the web.
pub struct Https;

impl Fetch for Https {
    fn fetch(&self, url: String, sources: Vec<String>) -> Fetching {
        Box::pin(async move {
            tokio::time::timeout(TIMEOUT, follow(&url, &sources))
                .await
                .unwrap_or_else(|_| Err(FetchError::failed("The fetch took over 60 seconds.")))
        })
    }
}

async fn follow(url: &str, sources: &[String]) -> Result<Vec<u8>, FetchError> {
    let tls =
        tokio_rustls::TlsConnector::from(Arc::new(super::conn::tls().map_err(FetchError::failed)?));
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        if !allowed(&url, sources) {
            return Err(FetchError::denied(&url));
        }
        let (host, port, target) = split(&url).ok_or_else(|| FetchError::denied(&url))?;
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| FetchError::failed(format!("can't connect to {host}: {e}")))?;
        let name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| FetchError::denied(&url))?;
        let stream = tls
            .connect(name, tcp)
            .await
            .map_err(|e| FetchError::failed(format!("TLS with {host} failed: {e}")))?;
        match get(stream, &host, port, &target).await? {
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

/// `(host, port, request target)` of an `https` URL, the host as its
/// origin has it (A-labels, lower case).
fn split(url: &str) -> Option<(String, u16, String)> {
    let o = origin(url)?;
    let authority = o.strip_prefix("https://")?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse().ok()?),
        None => (authority.to_owned(), 443),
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
    Some((host, port, encode(&target)))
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

enum Reply {
    Body(Vec<u8>),
    Redirect(String),
}

/// One GET on a connection: status 200 gives the body, a redirect its
/// `Location`, anything else fails.
async fn get<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    host: &str,
    port: u16,
    target: &str,
) -> Result<Reply, FetchError> {
    let host_header = if port == 443 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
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
    if len.is_some_and(|l| l > MAX_BYTES) {
        return Err(too_big());
    }
    let mut body = buf.split_off(head);
    loop {
        if body.len() > MAX_BYTES + if chunked { 64 * 1024 } else { 0 } {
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
        match dechunk(&body) {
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
    if body.len() > MAX_BYTES {
        return Err(too_big());
    }
    Ok(Reply::Body(body))
}

fn too_big() -> FetchError {
    FetchError::failed("The archive is over 8 MiB.")
}

/// What a chunked body holds.
#[derive(Debug, PartialEq, Eq)]
enum Chunked {
    Body(Vec<u8>),
    /// Its chunks add up to more than [`MAX_BYTES`].
    TooBig,
    /// Cut short or malformed.
    Bad,
}

/// A chunked body's data. A chunk size is checked against what is left of
/// [`MAX_BYTES`] before any arithmetic on it: a size near `usize::MAX`
/// is refused, never added to.
fn dechunk(mut b: &[u8]) -> Chunked {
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
            Ok(n) if n <= MAX_BYTES - out.len() => n,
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
            let got = dechunk(body.as_bytes());
            assert!(
                got == Chunked::TooBig || got == Chunked::Bad,
                "{size}: {got:?}"
            );
        }
        assert_eq!(dechunk(b"ffffffffffffffff\r\nab\r\n"), Chunked::TooBig);
        // chunks that only together go over the cap
        let half = MAX_BYTES / 2 + 1;
        let mut body = Vec::new();
        for _ in 0..2 {
            body.extend_from_slice(format!("{half:x}\r\n").as_bytes());
            body.extend(std::iter::repeat_n(b'x', half));
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"0\r\n\r\n");
        assert_eq!(dechunk(&body), Chunked::TooBig);
        assert_eq!(
            dechunk(b"2\r\nab\r\n1;x=y\r\nc\r\n0\r\n\r\n"),
            Chunked::Body(b"abc".to_vec())
        );
        assert_eq!(dechunk(b"2\r\nab"), Chunked::Bad);
        assert_eq!(dechunk(b"zz\r\n"), Chunked::Bad);
    }

    #[tokio::test]
    async fn a_server_sending_a_huge_chunk_size_is_refused() {
        let (r, _) = answer(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nab\r\n0\r\n\r\n",
        )
        .await;
        let e = r.err().expect("refused");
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
        let r = get(a, "bundles.example", 443, "/a/b.zip").await;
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
        assert_eq!(
            split("https://Bücher.example:8443/a b/ü?q=1#frag"),
            Some((
                "xn--bcher-kva.example".into(),
                8443,
                "/a%20b/%C3%BC?q=1".into()
            ))
        );
        assert_eq!(
            split("https://x.example"),
            Some(("x.example".into(), 443, "/".into()))
        );
        assert_eq!(
            split("https://x.example?q"),
            Some(("x.example".into(), 443, "/?q".into()))
        );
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
}
