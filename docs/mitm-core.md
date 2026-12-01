# Rust MITM Core v0

Milestone 2 of the local capture engine: a pure-Rust, loopback-only transport that can
forward plain HTTP and tunnel HTTPS without touching the Python sidecar. It is
**opt-in** and the sidecar remains the default engine.

## Module layout

```
src-tauri/src/mitm/
  mod.rs     MitmEngine, EngineHandle, MitmConfig, HTTP forwarding, CONNECT tunnel, spooling
  tests.rs   Loopback tests (HTTP flow, CONNECT, unsupported forms, port conflict, spooling)
src-tauri/src/capture/mod.rs
             CaptureRuntime now selects between Engine::Sidecar and Engine::Rust
```

`MitmEngine::start(MitmConfig)` binds `127.0.0.1:<port>` synchronously, so a port
conflict is returned as a clean `ApiError { code: "conflict" }` before any session
entity is written. The engine body runs on a dedicated OS thread with a
`tokio` current-thread runtime, which keeps the Tauri command surface synchronous.
`EngineHandle` exposes `port()`, `healthy()` and `stop()`; `stop()` signals the
accept loop, aborts live connections and joins the worker within ~3s.

Each accepted connection is classified from its request head before hyper sees it:

| Request form | Result |
| --- | --- |
| `GET http://host/path HTTP/1.1` | Forwarded with `reqwest` (`.no_proxy()`, redirects disabled, no decompression), response relayed verbatim, flow recorded |
| `CONNECT host:port` | Upstream dial, `200 Connection Established`, bidirectional byte copy, **no** flow recorded |
| origin-form `GET /path` | `400` with an explicit explanation |
| `PRI * HTTP/2.0` preface | `400` (HTTP/1.1 only in v0) |
| TLS ClientHello | `400` (no interception) |
| absolute-form `https://` | `400` (HTTPS belongs on CONNECT) |

## Capability matrix

| Capability | v0 |
| --- | --- |
| HTTP/1.1 forward proxying | yes |
| CONNECT tunnelling | yes (opaque bytes, not recorded) |
| HTTPS interception / certificate generation | **no** |
| Rule pipeline, breakpoints, rewrite, scripts | **no** |
| Control commands (`rules`, `decision`) | **no** — `CaptureRuntime::control/rules` return `unsupported` |
| Reverse/upstream mode | **no** — rejected with `unsupported` |
| Windows proxy / OS trust changes | **no** |

Flow/body limits match the sidecar (`body_size_limit=64m`): bodies over 64 MiB are not
spooled and the event carries `{"unavailable":"Body exceeds capture limit","size":N}`
instead of a `sha256` reference. A separate 512 MiB forwarding ceiling rejects the
request/response with a `413`/`502` explanation instead of exhausting memory.

## Event contract

Captured HTTP flows use the same shape as `engine-sidecar/mitm_adapter.py`:

```json
{"type":"flow","id":"<uuid v4>","url":"http://host/path","method":"GET","protocol":"HTTP/1.1",
 "status":200,"startedAt":1699999999000,"durationMs":12,
 "requestHeaders":[{"key":"host","value":"..."}],"responseHeaders":[{"key":"content-type","value":"..."}],
 "requestBody":{"sha256":"<64 hex>","size":12},"responseBody":{"sha256":"<64 hex>","size":34},
 "error":null,"trace":[],"clientAddress":["127.0.0.1",1234],"serverAddress":["127.0.0.1",80],
 "droppedEvents":0}
```

`requestBody`/`responseBody` are omitted when there is no body. Bodies are written to
the capture spool directory as `<sha256>` (temp file + rename) **before** the event is
queued, and `crate::capture::Database::capture_event` re-verifies the checksum while
copying them into the content store. Raw body bytes never enter the event.

The event queue is a bounded `sync_channel(128)`; overflow increments `droppedEvents`
on later events instead of blocking the proxy or inventing data.

## Selecting the engine

`CaptureInput` gained an optional field:

```jsonc
{ "engine": "rust" }        // opt in
// omitted, null, or "sidecar" -> existing Python mitmproxy path (default)
```

Any other value is a `validation` error. `engine: "rust"` additionally rejects
`mode != "regular"` and `ssl_intercept: true` with `unsupported`, because TLS
interception is not implemented. `capture::available()` is unchanged and still gates
the Python runtime; the Rust core needs no runtime installation.

No React surface selects `engine: "rust"` yet: the option is exercised by the Rust
tests and is ready for a future settings toggle, so the UI keeps presenting the
sidecar path as the only real capture engine for now.

Lifecycle for the Rust engine mirrors the sidecar path: a `session` entity is created
(`source: "native_capture"`, `engine: "rust"`, `state: "starting"`), the ingestion
thread funnels events through `capture_event` and the revision callback, then the
session moves to `recording`. On stop the ingestion thread ends the session and
`CaptureRuntime::stop` marks it `stopped`; unexpected worker/ingestion failures end it
with `error`.

Honest status text while the Rust core runs:

> Rust core v0: loopback HTTP forwarding only. HTTPS is tunnelled via CONNECT and not
> intercepted, so no HTTPS flows are recorded.

## Next slices

1. **TLS interception** with `rcgen` + `rustls`: per-host leaf certificates from the
   existing CA entity, an interception switch on `CaptureInput`, and CONNECT
   termination that records decrypted flows.
2. **Ordered rule pipeline** behind the existing rule documents:
   `host_filter → hosts → block → rewrite → map → breakpoint → throttle → script`,
   with the same trace ids the sidecar emits.
3. **Unified hook contract** so the rule pipeline, the script runtime and future
   plugins share one request/response hook API instead of engine-specific adapters.
