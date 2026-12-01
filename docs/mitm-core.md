# Rust MITM Core

The local capture engine: a pure-Rust, loopback-only transport that forwards plain
HTTP and can now intercept HTTPS on `CONNECT` with per-host certificates minted from
the app's own root CA. It is **opt-in** and the Python sidecar remains the default
engine.

- Milestone 2 shipped the transport (HTTP forwarding + opaque CONNECT tunnels).
- Milestone 3 adds TLS interception, the host bypass list and decrypted flow capture.

## Module layout

```
src-tauri/src/mitm/
  mod.rs     MitmEngine, EngineHandle, MitmConfig, HTTP forwarding, CONNECT termination
  hello.rs   ClientHello/SNI parser (incremental, total, never panics)
  ca.rs      MitmCa: stored CA row + DPAPI-unprotected key → rcgen issuer
  tls.rs     CertCache: per-host ECDSA P-256 leaves inside rustls ServerConfigs
  bypass.rs  Host bypass matching (*, *.host, .host, exact)
  tests.rs   Loopback tests (HTTP, CONNECT, interception, bypass, spooling, limits)
src-tauri/src/capture/mod.rs
             CaptureRuntime dispatches engine = "sidecar" | "rust"
```

`MitmEngine::start(MitmConfig)` binds `127.0.0.1:<port>` synchronously, so a port
conflict is returned as `ApiError { code: "conflict" }` before any session entity is
written. The engine body runs on a dedicated OS thread with a `tokio` current-thread
runtime, which keeps the Tauri command surface synchronous. `EngineHandle` exposes
`port()`, `healthy()` and `stop()`; `stop()` signals the accept loop, aborts live
connections and joins the worker within ~3s.

## Connection handling

Each accepted connection is classified from its request head before hyper sees it:

| Request form | Result |
| --- | --- |
| `GET http://host/path HTTP/1.1` | Forwarded with `reqwest` (`.no_proxy()`, redirects disabled, no decompression), response relayed verbatim, flow recorded |
| `CONNECT host:port`, interception **off** | Upstream dial + `200 Connection Established`, bidirectional byte copy, **no** flow recorded (unreachable target → `502` before the `200`) |
| `CONNECT host:port`, interception **on** | Buffered ClientHello → bypass/SNI decision → leaf mint → TLS handshake → HTTP/1.1 served on the decrypted socket, one flow per request |
| `CONNECT` whose client does not speak TLS, is bypassed, or cannot be minted | Every byte already read is replayed upstream and the connection stays an opaque tunnel; **no** flow |
| `CONNECT` where the handshake fails after the `200` | Sockets closed; **no** flow (nothing was decrypted) |
| origin-form `GET /path` on the plaintext listener | `400` with an explicit explanation |
| `PRI * HTTP/2.0` preface | `400` (HTTP/1.1 only) |
| TLS ClientHello on the listener port instead of `CONNECT` | `400` explanation |
| absolute-form `https://` on the plaintext listener | `400` (HTTPS belongs on `CONNECT`) |

With interception enabled the upstream is dialled lazily, once a request actually
needs forwarding; the reachability check that produced the v0 `502` only runs in
tunnel-only mode.

## TLS interception

Per capture session, `CaptureRuntime` loads the CA selected by `certificate_id`:

1. `MitmCa::from_db` reads `device_certificates` (`pem`, `der`, `protected_key`,
   `expires_at`), rejects a missing or expired CA, unprotects the key with DPAPI and
   zeroes the plaintext buffer after `rcgen` copies it.
2. `CertCache::new(ca, 1h, 256)` (the defaults) mints leaves on demand.
3. For each intercepted `CONNECT`: read the first handshake record, parse the SNI,
   fall back to the `CONNECT` authority for IP literals, consult the bypass list,
   then `CertCache::server_config(host)`.

Leaves are ECDSA P-256 with CN and SAN set to the requested host (`DNSName` for names,
`IpAddress` for literals), `serverAuth` EKU, `digitalSignature` key usage,
`not_before = now − 5m`, `not_after = min(now + 7d, CA expiry)`, chain `[leaf, CA]`,
and ALPN `http/1.1`. Certificate material and signing keys stay in memory; nothing is
written except the capture spool and the content store.

The cache is a `Mutex<HashMap<..>>` of `Arc<rustls::ServerConfig>` keyed by the
normalised host with a 1-hour TTL and 256-entry true-LRU eviction. A hit returns the
same `Arc`; a host that cannot be minted (empty/invalid name, CA limits) degrades to
an opaque tunnel instead of an error page.

Decrypted requests arrive in origin-form and are forwarded to
`https://<connect-authority><path?query>` with the same spooling/flow code as the
plain-HTTP path. The upstream leg uses the shared `reqwest` client (native-tls /
SChannel on Windows); `MitmConfig::upstream_ca` adds one extra root for self-signed
test origins and is **not** an "ignore certificate errors" switch.

### Bypass list

`CaptureInput.ssl_bypass` accepts up to 64 patterns of at most 256 characters; blank
entries are ignored. Matching is case-insensitive on the normalised host (one trailing
`.` removed, `[` `]` stripped from IPv6 literals):

