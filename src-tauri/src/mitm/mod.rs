//! Loopback MITM core.
//!
//! Plain HTTP/1.1 requests are forwarded in absolute-form, and CONNECT tunnels are
//! either kept opaque or terminated locally with a minted per-host certificate.
//! When a certificate cache is configured the engine reads the client's
//! ClientHello, mints a leaf for the SNI (or for the CONNECT authority when the
//! client speaks to an IP literal without SNI), completes the TLS handshake and
//! records every decrypted HTTP/1.1 exchange as a flow.
//!
//! Interception is best effort and always reversible: a bypassed host, a host the
//! local CA cannot sign, or a client that turns out not to speak TLS falls back to
//! the opaque byte tunnel with every byte already read replayed upstream. Bypassed,
//! failed and plain tunnelled connections record no flow, so no synthetic data is
//! ever reported. Intercepted streams negotiate `h2` or `http/1.1` through ALPN and
//! a cleartext HTTP/2 preface is served with the same pipeline. WebSocket upgrades
//! and `text/event-stream` responses are relayed without buffering the whole stream.
//! The active CA is also downloadable from the listener at
//! `http://traffic.studio/ca.crt` (PEM) or `/ca.der`. Captured flows are spooled to
//! disk and handed to the database through the same event contract the Python
//! sidecar uses.
use crate::domain::{now, ApiError, ApiResult};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{combinators::BoxBody, BodyExt, Full, Limited, StreamBody};
use hyper::{
    body::{Frame, Incoming},
    service::service_fn,
    HeaderMap, Request, Response, Version,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::SyncSender,
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
mod bypass;
mod ca;
mod hello;
mod hook;
mod pipeline;
#[cfg(test)]
mod tests;
mod tls;

// Crate-facing surface for `crate::capture`, which builds the cache and rule
// store outside these modules.
pub(crate) use ca::MitmCa;
pub(crate) use hook::{HookHeader, HookRequest, HookResponse};
pub(crate) use pipeline::{
    Pipeline, RequestOutcome, ResponseOutcome, RuleStore, SyntheticResponse,
};
pub(crate) use tls::{CertCache, DEFAULT_CAPACITY, DEFAULT_TTL};

/// Body limit shared with the sidecar's `body_size_limit=64m` setting.
pub const MAX_BODY: usize = 64 * 1024 * 1024;
/// Hard forwarding ceiling so a loopback client cannot exhaust memory.
const HARD_BODY_LIMIT: usize = 512 * 1024 * 1024;
const HEAD_LIMIT: usize = 64 * 1024;
/// Upper bound on the TLS bytes buffered while sniffing a CONNECT ClientHello.
const HELLO_LIMIT: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// WebSocket messages are relayed whole; this caps the memory a peer can pin.
const WS_MAX_MESSAGE: usize = 1024 * 1024;
/// SSE capture stops recording individual events after this many per stream.
const SSE_EVENT_LIMIT: usize = 10_000;
/// Largest single SSE event buffered before it is recorded.
const SSE_EVENT_MAX: usize = 1024 * 1024;
/// Bounded event queue; overflow is reported through `droppedEvents`.
pub const EVENT_QUEUE: usize = 128;
const ORIGIN_FORM_MESSAGE: &str = "Origin-form requests are not proxied. Point the client at this port as an HTTP proxy so requests arrive in absolute-form (http://host/path).";
const DECRYPTED_TARGET_MESSAGE: &str = "Decrypted HTTPS requests must use origin-form targets (for example GET /path?query) instead of absolute-form URLs.";
const TLS_MESSAGE: &str = "This port is the Traffic Studio capture proxy, not an HTTPS origin. HTTPS clients must send CONNECT; raw TLS on the listener port is rejected. CONNECT is intercepted only when the local CA is configured.";
const WS_H2_MESSAGE: &str = "WebSocket upgrades are supported over HTTP/1.1 only; HTTP/2 extended CONNECT is not relayed by the Rust capture core.";
/// A response body that may be fully buffered or streamed (SSE).
type ProxyBody = BoxBody<Bytes, io::Error>;
/// Configuration for a single loopback listener.
pub struct MitmConfig {
    pub port: u16,
    pub spool: PathBuf,
    pub events: SyncSender<Value>,
    /// Per-host leaf certificate cache. `Some` terminates CONNECT with TLS so the
    /// decrypted HTTP exchange can be recorded; `None` keeps every tunnel opaque.
    pub tls: Option<Arc<tls::CertCache>>,
    /// Host patterns that always stay opaque tunnels, even with TLS interception on.
    pub bypass: Vec<String>,
    /// Extra root trusted for upstream origins (self-signed test CAs only).
    pub upstream_ca: Option<reqwest::Certificate>,
    /// Ordered rule pipeline. `None` keeps the proxy rule-free (tests, v0 paths).
    pub rules: Option<Arc<pipeline::RuleStore>>,
}
/// Synchronous facade so Tauri commands can start the async core from a worker thread.
pub struct MitmEngine;
impl MitmEngine {
    pub fn start(config: MitmConfig) -> ApiResult<EngineHandle> {
        if !config.spool.is_dir() {
            std::fs::create_dir_all(&config.spool)?;
        }
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", config.port)).map_err(|error| {
                if error.kind() == io::ErrorKind::AddrInUse {
                    ApiError::new(
                        "conflict",
                        &format!(
                            "Loopback port {} is already in use. Choose another port.",
                            config.port
                        ),
                    )
                } else {
                    ApiError::new(
                        "runtime",
                        "The Rust capture core could not bind its loopback listener.",
                    )
                }
            })?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let healthy = Arc::new(AtomicBool::new(true));
        let flag = healthy.clone();
        let thread = std::thread::Builder::new()
            .name("traffic-studio-mitm".into())
            .spawn(move || run(listener, config, shutdown_rx, flag))
            .map_err(|_| {
                ApiError::new(
                    "runtime",
                    "The Rust capture core worker thread could not start.",
                )
            })?;
        Ok(EngineHandle {
            port,
            healthy,
            shutdown: Some(shutdown),
            thread: Some(thread),
        })
    }
}
/// Handle for a running core. Dropping it stops the listener.
pub struct EngineHandle {
    port: u16,
    healthy: Arc<AtomicBool>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl EngineHandle {
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
    /// Stop accepting, drop live connections and join the worker within ~3s.
    pub fn stop(&mut self) -> ApiResult<()> {
        if let Some(signal) = self.shutdown.take() {
            let _ = signal.send(());
        }
        if let Some(thread) = self.thread.take() {
            let started = Instant::now();
            while !thread.is_finished() && started.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
        self.healthy.store(false, Ordering::Release);
        Ok(())
    }
}
impl Drop for EngineHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
struct State {
    client: reqwest::Client,
    spool: PathBuf,
    events: SyncSender<Value>,
    /// `Some` terminates CONNECT with a minted certificate, `None` stays opaque.
    tls: Option<Arc<CertCache>>,
    /// Hosts that always stay opaque tunnels, even when interception is on.
    bypass: Vec<String>,
    /// Stage-ordered rules, atomically replaced when a revision is applied.
    rules: Arc<pipeline::RuleStore>,
    dropped: AtomicU64,
}
fn run(
    listener: std::net::TcpListener,
    config: MitmConfig,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
    healthy: Arc<AtomicBool>,
) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async move {
        let Ok(listener) = TcpListener::from_std(listener) else {
            return;
        };
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        if let Some(ca) = config.upstream_ca {
            builder = builder.add_root_certificate(ca);
        }
        let Ok(client) = builder.build() else {
            return;
        };
        let state = Arc::new(State {
            client,
            spool: config.spool,
            events: config.events,
            tls: config.tls,
            bypass: config.bypass,
            rules: config.rules.unwrap_or_else(pipeline::RuleStore::empty),
            dropped: AtomicU64::new(0),
        });
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let Ok((socket, peer)) = accepted else { break };
                    let state = state.clone();
                    connections.spawn(async move { serve(state, socket, peer).await; });
                }
            }
            while connections.try_join_next().is_some() {}
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    });
    healthy.store(false, Ordering::Release);
}
/// Split one client connection into a CONNECT tunnel, the CA download, an HTTP/2
/// prior-knowledge connection or HTTP/1.1 proxying.
async fn serve(state: Arc<State>, mut socket: TcpStream, peer: SocketAddr) {
    let mut first = [0u8; 1];
    match tokio::time::timeout(HEAD_TIMEOUT, socket.peek(&mut first)).await {
        Ok(Ok(1)) => {}
        _ => return,
    }
    if first[0] == 0x16 {
        reply(socket, 400, TLS_MESSAGE).await;
        return;
    }
    let Some(head) = read_head(&mut socket).await else {
        reply(socket, 400, "Malformed or oversized HTTP request head.").await;
        return;
    };
    if maybe_ca_request(&state, &head, &mut socket).await {
        return;
    }
    let line_end = head
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(head.len());
    let line = String::from_utf8_lossy(&head[..line_end]).to_string();
    if line.starts_with("PRI * HTTP/2") {
        // Prior-knowledge cleartext HTTP/2: replay the preface and let hyper parse it.
        let io = TokioIo::new(Prefixed::new(head, socket));
        let service = service_fn(move |request| proxy_http(state.clone(), peer, request, None));
        let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
        builder.enable_connect_protocol();
        let _ = builder.serve_connection(io, service).await;
        return;
    }
    if line.starts_with("CONNECT ") {
        tunnel(state, socket, peer, head).await;
        return;
    }
    let target = line.split_whitespace().nth(1).unwrap_or("");
    if target.starts_with('/') || target == "*" {
        reply(socket, 400, ORIGIN_FORM_MESSAGE).await;
        return;
    }
    if !target.starts_with("http://") && !target.starts_with("https://") {
        reply(
            socket,
            400,
            "Unsupported request target. The Rust capture core proxies absolute-form http:// requests and CONNECT tunnels.",
        )
        .await;
        return;
    }
    let io = TokioIo::new(Prefixed::new(head, socket));
    let service = service_fn(move |request| proxy_http(state.clone(), peer, request, None));
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(io, service)
        .with_upgrades()
        .await;
}
/// Bytes already consumed while classifying the connection, replayed to hyper.
struct Prefixed {
    prefix: io::Cursor<Vec<u8>>,
    inner: TcpStream,
}
impl Prefixed {
    fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix: io::Cursor::new(prefix),
            inner,
        }
    }
}
impl AsyncRead for Prefixed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        let position = this.prefix.position() as usize;
        let prefix = this.prefix.get_ref();
        if position < prefix.len() {
            let remaining = &prefix[position..];
            let count = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..count]);
            this.prefix.set_position((position + count) as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}
