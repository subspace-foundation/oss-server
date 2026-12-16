//! The hosted provider: the zone's own key, on an OpenAI-style Responses
//! endpoint over HTTPS, with strict structured output.
//!
//! - The key is read once from `[Assistant] KeyFile` ([`load_key`]); it is
//!   never logged, printed or put in an error. With no key the assistant is
//!   off.
//! - Limits: [`TIMEOUT`] per attempt, an answer of at most [`MAX_ANSWER`]
//!   bytes, no redirects followed, and one retry on a timeout only (the
//!   first attempt may still be billed, so the ledger counts both).
//! - Failures are reported by kind or HTTP status only: never the request,
//!   its headers or the answer's body, so neither the key nor the owner's
//!   words reach a log.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::prompt::{self, Proposal, Request};

pub const DEFAULT_ENDPOINT: &str = "https://api.openai.com/v1/responses";
pub const TIMEOUT: Duration = Duration::from_secs(8);
pub const MAX_ANSWER: usize = 64 * 1024;
const MAX_HEAD: usize = 16 * 1024;

/// What a provider gives back: the proposal (`None` when the call failed
/// or the answer wasn't of the schema's shape), the tokens it reported
/// (input, output), and how many paid calls were made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub proposal: Option<Proposal>,
    pub usage: Option<(u64, u64)>,
    pub calls: u32,
}

/// A request in progress.
pub type Proposing = Pin<Box<dyn Future<Output = Answer> + Send>>;

/// Turns a request into proposed changes. Checking, confirming and applying
/// them are never the provider's job.
pub trait Provider: Send + Sync {
    /// The model's name, for the ledger.
    fn model(&self) -> &str;
    fn propose(&self, request: Request, max_output_tokens: u32) -> Proposing;
}

/// Reads the key file: one line, the key. The error never holds the
/// file's contents.
pub fn load_key(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("can't read the key file: {}", e.kind()))?;
    let key = text.trim();
    if key.is_empty() {
        return Err("the key file is empty".into());
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("the key file must hold the key alone, on one line".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            tracing::warn!(target: "assistant", file = %path.display(), "the key file can be read by other users: make it readable by the server's user only");
        }
    }
    Ok(key.to_owned())
}

/// The hosted provider.
pub struct Hosted {
    key: Arc<str>,
    model: String,
    host: String,
    port: u16,
    path: String,
}

impl Hosted {
    /// For an `https://` endpoint; anything else is refused.
    pub fn new(key: String, model: &str, endpoint: &str) -> Result<Hosted, String> {
        let rest = endpoint
            .strip_prefix("https://")
            .ok_or("the provider endpoint must be https")?;
        let (authority, path) = rest
            .split_once('/')
            .map_or((rest, "/".to_owned()), |(a, p)| (a, format!("/{p}")));
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse()
                    .map_err(|_| "the provider endpoint's port is not a number")?,
            ),
            None => (authority, 443),
        };
        if host.is_empty() || host.contains(['@', '/', ' ']) {
            return Err("the provider endpoint has no host".into());
        }
        Ok(Hosted {
            key: key.into(),
            model: model.to_owned(),
            host: host.to_owned(),
            port,
            path,
        })
    }
}

impl Provider for Hosted {
    fn model(&self) -> &str {
        &self.model
    }

    fn propose(&self, request: Request, max_output_tokens: u32) -> Proposing {
        let body = body(&request, &self.model, max_output_tokens);
        let (key, host, port, path) = (
            self.key.clone(),
            self.host.clone(),
            self.port,
            self.path.clone(),
        );
        Box::pin(async move {
            let mut calls = 0;
            loop {
                calls += 1;
                let attempt = async {
                    let tls = crate::modules::zonelink::conn::tls()
                        .map_err(|_| "TLS setup failed".to_owned())?;
                    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
                        .await
                        .map_err(|e| format!("can't connect: {}", e.kind()))?;
                    let name = rustls::pki_types::ServerName::try_from(host.clone())
                        .map_err(|_| "bad host name".to_owned())?;
                    let s = tokio_rustls::TlsConnector::from(Arc::new(tls))
                        .connect(name, tcp)
                        .await
                        .map_err(|_| "TLS handshake failed".to_owned())?;
                    post(s, &host, &path, &key, &body, MAX_ANSWER).await
                };
                match tokio::time::timeout(TIMEOUT, attempt).await {
                    Err(_) if calls == 1 => continue,
                    Err(_) => {
                        tracing::warn!(target: "assistant", "provider request timed out");
                        return Answer {
                            proposal: None,
                            usage: None,
                            calls,
                        };
                    }
                    Ok(Err(why)) => {
                        tracing::warn!(target: "assistant", "provider request failed: {why}");
                        return Answer {
                            proposal: None,
                            usage: None,
                            calls,
                        };
                    }
                    Ok(Ok((status, answer))) if status != 200 => {
                        tracing::warn!(target: "assistant", status, "provider request failed");
                        let _ = answer;
                        return Answer {
                            proposal: None,
                            usage: None,
                            calls,
                        };
                    }
                    Ok(Ok((_, answer))) => {
                        let (proposal, usage) = read_answer(&answer);
                        if proposal.is_none() {
                            tracing::warn!(target: "assistant", "provider answer was not a proposal");
                        }
                        return Answer {
                            proposal,
                            usage,
                            calls,
                        };
                    }
                }
            }
        })
    }
}

