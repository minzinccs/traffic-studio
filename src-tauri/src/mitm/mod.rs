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
//! ever reported. HTTP/2 is not supported: intercepted streams are limited to
//! `http/1.1` through ALPN, and a cleartext HTTP/2 preface is rejected. Captured
//! HTTP flows are spooled to disk and handed to the database through the same
//! event contract the Python sidecar uses.
use crate::domain::{now, ApiError, ApiResult};
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, service::service_fn, HeaderMap, Request, Response};
use hyper_util::rt::TokioIo;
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
/// Bounded event queue; overflow is reported through `droppedEvents`.
pub const EVENT_QUEUE: usize = 128;
const ORIGIN_FORM_MESSAGE: &str = "Origin-form requests are not proxied. Point the client at this port as an HTTP proxy so requests arrive in absolute-form (http://host/path).";
const DECRYPTED_TARGET_MESSAGE: &str = "Decrypted HTTPS requests must use origin-form targets (for example GET /path?query) instead of absolute-form URLs.";
const TLS_MESSAGE: &str = "This port is the Traffic Studio capture proxy, not an HTTPS origin. HTTPS clients must send CONNECT; raw TLS on the listener port is rejected. CONNECT is intercepted only when the local CA is configured, and HTTP/2 is not supported.";
/// Configuration for a single loopback listener.
pub struct MitmConfig {
    pub port: u16,
    pub spool: PathBuf,
    pub events: SyncSender<Value>,
    /// Per-host leaf certificate cache. `Some` terminates CONNECT with TLS so the
    /// decrypted HTTP/1.1 exchange can be recorded; `None` keeps every tunnel opaque.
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
/// Split one client connection into a CONNECT tunnel, a 400 reply or HTTP/1.1 proxying.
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
    let line_end = head
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(head.len());
    let line = String::from_utf8_lossy(&head[..line_end]).to_string();
    if line.starts_with("PRI * HTTP/2") {
        reply(
            socket,
            400,
            "HTTP/2 is not supported by the Rust capture core; send HTTP/1.1 proxy requests.",
        )
        .await;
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
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .await;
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
    let _ = socket.shutdown().await;
}
fn text(status: u16, message: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .header("connection", "close")
        .body(Full::new(Bytes::from(message.to_string())))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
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
    request: Request<Incoming>,
    https: Option<Arc<HttpsTarget>>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let started = Instant::now();
    let started_at = now();
    let version = format!("{:?}", request.version());
    let method = request.method().clone();
    let original_headers = header_pairs(request.headers());
    let (url, mut host, mut port) = match &https {
        Some(https) => {
            let uri = request.uri();
            if uri.scheme().is_some() || uri.authority().is_some() || !uri.path().starts_with('/') {
                return Ok(text(400, DECRYPTED_TARGET_MESSAGE));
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
    let mut outgoing = HookRequest::from_parts(method.as_str(), &url, original_headers, &body);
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
        .body(Full::new(Bytes::from(response_body)))
        .unwrap_or_else(|_| text(502, "Upstream response could not be relayed.")))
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