impl AsyncWrite for Prefixed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}
/// Routing for a request decrypted from an intercepted CONNECT tunnel.
struct HttpsTarget {
    /// `https://<authority>`, with the authority exactly as the client sent it.
    url_prefix: String,
    host: String,
    port: u16,
}
async fn read_head(socket: &mut TcpStream) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + HEAD_TIMEOUT;
    let mut head = Vec::with_capacity(1024);
    let mut buffer = [0u8; 4096];
    loop {
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Some(head);
        }
        if head.len() > HEAD_LIMIT {
            return None;
        }
        let read = tokio::time::timeout_at(deadline, socket.read(&mut buffer))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        head.extend_from_slice(&buffer[..read]);
    }
}
/// CONNECT: dial the authority, acknowledge, then either stay opaque or intercept.
///
/// The upstream is dialled before the client is answered, so an unreachable target
/// fails exactly like v0 did. With interception enabled the acknowledgement may
/// still degrade into that same opaque tunnel; every byte read from the client is
/// kept and replayed upstream on the way out.
async fn tunnel(state: Arc<State>, socket: TcpStream, peer: SocketAddr, head: Vec<u8>) {
    let end = head
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
        .unwrap_or(head.len());
    let line_end = head
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(end);
    let line = String::from_utf8_lossy(&head[..line_end]).to_string();
    let target = line.split_whitespace().nth(1).unwrap_or("");
    let Some((host, port)) = split_authority(target) else {
        reply(
            socket,
            400,
            "CONNECT requires a host:port authority target without credentials or paths.",
        )
        .await;
        return;
    };
    let mut socket = socket;
    // Bytes pipelined behind the CONNECT head are already part of the tunnel.
    let early = head[end..].to_vec();
    let Some(cache) = state.tls.clone() else {
        // Without interception the upstream is checked before the client is told the
        // tunnel is up, so unreachable targets fail with a 502 exactly like v0.
        let Some(upstream) = dial(&host, port).await else {
            reply(socket, 502, "Upstream CONNECT failed.").await;
            return;
        };
        if acknowledge(&mut socket).await {
            opaque_tunnel(socket, upstream, &early).await;
        }
        return;
    };
    if !acknowledge(&mut socket).await {
        return;
    }
    let (client_hello, buffered) = read_client_hello(&mut socket, early).await;
    let Some(client_hello) = client_hello else {
        return fallback_tunnel(socket, &host, port, &buffered).await;
    };
    // IP literals carry no SNI, so the CONNECT authority is the certificate name.
    let name = client_hello.sni.unwrap_or_else(|| host.to_string());
    if bypass::is_bypassed(&name, &state.bypass) {
        return fallback_tunnel(socket, &host, port, &buffered).await;
    }
    let Ok(config) = cache.server_config(&name) else {
        // A host that cannot be minted is tunnelled, never invented into a flow.
        return fallback_tunnel(socket, &host, port, &buffered).await;
    };
    let https = Arc::new(HttpsTarget {
        url_prefix: format!("https://{}", target),
        host: host.to_string(),
        port,
    });
    let handshake = tokio_rustls::TlsAcceptor::from(config).accept(Prefixed::new(buffered, socket));
    let tls = match tokio::time::timeout(CONNECT_TIMEOUT, handshake).await {
        Ok(Ok(stream)) => stream,
        // Nothing was decrypted, so there is nothing to record: close quietly.
        _ => return,
    };
    let service =
        service_fn(move |request| proxy_http(state.clone(), peer, request, Some(https.clone())));
    let h2 = tls.get_ref().1.alpn_protocol() == Some(&b"h2"[..]);
    let io = TokioIo::new(tls);
    if h2 {
        let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
        builder.enable_connect_protocol();
        let _ = builder.serve_connection(io, service).await;
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .with_upgrades()
            .await;
    }
}