/// The request's JSON body: no store, a token limit, the instructions and
/// catalogue first, the strict schema.
pub fn body(r: &Request, model: &str, max_output_tokens: u32) -> Vec<u8> {
    json!({
        "model": model,
        "store": false,
        "max_output_tokens": max_output_tokens,
        "instructions": format!("{}\n\n{}", r.instructions, r.catalogue),
        "input": r.input,
        "text": {"format": {
            "type": "json_schema",
            "name": "settings_proposal",
            "strict": true,
            "schema": prompt::schema(),
        }},
    })
    .to_string()
    .into_bytes()
}

/// The proposal and the usage in a Responses answer.
pub fn read_answer(bytes: &[u8]) -> (Option<Proposal>, Option<(u64, u64)>) {
    let Ok(v) = serde_json::from_slice::<Value>(bytes) else {
        return (None, None);
    };
    let tokens = |name: &str| v.get("usage")?.get(name)?.as_u64();
    let usage = tokens("input_tokens").zip(tokens("output_tokens"));
    let text: String = v
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect();
    (prompt::parse(&text), usage)
}

/// One POST on a connection: the status and the body, at most `max` bytes.
/// Errors say what went wrong, never what was sent or received.
pub async fn post<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    host: &str,
    path: &str,
    key: &str,
    body: &[u8],
    max: usize,
) -> Result<(u16, Vec<u8>), String> {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: oss-server/{}\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccept: application/json\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION"),
        body.len()
    );
    let io = |e: std::io::Error| format!("connection error: {}", e.kind());
    s.write_all(head.as_bytes()).await.map_err(io)?;
    s.write_all(body).await.map_err(io)?;
    s.flush().await.map_err(io)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let (status, len, chunked, head_len) = loop {
        let n = s.read(&mut chunk).await.map_err(io)?;
        if n == 0 {
            return Err("closed before answering".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut resp = httparse::Response::new(&mut headers);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(h)) => {
                let get = |name: &str| {
                    resp.headers
                        .iter()
                        .find(|x| x.name.eq_ignore_ascii_case(name))
                        .and_then(|x| std::str::from_utf8(x.value).ok())
                        .map(str::trim)
                };
                let len = match get("content-length") {
                    Some(v) => Some(
                        v.parse::<usize>()
                            .map_err(|_| "bad Content-Length".to_owned())?,
                    ),
                    None => None,
                };
                let chunked =
                    get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
                break (resp.code.unwrap_or(0), len, chunked, h);
            }
            Ok(httparse::Status::Partial) if buf.len() <= MAX_HEAD => {}
            _ => return Err("bad response".into()),
        }
    };
    if len.is_some_and(|l| l > max) {
        return Err("answer too large".into());
    }
    let mut body = buf.split_off(head_len);
    loop {
        if body.len() > max + if chunked { 4 * 1024 } else { 0 } {
            return Err("answer too large".into());
        }
        if !chunked && len.is_some_and(|l| body.len() >= l) {
            break;
        }
        if chunked && body.ends_with(b"0\r\n\r\n") {
            break;
        }
        let n = s.read(&mut chunk).await.map_err(io)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let body = if chunked {
        dechunk(&body, max).ok_or("bad or too large chunked answer")?
    } else {
        if let Some(l) = len {
            if body.len() < l {
                return Err("closed early".into());
            }
            body.truncate(l);
        }
        body
    };
    Ok((status, body))
}

