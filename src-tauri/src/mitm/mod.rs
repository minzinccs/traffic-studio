//! Loopback MITM core v0.
//!
//! Scope is deliberately narrow: plain HTTP/1.1 forwarding in absolute-form and
//! CONNECT tunnelling. There is no TLS interception, no rule pipeline and no
//! breakpoint support yet. Captured HTTP flows are spooled to disk and handed to
//! the database through the same event contract the Python sidecar uses.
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
#[cfg(test)]
mod tests;
mod tls;

/// Body limit shared with the sidecar's `body_size_limit=64m` setting.
pub const MAX_BODY: usize = 64 * 1024 * 1024;
/// Hard forwarding ceiling so a loopback client cannot exhaust memory.
const HARD_BODY_LIMIT: usize = 512 * 1024 * 1024;
const HEAD_LIMIT: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded event queue; overflow is reported through `droppedEvents`.
pub const EVENT_QUEUE: usize = 128;
const ORIGIN_FORM_MESSAGE: &str = "Origin-form requests are not proxied. Point the client at this port as an HTTP proxy so requests arrive in absolute-form (http://host/path).";
const TLS_MESSAGE: &str = "This port is an HTTP proxy for the Rust capture core. TLS interception is not implemented: HTTPS clients must use CONNECT.";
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
        tunnel(socket, head).await;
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
    let service = service_fn(move |request| proxy_http(state.clone(), peer, request));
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
/// CONNECT is a byte tunnel: no HTTP flow is recorded because nothing is decrypted.
async fn tunnel(socket: TcpStream, head: Vec<u8>) {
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
    let upstream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await;
    let mut upstream = match upstream {
        Ok(Ok(stream)) => stream,
        _ => {
            reply(socket, 502, "Upstream CONNECT failed.").await;
            return;
        }
    };
    let mut socket = socket;
    if socket
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    if head.len() > end && upstream.write_all(&head[end..]).await.is_err() {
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
/// Forward one absolute-form request with reqwest and record the resulting flow.
async fn proxy_http(
    state: Arc<State>,
    peer: SocketAddr,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let started = Instant::now();
    let started_at = now();
    let method = request.method().clone();
    let version = format!("{:?}", request.version());
    let target = request.uri().clone();
    let request_headers = header_items(request.headers());
    let header_map = request.headers().clone();
    if target.scheme_str() != Some("http") {
        return Ok(text(
            400,
            "Unsupported absolute-form target. Only http:// requests are forwarded; HTTPS is tunnelled via CONNECT and is not recorded.",
        ));
    }
    let Some(host) = target.host().map(str::to_owned) else {
        return Ok(text(400, "Proxy request is missing a host."));
    };
    let port = target.port_u16().unwrap_or(80);
    let url = target.to_string();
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
    let request_body = spool_body(&state.spool, &body, MAX_BODY).ok().flatten();
    let mut outbound = state.client.request(method.clone(), url.as_str());
    for (name, value) in header_map.iter() {
        if is_request_hop(name.as_str()) {
            continue;
        }
        outbound = outbound.header(name.as_str(), value.as_bytes());
    }
    let response = match outbound.body(body).send().await {
        Ok(response) => response,
        Err(_) => {
            let event = flow_event(
                &state,
                started_at,
                started,
                &url,
                method.as_str(),
                &version,
                None,
                request_headers,
                Vec::new(),
                request_body,
                None,
                Some("Upstream transport failed"),
                peer,
                (&host, port),
            );
            publish(&state, event);
            return Ok(text(502, "Upstream transport failed."));
        }
    };
    let status = response.status().as_u16();
    let response_header_map = response.headers().clone();
    let response_headers = header_items(&response_header_map);
    let (body_bytes, response_body) = match read_response_body(response).await {
        Ok(bytes) => {
            let spooled = spool_body(&state.spool, &bytes, MAX_BODY).ok().flatten();
            (bytes, spooled)
        }
        Err(()) => {
            let event = flow_event(
                &state,
                started_at,
                started,
                &url,
                method.as_str(),
                &version,
                None,
                request_headers,
                response_headers,
                request_body,
                None,
                Some("Upstream response exceeded the forwarding limit"),
                peer,
                (&host, port),
            );
            publish(&state, event);
            return Ok(text(
                502,
                "Upstream response exceeded the Rust capture core v0 forwarding limit.",
            ));
        }
    };
    let event = flow_event(
        &state,
        started_at,
        started,
        &url,
        method.as_str(),
        &version,
        Some(status),
        request_headers,
        response_headers,
        request_body,
        response_body,
        None,
        peer,
        (&host, port),
    );
    publish(&state, event);
    let mut builder = Response::builder().status(status);
    for (name, value) in response_header_map.iter() {
        if is_response_hop(name.as_str()) {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    Ok(builder
        .body(Full::new(body_bytes))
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
    request_headers: Vec<Value>,
    response_headers: Vec<Value>,
    request_body: Option<Value>,
    response_body: Option<Value>,
    error: Option<&str>,
    peer: SocketAddr,
    server: (&str, u16),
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
        "requestHeaders": request_headers,
        "responseHeaders": response_headers,
        "error": error,
        "trace": [],
        "clientAddress": [peer.ip().to_string(), peer.port()],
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
fn header_items(headers: &HeaderMap) -> Vec<Value> {
    headers
        .iter()
        .map(|(name, value)| {
            json!({
                "key": name.as_str(),
                "value": String::from_utf8_lossy(value.as_bytes()),
            })
        })
        .collect()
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
        "connection"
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