/// Dial the CONNECT authority with the upstream timeout.
async fn dial(host: &str, port: u16) -> Option<TcpStream> {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await {
        Ok(Ok(stream)) => Some(stream),
        _ => None,
    }
}

/// Acknowledge the tunnel; a closed socket is the only signal left after a 502-less start.
async fn acknowledge(socket: &mut TcpStream) -> bool {
    socket
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_ok()
}

/// Interception was considered and declined after the acknowledgement: dial now and
/// keep the connection byte-for-byte opaque.
async fn fallback_tunnel(socket: TcpStream, host: &str, port: u16, replay: &[u8]) {
    let Some(upstream) = dial(host, port).await else {
        return;
    };
    opaque_tunnel(socket, upstream, replay).await;
}

/// Read from `socket` until a complete ClientHello is buffered.
///
/// Returns the parsed hello (only when the stream really is TLS) plus every byte
/// read, so the caller can replay the buffer upstream on any fallback. Buffering
/// stops at [`HELLO_LIMIT`] bytes and the whole sniffing phase is bounded by
/// [`HEAD_TIMEOUT`]; `None` means "not a usable ClientHello" and is never fatal.
async fn read_client_hello(
    socket: &mut TcpStream,
    seed: Vec<u8>,
) -> (Option<hello::ClientHello>, Vec<u8>) {
    let deadline = tokio::time::Instant::now() + HEAD_TIMEOUT;
    let mut buffer = seed;
    let mut chunk = [0u8; 4096];
    loop {
        match hello::parse_client_hello(&buffer) {
            Ok(parsed) => return (Some(parsed), buffer),
            Err(hello::HelloError::NeedMore) => {}
            Err(_) => return (None, buffer),
        }
        let room = HELLO_LIMIT.saturating_sub(buffer.len());
        if room == 0 {
            return (None, buffer);
        }
        let limit = room.min(chunk.len());
        let read = match tokio::time::timeout_at(deadline, socket.read(&mut chunk[..limit])).await {
            Ok(Ok(read)) if read > 0 => read,
            _ => return (None, buffer),
        };
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Keep the tunnel byte-for-byte: replay what was already read, then copy both ways.
async fn opaque_tunnel(mut socket: TcpStream, mut upstream: TcpStream, replay: &[u8]) {
    if !replay.is_empty() && upstream.write_all(replay).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
}
fn split_authority(target: &str) -> Option<(&str, u16)> {
    if target.is_empty()
        || target.len() > 1024
        || target.contains(['/', '\\', '@', '?', '#', ' ', '\t', '\r', '\n'])
    {
        return None;
    }
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        (host, tail.strip_prefix(':')?)
    } else {
        target.rsplit_once(':')?
    };
    if host.is_empty()
        || host.len() > 253
        || port.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        return None;
    }
    let port = port.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    Some((host, port))
}
async fn reply(mut socket: TcpStream, status: u16, message: &str) {
    reply_status(&mut socket, status, message).await;
    let _ = socket.shutdown().await;
}
async fn reply_status(socket: &mut TcpStream, status: u16, message: &str) {
    let reason = hyper::StatusCode::from_u16(status)
        .ok()
        .and_then(|code| code.canonical_reason())
        .unwrap_or("Error");
    let body = message.as_bytes();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body).await;
}
/// Serve the active root CA directly from the listener.
///
/// `http://traffic.studio/ca.crt` and `/ca.pem` return the PEM certificate,
/// `/ca.der` returns DER. Direct requests to the loopback listener are accepted
/// too (`Host: localhost` or `127.0.0.1`). These requests are never recorded.
/// Returns true when the request was answered.
async fn maybe_ca_request(state: &State, head: &[u8], socket: &mut TcpStream) -> bool {
    let end = head
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
        .unwrap_or(head.len());
    let request = String::from_utf8_lossy(&head[..end]);
    let mut lines = request.split("\r\n");
    let Some(request_line) = lines.next() else {
        return false;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" && method != "HEAD" {
        return false;
    }
    let (host, path) = if let Some(rest) = target.strip_prefix("http://") {
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, "/"),
        };
        let host = authority.split(':').next().unwrap_or(authority);
        (host.to_ascii_lowercase(), path.to_string())
    } else if target.starts_with('/') {
        let host = lines
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("host")
                    .then(|| value.trim().to_ascii_lowercase())
            })
            .map(|host| host.split(':').next().unwrap_or(host.as_str()).to_string())
            .unwrap_or_default();
        (host, target.to_string())
    } else {
        return false;
    };
    if !matches!(host.as_str(), "traffic.studio" | "localhost" | "127.0.0.1") {
        return false;
    }
    let (body, content_type, filename) = match path.as_str() {
        "/ca.crt" | "/ca.pem" | "/traffic-studio-ca.crt" => {
            let Some(cache) = state.tls.as_ref() else {
                reply_status(
                    socket,
                    404,
                    "TLS interception is not enabled, so no local CA is active.",
                )
                .await;
                let _ = socket.shutdown().await;
                return true;
            };
            (
                cache.ca().cert_pem().as_bytes().to_vec(),
                "application/x-pem-file",
                "traffic-studio-ca.crt",
            )
        }
        "/ca.der" | "/traffic-studio-ca.der" => {
            let Some(cache) = state.tls.as_ref() else {
                reply_status(
                    socket,
                    404,
                    "TLS interception is not enabled, so no local CA is active.",
                )
                .await;
                let _ = socket.shutdown().await;
                return true;
            };
            (
                cache.ca().cert_der().to_vec(),
                "application/pkix-cert",
                "traffic-studio-ca.der",
            )
        }
        _ => return false,
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"{filename}\"\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    if method == "GET" {
        let _ = socket.write_all(&body).await;
    }
    let _ = socket.shutdown().await;
    true
}
fn full_body(bytes: impl Into<Bytes>) -> ProxyBody {
    Full::new(bytes.into())
        .map_err(|never| io::Error::other(never))
        .boxed()
}
fn text(status: u16, message: &str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .header("connection", "close")
        .body(full_body(message.to_string()))
        .unwrap_or_else(|_| Response::new(full_body(Bytes::new())))
}
/// Forward one proxied request through the rule pipeline and record the flow.
///
/// `https` is set for a request decrypted from an intercepted CONNECT tunnel: the
/// target must then be origin-form and the effective URL is
/// `https://<authority><path?query>`. Absolute-form requests on the plaintext
/// listener carry their own URL instead.
async fn proxy_http(
    state: Arc<State>,
    peer: SocketAddr,
    mut request: Request<Incoming>,
    https: Option<Arc<HttpsTarget>>,
) -> Result<Response<ProxyBody>, std::convert::Infallible> {
    let started = Instant::now();
    let started_at = now();
    let version = format!("{:?}", request.version());
    let is_h2 = request.version() == Version::HTTP_2;
    let websocket = is_websocket_upgrade(&request);
    let on_upgrade = websocket.then(|| hyper::upgrade::on(&mut request));
    let method = request.method().clone();
    let original_headers = header_pairs(request.headers());
    // HTTP/2 extended CONNECT (`:protocol`) is not relayed. Reply explicitly so
    // clients see a real status instead of a reset stream.
    if is_h2 {
        if let Some(protocol) = request.extensions().get::<hyper::ext::Protocol>() {
            let url = match &https {
                Some(https) => format!(
                    "{}{}",
                    https.url_prefix,
                    request
                        .uri()
                        .path_and_query()
                        .map(|value| value.as_str())
                        .unwrap_or("/")
                ),
                None => request.uri().to_string(),
            };
            let (host, port) = match &https {
                Some(https) => (https.host.clone(), https.port),
                None => (
                    request.uri().host().unwrap_or_default().to_string(),
                    request.uri().port_u16().unwrap_or(80),
                ),
            };
            let message = if protocol.as_str().eq_ignore_ascii_case("websocket") {
                WS_H2_MESSAGE
            } else {
                "HTTP/2 extended CONNECT is not relayed by the Rust capture core."
            };
            publish(
                &state,
                flow_event(
                    &state,
                    started_at,
                    started,
                    &url,
                    method.as_str(),
                    &version,
                    Some(501),
                    &original_headers,
                    &[],
                    None,
                    None,
                    Some(message),
                    peer,
                    (&host, port),
                    Vec::new(),
                ),
            );
            return Ok(text(501, message));
        }
    }
    let (url, mut host, mut port) = match &https {
        Some(https) => {
            let uri = request.uri();
            // HTTP/1.1 decrypted requests are origin-form. HTTP/2 clients send
            // `:scheme`/`:authority`, which hyper folds into an absolute URI; accept
            // it only when it still names the CONNECT authority.
            if !uri.path().starts_with('/') {
                return Ok(text(400, DECRYPTED_TARGET_MESSAGE));
            }
            if let Some(scheme) = uri.scheme_str() {
                if !scheme.eq_ignore_ascii_case("https") {
                    return Ok(text(400, DECRYPTED_TARGET_MESSAGE));
                }
            }
            if let Some(authority) = uri.authority() {
                let host_matches = authority.host().eq_ignore_ascii_case(&https.host);
                let port_matches = authority.port_u16().map_or(true, |port| port == https.port);
                if !host_matches || !port_matches {
                    return Ok(text(400, DECRYPTED_TARGET_MESSAGE));
                }
            }
            let path = uri
                .path_and_query()
                .map(|value| value.as_str())
                .unwrap_or("/");
            (
                format!("{}{}", https.url_prefix, path),
                https.host.clone(),
                https.port,
            )
        }
        None => {
            let target = request.uri().clone();
            if target.scheme_str() != Some("http") {
                return Ok(text(
                    400,
                    "Unsupported absolute-form target. Only http:// requests are forwarded directly; HTTPS must be tunnelled with CONNECT.",
                ));
            }
            let Some(host) = target.host().map(str::to_owned) else {
                return Ok(text(400, "Proxy request is missing a host."));
            };
            let port = target.port_u16().unwrap_or(80);
            (target.to_string(), host, port)
        }
    };
    let body = match Limited::new(request.into_body(), HARD_BODY_LIMIT)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return Ok(text(
                413,
                "Request body exceeds the Rust capture core v0 forwarding limit.",
            ))
        }
    };
    let mut outgoing =
        HookRequest::from_parts(method.as_str(), &url, original_headers.clone(), &body);
    let pipeline = state.rules.snapshot();
    let mut trace = Vec::new();
    let mut synthetic = match pipeline
        .apply_request(&state.client, &mut outgoing, &mut trace)
        .await
    {
        RequestOutcome::Forward => None,
        RequestOutcome::Respond(response) => Some(response),
        RequestOutcome::Drop => {
            publish(
                &state,
                flow_event(
                    &state,
                    started_at,
                    started,
                    &outgoing.url,
                    &outgoing.method,
                    &version,
                    None,
                    &outgoing.headers,
                    &[],
                    spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                        .ok()
                        .flatten(),
                    None,
                    Some("Request dropped by rule"),
                    peer,
                    (&host, port),
                    trace,
                ),
            );
            return Ok(text(502, "Request dropped by capture rule."));
        }
    };
    if let Some(target) = server_of(&outgoing.url) {
        host = target.0;
        port = target.1;
    }
    sync_host_header(&mut outgoing);
    if let Some(on_upgrade) = on_upgrade {
        if is_h2 {
            let mut event = flow_event(
                &state,
                started_at,
                started,
                &outgoing.url,
                &outgoing.method,
                &version,
                Some(501),
                &outgoing.headers,
                &[],
                spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                    .ok()
                    .flatten(),
                None,
                Some(WS_H2_MESSAGE),
                peer,
                (&host, port),
                trace,
            );
            event["tunnel"] = json!("websocket");
            publish(&state, event);
            return Ok(text(501, WS_H2_MESSAGE));
        }
        if synthetic.is_none() {
            return Ok(websocket_proxy(
                state,
                peer,
                on_upgrade,
                outgoing,
                original_headers,
                version,
                started_at,
                started,
                (host, port),
                trace,
            )
            .await);
        }
    }
    if synthetic.is_none() {
        let Ok(method) = reqwest::Method::from_bytes(outgoing.method.as_bytes()) else {
            publish(
                &state,
                flow_event(
                    &state,
                    started_at,
                    started,
                    &outgoing.url,
                    &outgoing.method,
                    &version,
                    None,
                    &outgoing.headers,
                    &[],
                    None,
                    None,
                    Some("Rule produced an invalid request"),
                    peer,
                    (&host, port),
                    trace,
                ),
            );
            return Ok(text(502, "Rule produced an invalid request."));
        };
        let Ok(url) = reqwest::Url::parse(&outgoing.url) else {
            publish(
                &state,
                flow_event(
                    &state,
                    started_at,
                    started,
                    &outgoing.url,
                    &outgoing.method,
                    &version,
                    None,
                    &outgoing.headers,
                    &[],
                    None,
                    None,
                    Some("Rule produced an invalid request"),
                    peer,
                    (&host, port),
                    trace,
                ),
            );
            return Ok(text(502, "Rule produced an invalid request."));
        };
        let mut outbound = state.client.request(method, url);
        for header in &outgoing.headers {
            if is_request_hop(&header.key) {
                continue;
            }
            outbound = outbound.header(&header.key, &header.value);
        }
        let response = match outbound.body(outgoing.body_bytes()).send().await {
            Ok(response) => response,
            Err(_) => {
                publish(
                    &state,
                    flow_event(
                        &state,
                        started_at,
                        started,
                        &outgoing.url,
                        &outgoing.method,
                        &version,
                        None,
                        &outgoing.headers,
                        &[],
                        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                            .ok()
                            .flatten(),
                        None,
                        Some("Upstream transport failed"),
                        peer,
                        (&host, port),
                        trace,
                    ),
                );
                return Ok(text(502, "Upstream transport failed."));
            }
        };
        let status = response.status().as_u16();
        let response_headers = header_pairs(response.headers());
        if is_event_stream(&response_headers) {
            return Ok(sse_proxy(
                state,
                peer,
                pipeline.clone(),
                outgoing,
                response,
                status,
                response_headers,
                version,
                started_at,
                started,
                (host, port),
                trace,
            )
            .await);
        }
        let response_body = match read_response_body(response).await {
            Ok(bytes) => bytes,
            Err(()) => {
                publish(
                    &state,
                    flow_event(
                        &state,
                        started_at,
                        started,
                        &outgoing.url,
                        &outgoing.method,
                        &version,
                        None,
                        &outgoing.headers,
                        &response_headers,
                        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                            .ok()
                            .flatten(),
                        None,
                        Some("Upstream response exceeded the forwarding limit"),
                        peer,
                        (&host, port),
                        trace,
                    ),
                );
                return Ok(text(
                    502,
                    "Upstream response exceeded the Rust capture core v0 forwarding limit.",
                ));
            }
        };
        synthetic = Some(SyntheticResponse {
            status,
            headers: response_headers,
            body: response_body.to_vec(),
        });
    }
    let mut response_parts = match synthetic {
        Some(response) => {
            HookResponse::from_parts(response.status, response.headers, &response.body)
        }
        None => unreachable!("the forwarding branch always yields a response"),
    };
    let (status, response_headers, response_body) =
        match pipeline.apply_response(&outgoing, &mut response_parts, &mut trace) {
            ResponseOutcome::Continue => {
                let body = response_parts.body_bytes();
                (response_parts.status, response_parts.headers, body)
            }
            ResponseOutcome::Respond(response) => {
                (response.status, response.headers, response.body)
            }
            ResponseOutcome::Drop => {
                publish(
                    &state,
                    flow_event(
                        &state,
                        started_at,
                        started,
                        &outgoing.url,
                        &outgoing.method,
                        &version,
                        Some(response_parts.status),
                        &outgoing.headers,
                        &response_parts.headers,
                        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                            .ok()
                            .flatten(),
                        None,
                        Some("Response dropped by rule"),
                        peer,
                        (&host, port),
                        trace,
                    ),
                );
                return Ok(text(502, "Response dropped by capture rule."));
            }
        };
    // Rule-based AES decryption applies to the *recorded* copy only: the bytes
    // relayed to the client stay untouched. Failures fail open with a
    // `<id>:decrypt-error` trace entry. Without decrypt rules the body is not
    // copied again.
    let (recorded_request_body, recorded_response_body) = if pipeline.has_decryptors() {
        let recorded_response =
            HookResponse::from_parts(status, response_headers.clone(), &response_body);
        let decrypted =
            pipeline.decrypt_for_record(&outgoing, Some(&recorded_response), &mut trace);
        (
            decrypted.request.unwrap_or_else(|| outgoing.body_bytes()),
            decrypted.response.unwrap_or_else(|| response_body.clone()),
        )
    } else {
        (outgoing.body_bytes(), response_body.clone())
    };
    let request_body = spool_body(&state.spool, &recorded_request_body, MAX_BODY)
        .ok()
        .flatten();
    let response_body_ref = spool_body(&state.spool, &recorded_response_body, MAX_BODY)
        .ok()
        .flatten();
    publish(
        &state,
        flow_event(
            &state,
            started_at,
            started,
            &outgoing.url,
            &outgoing.method,
            &version,
            Some(status),
            &outgoing.headers,
            &response_headers,
            request_body,
            response_body_ref,
            None,
            peer,
            (&host, port),
            trace,
        ),
    );
    let mut builder = Response::builder().status(status);
    for header in &response_headers {
        if is_response_hop(&header.key) {
            continue;
        }
        builder = builder.header(&header.key, &header.value);
    }
    Ok(builder
        .body(full_body(response_body))
        .unwrap_or_else(|_| text(502, "Upstream response could not be relayed.")))
}
/// True when the request asks to switch protocols to WebSocket.
fn is_websocket_upgrade(request: &Request<Incoming>) -> bool {
    let upgrade = request
        .headers()
        .get(hyper::header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("websocket"))
        });
    let connection = request
        .headers()
        .get(hyper::header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    upgrade && connection && request.headers().contains_key("sec-websocket-key")
}
fn is_event_stream(headers: &[HookHeader]) -> bool {
    headers.iter().any(|header| {
        header.key.eq_ignore_ascii_case("content-type")
            && header
                .value
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
    })
}
/// Map a proxied HTTP URL to the equivalent WebSocket URL.
fn websocket_url(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("https://") {
        Some(format!("wss://{rest}"))
    } else if let Some(rest) = url.strip_prefix("http://") {
        Some(format!("ws://{rest}"))
    } else if url.starts_with("wss://") || url.starts_with("ws://") {
        Some(url.to_string())
    } else {
        None
    }
}
/// Headers that are re-created by the upstream WebSocket handshake and must not be
/// duplicated from the client request.
fn is_ws_forward_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "upgrade"
            | "sec-websocket-key"
            | "sec-websocket-version"
            | "sec-websocket-extensions"
            | "content-length"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "proxy-connection"
    )
}
/// Relay a client WebSocket upgrade to the upstream and record every message.
#[allow(clippy::too_many_arguments)]
async fn websocket_proxy(
    state: Arc<State>,
    peer: SocketAddr,
    on_upgrade: hyper::upgrade::OnUpgrade,
    outgoing: HookRequest,
    client_headers: Vec<HookHeader>,
    protocol: String,
    started_at: i64,
    started: Instant,
    server: (String, u16),
    trace: Vec<String>,
) -> Response<ProxyBody> {
    let Some(client_key) = client_headers
        .iter()
        .find(|header| header.key.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|header| header.value.clone())
    else {
        return text(400, "WebSocket upgrade is missing Sec-WebSocket-Key.");
    };
    let Some(upstream_url) = websocket_url(&outgoing.url) else {
        return text(
            400,
            "WebSocket upgrades require an http:// or https:// target.",
        );
    };
    // `tungstenite` validates an explicit request and rejects it unless every
    // mandatory handshake header is present. Derive them from the client and the
    // upstream target instead of forwarding the originals verbatim.
    let Some(authority) = upstream_url
        .parse::<hyper::Uri>()
        .ok()
        .and_then(|uri| uri.authority().map(|authority| authority.to_string()))
    else {
        return text(400, "WebSocket upstream target has no authority.");
    };
    let mut builder = Request::builder()
        .method("GET")
        .uri(&upstream_url)
        .header("host", authority)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", &client_key);
    for header in &outgoing.headers {
        if is_ws_forward_header(&header.key) {
            builder = builder.header(&header.key, &header.value);
        }
    }
    let Ok(upstream_request) = builder.body(()) else {
        return text(400, "WebSocket handshake headers could not be rebuilt.");
    };
    let (upstream_stream, upstream_response) = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(upstream_request),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => {
            publish(
                &state,
                flow_event(
                    &state,
                    started_at,
                    started,
                    &outgoing.url,
                    &outgoing.method,
                    &protocol,
                    None,
                    &outgoing.headers,
                    &[],
                    spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                        .ok()
                        .flatten(),
                    None,
                    Some("WebSocket upstream handshake failed"),
                    peer,
                    (&server.0, server.1),
                    trace,
                ),
            );
            return text(502, "WebSocket upstream handshake failed.");
        }
    };
    let accept =
        tokio_tungstenite::tungstenite::handshake::derive_accept_key(client_key.as_bytes());
    let mut response_headers = header_pairs(upstream_response.headers());
    // The proxy terminates the handshake, so its accept value must be derived from
    // the client key. Extensions negotiated with the upstream are not forwarded.
    response_headers.retain(|header| {
        !header.key.eq_ignore_ascii_case("sec-websocket-accept")
            && !header.key.eq_ignore_ascii_case("sec-websocket-extensions")
    });
    response_headers.push(HookHeader {
        key: "upgrade".into(),
        value: "websocket".into(),
    });
    response_headers.push(HookHeader {
        key: "connection".into(),
        value: "Upgrade".into(),
    });
    response_headers.push(HookHeader {
        key: "sec-websocket-accept".into(),
        value: accept.clone(),
    });
    let mut event = flow_event(
        &state,
        started_at,
        started,
        &outgoing.url,
        &outgoing.method,
        &protocol,
        Some(101),
        &outgoing.headers,
        &response_headers,
        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
            .ok()
            .flatten(),
        None,
        None,
        peer,
        (&server.0, server.1),
        trace,
    );
    event["tunnel"] = json!("websocket");
    let flow_id = event["id"].as_str().unwrap_or_default().to_string();
    publish(&state, event);
    tokio::spawn(async move {
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(WS_MAX_MESSAGE))
            .max_frame_size(Some(WS_MAX_MESSAGE));
        let client = tokio_tungstenite::WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            Some(config),
        )
        .await;
        relay_websocket(state, flow_id, client, upstream_stream).await;
    });
    let mut response = Response::builder()
        .status(101)
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-accept", accept);
    if let Some(subprotocol) = response_headers
        .iter()
        .find(|header| header.key.eq_ignore_ascii_case("sec-websocket-protocol"))
    {
        response = response.header("sec-websocket-protocol", &subprotocol.value);
    }
    response
        .body(full_body(Bytes::new()))
        .unwrap_or_else(|_| text(502, "WebSocket upgrade could not be relayed."))
}
async fn relay_websocket<C, U>(
    state: Arc<State>,
    flow_id: String,
    client: tokio_tungstenite::WebSocketStream<C>,
    upstream: tokio_tungstenite::WebSocketStream<U>,
) where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    U: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (client_sink, client_stream) = client.split();
    let (upstream_sink, upstream_stream) = upstream.split();
    let to_upstream = relay_direction(
        state.clone(),
        flow_id.clone(),
        "request",
        client_stream,
        upstream_sink,
    );
    let to_client = relay_direction(state, flow_id, "response", upstream_stream, client_sink);
    let _ = tokio::join!(to_upstream, to_client);
}
async fn relay_direction<S, K>(
    state: Arc<State>,
    flow_id: String,
    direction: &'static str,
    mut incoming: S,
    mut outgoing: K,
) where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
    K: futures_util::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    while let Some(item) = incoming.next().await {
        let Ok(message) = item else {
            break;
        };
        record_frame(&state, &flow_id, direction, &message);
        if outgoing.send(message).await.is_err() {
            break;
        }
    }
    let _ = outgoing.close().await;
}
fn record_frame(
    state: &State,
    flow_id: &str,
    direction: &str,
    message: &tokio_tungstenite::tungstenite::Message,
) {
    use tokio_tungstenite::tungstenite::Message;
    let (opcode, data) = match message {
        Message::Text(text) => (1u8, text.as_str().as_bytes().to_vec()),
        Message::Binary(bytes) => (2, bytes.to_vec()),
        Message::Ping(bytes) => (9, bytes.to_vec()),
        Message::Pong(bytes) => (10, bytes.to_vec()),
        Message::Close(frame) => (
            8,
            frame
                .as_ref()
                .map(|frame| frame.reason.as_str().as_bytes().to_vec())
                .unwrap_or_default(),
        ),
        Message::Frame(_) => return,
    };
    let body = spool_body(&state.spool, &data, MAX_BODY).ok().flatten();
    let mut event = json!({
        "type": "frame",
        "id": uuid::Uuid::new_v4().to_string(),
        "flowId": flow_id,
        "direction": direction,
        "opcode": opcode,
        "timestamp": now(),
        "stream": "websocket",
    });
    if let Some(body) = body {
        event["body"] = body;
    }
    publish(state, event);
}
/// One parsed server-sent event, ready to be spooled.
struct SseEvent {
    event: String,
    id: String,
    data: Vec<u8>,
}
/// Incremental, bounded SSE parser. It never buffers more than one event.
#[derive(Default)]
struct SseCapture {
    buffer: Vec<u8>,
    data: Vec<String>,
    event: String,
    id: String,
    size: usize,
    seen: usize,
}
impl SseCapture {
    fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        let mut output = Vec::new();
        for byte in bytes {
            if *byte == b'\n' {
                let mut line = std::mem::take(&mut self.buffer);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.handle_line(&line, &mut output);
            } else {
                self.buffer.push(*byte);
                if self.buffer.len() > SSE_EVENT_MAX {
                    self.buffer.clear();
                    self.data.clear();
                    self.size = 0;
                }
            }
        }
        output
    }
    fn finish(&mut self) -> Vec<SseEvent> {
        let mut output = Vec::new();
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.handle_line(&line, &mut output);
        }
        self.dispatch(&mut output);
        output
    }
    fn handle_line(&mut self, line: &[u8], output: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(output);
            return;
        }
        if line[0] == b':' {
            return;
        }
        let text = String::from_utf8_lossy(line);
        let (field, value) = match text.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (text.as_ref(), ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                self.size += value.len();
                self.data.push(value.to_string());
            }
            "id" => self.id = value.to_string(),
            _ => {}
        }
        if self.size > SSE_EVENT_MAX {
            self.buffer.clear();
            self.data.clear();
            self.size = 0;
        }
    }
    fn dispatch(&mut self, output: &mut Vec<SseEvent>) {
        if self.data.is_empty() {
            self.event.clear();
            self.id.clear();
            return;
        }
        if self.seen < SSE_EVENT_LIMIT {
            output.push(SseEvent {
                event: std::mem::take(&mut self.event),
                id: std::mem::take(&mut self.id),
                data: self.data.join("\n").into_bytes(),
            });
        }
        self.seen += 1;
        self.data.clear();
        self.size = 0;
        self.event.clear();
        self.id.clear();
    }
}
fn publish_sse(state: &State, flow_id: &str, event: SseEvent) {
    let body = spool_body(&state.spool, &event.data, MAX_BODY)
        .ok()
        .flatten();
    let mut frame = json!({
        "type": "frame",
        "id": uuid::Uuid::new_v4().to_string(),
        "flowId": flow_id,
        "direction": "response",
        "opcode": 1,
        "timestamp": now(),
        "stream": "sse",
        "event": event.event,
        "lastEventId": event.id,
    });
    if let Some(body) = body {
        frame["body"] = body;
    }
    publish(state, frame);
}
/// Relay an SSE response without buffering the stream, recording bounded events.
#[allow(clippy::too_many_arguments)]
async fn sse_proxy(
    state: Arc<State>,
    peer: SocketAddr,
    pipeline: Arc<Pipeline>,
    outgoing: HookRequest,
    response: reqwest::Response,
    status: u16,
    response_headers: Vec<HookHeader>,
    protocol: String,
    started_at: i64,
    started: Instant,
    server: (String, u16),
    mut trace: Vec<String>,
) -> Response<ProxyBody> {
    // Response rules see the head with an empty body: body rewrites cannot apply
    // to an unbounded stream, but status/header rules still do.
    let mut parts = HookResponse::from_parts(status, response_headers, &[]);
    let (status, response_headers) =
        match pipeline.apply_response(&outgoing, &mut parts, &mut trace) {
            ResponseOutcome::Continue => (parts.status, parts.headers),
            ResponseOutcome::Respond(synthetic) => {
                publish(
                    &state,
                    flow_event(
                        &state,
                        started_at,
                        started,
                        &outgoing.url,
                        &outgoing.method,
                        &protocol,
                        Some(synthetic.status),
                        &outgoing.headers,
                        &synthetic.headers,
                        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                            .ok()
                            .flatten(),
                        spool_body(&state.spool, &synthetic.body, MAX_BODY)
                            .ok()
                            .flatten(),
                        None,
                        peer,
                        (&server.0, server.1),
                        trace,
                    ),
                );
                let mut builder = Response::builder().status(synthetic.status);
                for header in &synthetic.headers {
                    if is_response_hop(&header.key) {
                        continue;
                    }
                    builder = builder.header(&header.key, &header.value);
                }
                return builder
                    .body(full_body(synthetic.body))
                    .unwrap_or_else(|_| text(502, "Rule response could not be relayed."));
            }
            ResponseOutcome::Drop => {
                publish(
                    &state,
                    flow_event(
                        &state,
                        started_at,
                        started,
                        &outgoing.url,
                        &outgoing.method,
                        &protocol,
                        Some(parts.status),
                        &outgoing.headers,
                        &parts.headers,
                        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
                            .ok()
                            .flatten(),
                        None,
                        Some("Response dropped by rule"),
                        peer,
                        (&server.0, server.1),
                        trace,
                    ),
                );
                return text(502, "Response dropped by capture rule.");
            }
        };
    let mut event = flow_event(
        &state,
        started_at,
        started,
        &outgoing.url,
        &outgoing.method,
        &protocol,
        Some(status),
        &outgoing.headers,
        &response_headers,
        spool_body(&state.spool, &outgoing.body_bytes(), MAX_BODY)
            .ok()
            .flatten(),
        None,
        None,
        peer,
        (&server.0, server.1),
        trace,
    );
    event["streaming"] = json!("sse");
    let flow_id = event["id"].as_str().unwrap_or_default().to_string();
    publish(&state, event);
    let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
    let stream_state = state.clone();
    tokio::spawn(async move {
        let mut stream = response.bytes_stream();
        let mut parser = SseCapture::default();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if tx.send(Ok(bytes.clone())).await.is_err() {
                        break;
                    }
                    for event in parser.push(&bytes) {
                        publish_sse(&stream_state, &flow_id, event);
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(io::Error::other(error))).await;
                    break;
                }
            }
        }
        for event in parser.finish() {
            publish_sse(&stream_state, &flow_id, event);
        }
    });
    let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item.map(Frame::data), rx))
    });
    let mut builder = Response::builder().status(status);
    for header in &response_headers {
        if is_response_hop(&header.key) || header.key.eq_ignore_ascii_case("content-length") {
            continue;
        }
        builder = builder.header(&header.key, &header.value);
    }
    builder
        .body(http_body_util::BodyExt::boxed(StreamBody::new(body_stream)))
        .unwrap_or_else(|_| text(502, "Upstream event stream could not be relayed."))
}
#[allow(clippy::too_many_arguments)]
fn flow_event(
    state: &State,
    started_at: i64,
    started: Instant,
    url: &str,
    method: &str,
    protocol: &str,
    status: Option<u16>,
    request_headers: &[HookHeader],
    response_headers: &[HookHeader],
    request_body: Option<Value>,
    response_body: Option<Value>,
    error: Option<&str>,
    peer: SocketAddr,
    server: (&str, u16),
    trace: Vec<String>,
) -> Value {
    let mut event = json!({
        "type": "flow",
        "id": uuid::Uuid::new_v4().to_string(),
        "url": url,
        "method": method,
        "protocol": protocol,
        "status": status,
        "startedAt": started_at,
        "durationMs": started.elapsed().as_millis() as i64,
        "requestHeaders": header_values(request_headers),
        "responseHeaders": header_values(response_headers),
        "error": error,
        "trace": trace,
        "clientAddress": [peer.ip().to_string(), peer.port()],
        "app": crate::platform::attribution::application_for_peer(peer),
        "serverAddress": [server.0, server.1],
        "droppedEvents": state.dropped.load(Ordering::Relaxed),
    });
    if let Some(body) = request_body {
        event["requestBody"] = body;
    }
    if let Some(body) = response_body {
        event["responseBody"] = body;
    }
    event
}
fn publish(state: &State, event: Value) {
    if state.events.try_send(event).is_err() {
        state.dropped.fetch_add(1, Ordering::Relaxed);
    }
}
async fn read_response_body(response: reqwest::Response) -> Result<Bytes, ()> {
    let mut stream = response.bytes_stream();
    let mut collected = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ())?;
        if collected.len() + chunk.len() > HARD_BODY_LIMIT {
            return Err(());
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(collected))
}
fn header_pairs(headers: &HeaderMap) -> Vec<HookHeader> {
    headers
        .iter()
        .map(|(name, value)| HookHeader {
            key: name.as_str().to_string(),
            value: String::from_utf8_lossy(value.as_bytes()).to_string(),
        })
        .collect()
}
fn header_values(headers: &[HookHeader]) -> Vec<Value> {
    headers
        .iter()
        .map(|header| json!({ "key": header.key, "value": header.value }))
        .collect()
}
fn server_of(url: &str) -> Option<(String, u16)> {
    let url = reqwest::Url::parse(url).ok()?;
    Some((url.host_str()?.to_string(), url.port_or_known_default()?))
}
/// Keep the recorded `host` header consistent with a rule-mapped URL.
fn sync_host_header(request: &mut HookRequest) {
    let Ok(url) = reqwest::Url::parse(&request.url) else {
        return;
    };
    let Some(host) = url.host_str() else {
        return;
    };
    let value = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    request
        .headers
        .retain(|header| !header.key.eq_ignore_ascii_case("host"));
    request.headers.push(HookHeader {
        key: "host".into(),
        value,
    });
}
fn is_request_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "proxy-connection"
            | "keep-alive"
            | "transfer-encoding"
            | "content-length"
            | "upgrade"
            | "te"
            | "trailer"
            | "proxy-authenticate"
    )
}
fn is_response_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "content-length"
            | "connection"
            | "proxy-connection"
            | "keep-alive"
            | "transfer-encoding"
            | "upgrade"
            | "te"
            | "trailer"
            | "proxy-authenticate"
    )
}
/// Spool a body exactly like the sidecar: `<sha256>` file, or an `unavailable` marker.
fn spool_body(root: &Path, data: &[u8], limit: usize) -> ApiResult<Option<Value>> {
    if data.is_empty() {
        return Ok(None);
    }
    if data.len() > limit {
        return Ok(Some(json!({
            "unavailable": "Body exceeds capture limit",
            "size": data.len(),
        })));
    }
    let digest = format!("{:x}", Sha256::digest(data));
    let target = root.join(&digest);
    if !target.exists() {
        let temporary = root.join(format!("{}.partial", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, data)?;
        std::fs::rename(&temporary, &target)?;
    }
    Ok(Some(json!({"sha256": digest, "size": data.len()})))
}