/// A chunked body's data, at most `max` bytes; `None` when cut short,
/// malformed or too large.
fn dechunk(mut b: &[u8], max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let end = b.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&b[..end])
            .ok()?
            .split(';')
            .next()?
            .trim();
        let size = u64::from_str_radix(size, 16).ok()?;
        b = &b[end + 2..];
        if size == 0 {
            return Some(out);
        }
        let size = usize::try_from(size)
            .ok()
            .filter(|&n| n <= max - out.len())?;
        if b.len() < size + 2 || &b[size..size + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = r#"{"output":[{"type":"reasoning"},{"type":"message","content":[{"type":"output_text","text":"{\"say\":\"Done.\",\"changes\":[{\"section\":\"Ship1\",\"key\":\"InitialSpeed\",\"value\":\"2500\",\"why\":\"\"}]}"}]}],"usage":{"input_tokens":1200,"output_tokens":40}}"#;

    async fn serve(reply: Vec<u8>) -> (Result<(u16, Vec<u8>), String>, String) {
        let (client, mut server) = tokio::io::duplex(256 * 1024);
        let t = tokio::spawn(async move {
            let mut got = vec![0u8; 64 * 1024];
            let n = server.read(&mut got).await.expect("read");
            server.write_all(&reply).await.expect("write");
            drop(server);
            String::from_utf8_lossy(&got[..n]).into_owned()
        });
        let r = post(
            client,
            "api.example",
            "/v1/responses",
            "k-123",
            b"{}",
            MAX_ANSWER,
        )
        .await;
        (r, t.await.expect("join"))
    }

    #[tokio::test]
    async fn posts_with_the_key_and_reads_both_body_forms() {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{ANSWER}",
            ANSWER.len()
        );
        let (r, sent) = serve(reply.into_bytes()).await;
        assert!(sent.starts_with("POST /v1/responses HTTP/1.1\r\nHost: api.example\r\n"));
        assert!(sent.contains("\r\nAuthorization: Bearer k-123\r\n"));
        let (status, body) = r.expect("ok");
        assert_eq!(status, 200);
        let (p, usage) = read_answer(&body);
        assert_eq!(p.expect("proposal").changes[0].value, "2500");
        assert_eq!(usage, Some((1200, 40)));

        let (r, _) = serve(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec()).await;
        assert_eq!(r.expect("ok").1, b"abcde");
    }

    #[tokio::test]
    async fn too_large_or_cut_short_answers_fail_without_their_text() {
        let big = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_ANSWER + 1
        );
        assert_eq!(
            serve(big.into_bytes()).await.0,
            Err("answer too large".into())
        );
        let (r, _) =
            serve(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nsecret-ish".to_vec()).await;
        let e = r.expect_err("short");
        assert!(!e.contains("secret"), "{e}");
        let (r, _) = serve(b"HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n".to_vec()).await;
        assert_eq!(r.expect("answered").0, 500);
    }

    #[test]
    fn the_body_and_the_endpoint() {
        let r = Request {
            instructions: "I".into(),
            catalogue: "C".into(),
            input: "words".into(),
        };
        let v: Value = serde_json::from_slice(&body(&r, "gpt-4.1-mini", 500)).expect("json");
        assert_eq!(v["store"], false);
        assert_eq!(v["instructions"], "I\n\nC");
        assert_eq!(v["text"]["format"]["strict"], true);
        assert!(
            Hosted::new("k".into(), "m", "http://api.example/v1").is_err(),
            "https only"
        );
        let h = Hosted::new("k".into(), "m", "https://api.example:8443/v1/responses").expect("ok");
        assert_eq!(
            (h.host.as_str(), h.port, h.path.as_str()),
            ("api.example", 8443, "/v1/responses")
        );
        assert!(read_answer(b"not json").0.is_none());
    }

    #[test]
    fn the_key_file_holds_the_key_alone_and_errors_never_show_it() {
        let p = std::env::temp_dir().join(format!("assistant-key-{}", std::process::id()));
        std::fs::write(&p, "  sk-test-abc \n").expect("write");
        assert_eq!(load_key(&p).as_deref(), Ok("sk-test-abc"));
        std::fs::write(&p, "sk-test abc\n").expect("write");
        let e = load_key(&p).expect_err("two words");
        assert!(!e.contains("sk-test"), "{e}");
        std::fs::write(&p, "\n").expect("write");
        assert!(load_key(&p).is_err());
        let _ = std::fs::remove_file(&p);
        assert!(load_key(&p).is_err());
    }
}