| Pattern | Matches | Does not match |
| --- | --- | --- |
| `*` | every host | — |
| `*.example.com` | `a.example.com`, `a.b.example.com` | `example.com`, `notexample.com` |
| `.example.com` | `example.com`, `a.b.example.com` | `notexample.com` |
| `example.com` | `example.com` | `a.example.com` |

### Interception limits

- HTTP/2 is not supported in either direction of the client connection (ALPN is
  `http/1.1` only, so an h2-only client fails its handshake).
- HTTP upgrade/WebSocket is not implemented on the decrypted path.
- The ClientHello sniff is capped at 64 KiB and 10 s; a client that sends less and
  then stalls falls back to an opaque tunnel.
- The cache TTL/capacity are fixed at the defaults; there is no settings surface yet.
- ECH (encrypted ClientHello) is not supported; the SNI-less fallback is the
  `CONNECT` authority.
- Bypassed, non-TLS and failed-handshake tunnels record **no** flow — the app never
  claims capture it did not perform.

## Capability matrix

| Capability | Rust core |
| --- | --- |
| HTTP/1.1 forward proxying | yes |
| CONNECT tunnelling | yes (opaque, not recorded) |
| HTTPS interception with the stored CA | yes, opt-in via `ssl_intercept` |
| Per-host certificate cache | yes (1 h TTL, 256 hosts, LRU) |
| Host bypass list | yes (`ssl_bypass`) |
| Decrypted flows through the sidecar event contract | yes |
| Rule pipeline, breakpoints, rewrite, scripts | **no** |
| Control commands (`rules`, `decision`) | **no** — `CaptureRuntime::control/rules` return `unsupported` |
| Reverse/upstream mode | **no** — rejected with `unsupported` |
| Windows proxy / OS trust changes | **no** |

Flow/body limits match the sidecar (`body_size_limit=64m`): bodies over 64 MiB are not
spooled and the event carries `{"unavailable":"Body exceeds capture limit","size":N}`
instead of a `sha256` reference. A separate 512 MiB forwarding ceiling rejects the
request/response with a `413`/`502` explanation instead of exhausting memory.

## Event contract

Captured flows use the same shape as `engine-sidecar/mitm_adapter.py`, including
decrypted HTTPS:

```json
{"type":"flow","id":"<uuid v4>","url":"https://host/path","method":"GET","protocol":"HTTP/1.1",
 "status":200,"startedAt":1699999999000,"durationMs":12,
 "requestHeaders":[{"key":"host","value":"..."}],"responseHeaders":[{"key":"content-type","value":"..."}],
 "requestBody":{"sha256":"<64 hex>","size":12},"responseBody":{"sha256":"<64 hex>","size":34},
 "error":null,"trace":[],"clientAddress":["127.0.0.1",1234],"serverAddress":["127.0.0.1",443],
 "droppedEvents":0}
```

`requestBody`/`responseBody` are omitted when there is no body. Bodies are written to
the capture spool directory as `<sha256>` (temp file + rename) **before** the event is
queued, and `crate::capture::Database::capture_event` re-verifies the checksum while
copying them into the content store. Raw body bytes never enter the event.

The event queue is a bounded `sync_channel(128)`; overflow increments `droppedEvents`
on later events instead of blocking the proxy or inventing data.

## Selecting the engine

```jsonc
// default: Python mitmproxy sidecar
{ }

// Rust core, tunnel-only HTTPS
{ "engine": "rust" }

// Rust core with HTTPS interception
{ "engine": "rust", "ssl_intercept": true, "ssl_bypass": ["*.internal.example"] }
```

`engine: "rust"` rejects `mode != "regular"` with `unsupported`; any other engine value
is a `validation` error. `ssl_intercept: true` loads the CA before the listener starts,
so a missing/expired CA fails with `not_found`/`validation` and leaves no session
behind. `ssl_bypass` is validated the same way (list size and pattern length).
`capture::available()` still gates only the Python runtime; the Rust core needs no
runtime installation, just the compiled app.

Lifecycle for the Rust engine mirrors the sidecar path: a `session` entity is created
(`source: "native_capture"`, `engine: "rust"`, `sslIntercept`, `state: "starting"`),
the ingestion thread funnels events through `capture_event` and the revision callback,
then the session moves to `recording`. On stop the ingestion thread ends the session
and `CaptureRuntime::stop` marks it `stopped`; unexpected worker/ingestion failures end
it with `error`.

Honest status text while the Rust core runs:

> Rust core: loopback HTTP forwarding with HTTPS interception through the selected CA.
> Bypassed hosts and failed handshakes stay opaque tunnels and record no flow.

(tunnel-only runs keep the older "Rust core v0: loopback HTTP forwarding only…"
message.)

No React surface selects `engine: "rust"` yet: the option is exercised by the Rust
tests, so the UI still presents the sidecar path as the only real capture engine.

## Next slices

1. **UI selection** for the Rust engine plus honest capability copy (engine toggle,
   `ssl_intercept`, bypass list), gated on the CA being trust-installed.
2. **Ordered rule pipeline** behind the existing rule documents:
   `host_filter → hosts → block → rewrite → map → breakpoint → throttle → script`,
   with the same trace ids the sidecar emits.
3. **Unified hook contract** so the rule pipeline, the script runtime and future
   plugins share one request/response hook API instead of engine-specific adapters.
4. **HTTP/2 and upgrades** on the decrypted path, and configurable cache TTL/size.
