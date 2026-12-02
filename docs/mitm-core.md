# Rust MITM Core

The local capture engine: a pure-Rust, loopback-only transport that forwards plain
HTTP and can now intercept HTTPS on `CONNECT` with per-host certificates minted from
the app's own root CA. It is **opt-in** and the Python sidecar remains the default
engine.

- Milestone 2 shipped the transport (HTTP forwarding + opaque CONNECT tunnels).
- Milestone 3 adds TLS interception, the host bypass list and decrypted flow capture.
- Milestone 4 adds the ordered rule pipeline, the unified hook ABI and the built-in
  JavaScript (`rquickjs`) script adapter.
- Milestone 5 adds two more hook adapters: sandboxed WASM (Rust / TinyGo guests,
  `wasmtime` with fuel and memory bounds) and a persistent Python worker over
  bounded JSON-RPC on stdio.
- Milestone 8 adds HTTP/2 on the client leg (ALPN `h2` + cleartext prior
  knowledge), streaming WebSocket/SSE capture, and a CA download endpoint on the
  proxy listener.
- Milestone 9 adds the native WebSocket/SSE frame viewer: captured `type:"frame"`
  rows are paged from SQLite through `flow_frames` and rendered in the native
  inspector (Detail / Frames / SSE).

## Module layout

```
src-tauri/src/mitm/
  mod.rs      MitmEngine, EngineHandle, MitmConfig, HTTP forwarding, CONNECT termination
  hello.rs    ClientHello/SNI parser (incremental, total, never panics)
  ca.rs       MitmCa: stored CA row + DPAPI-unprotected key → rcgen issuer
  tls.rs      CertCache: per-host ECDSA P-256 leaves inside rustls ServerConfigs
  bypass.rs   Host bypass matching (*, *.host, .host, exact)
  pipeline.rs Ordered rule stages, RuleStore snapshots, built-in rule effects
  hook.rs     Hook ABI (request/response in, Continue|Modify|Respond|Drop out), limits
  tests.rs    Loopback tests (HTTP/1.1, HTTP/2, CONNECT, interception, WebSocket, SSE, CA, spooling, limits)
src-tauri/src/scripts/
  hook.rs          Bounded rquickjs evaluator for one hook exchange
  hook_runner.js   Sandbox bootstrap: serialise request, call onRequest/onResponse
  wasm.rs          wasmtime runner: alloc/callback ABI, fuel, memory and stack bounds
  python.rs        Persistent Python worker: lazy spawn, JSON-RPC, timeout, reset
  hook_worker.py   Stdio worker loop executed by the Python interpreter
src-tauri/src/capture/mod.rs
             CaptureRuntime dispatches engine = "sidecar" | "rust"
src-tauri/src/storage/frames.rs
             flow_frames: paged WebSocket/SSE frame reader (+ v9 partial index)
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
| `CONNECT host:port`, interception **on** | Buffered ClientHello → bypass/SNI decision → leaf mint → TLS handshake → HTTP/1.1 or HTTP/2 served on the decrypted socket according to ALPN, one flow per request |
| `CONNECT` whose client does not speak TLS, is bypassed, or cannot be minted | Every byte already read is replayed upstream and the connection stays an opaque tunnel; **no** flow |
| `CONNECT` where the handshake fails after the `200` | Sockets closed; **no** flow (nothing was decrypted) |
| origin-form `GET /path` on the plaintext listener | `400` with an explicit explanation |
| `PRI * HTTP/2.0` preface | Served as cleartext HTTP/2 (prior knowledge); the preface is replayed into hyper |
| TLS ClientHello on the listener port instead of `CONNECT` | `400` explanation |
| absolute-form `https://` on the plaintext listener | `400` (HTTPS belongs on `CONNECT`) |
| `GET http://traffic.studio/ca.crt` (also `/ca.pem`, `/ca.der`, direct `Host: localhost`) | Serves the active root CA; `404` when interception is off; never recorded |
| `Upgrade: websocket` over HTTP/1.1 | Upstream handshake, framed relay and per-message capture; HTTP/2 extended CONNECT is answered `501` |

Decrypted HTTP/2 requests normally carry `:scheme`/`:authority` and therefore an
absolute URI. The proxy accepts that form only when scheme is `https` and the
authority still matches the `CONNECT` target; anything else gets an explicit `400`.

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
and ALPN `["h2", "http/1.1"]` in that preference order. Certificate material and
signing keys stay in memory; nothing is written except the capture spool and the
content store.

The cache is a `Mutex<HashMap<..>>` of `Arc<rustls::ServerConfig>` keyed by the
normalised host with a 1-hour TTL and 256-entry true-LRU eviction. A hit returns the
same `Arc`; a host that cannot be minted (empty/invalid name, CA limits) degrades to
an opaque tunnel instead of an error page.

Decrypted requests arrive in origin-form (HTTP/1.1) or absolute-form (HTTP/2) and are
forwarded to `https://<connect-authority><path?query>` with the same
spooling/flow code as the plain-HTTP path. The upstream leg uses the shared
`reqwest` client (native-tls / SChannel on Windows); `MitmConfig::upstream_ca` adds
one extra root for self-signed test origins and is **not** an "ignore certificate
errors" switch. WebSocket upstreams use `tokio-tungstenite`'s system trust store;
`upstream_ca` does not apply to them yet.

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

### CA download endpoint

The active root CA is served straight from the proxy listener, before hyper and without
creating a flow: `http://traffic.studio/ca.crt` (aliases `/ca.pem` and
`/traffic-studio-ca.crt`) returns PEM, and `/ca.der` (alias `/traffic-studio-ca.der`)
returns DER. Direct requests carrying `Host: localhost` or `Host: 127.0.0.1` work too, so
a client already pointed at the proxy can fetch the certificate with a normal
`GET /ca.crt`. When TLS interception is off there is no active CA and the endpoint
answers `404` instead of inventing one.

### Interception limits

- HTTP/2 is terminated on the client leg and forwarded upstream through `reqwest`;
  the recorded `protocol` reflects the client connection (`HTTP/2.0` or `HTTP/1.1`).
- HTTP/2 **extended CONNECT** (WebSocket over h2) is not relayed; the client gets an
  explicit `501` flow instead of a silent failure. Only HTTP/1.1 upgrades are tunnelled.
- WebSocket messages are relayed whole and capped at 1 MiB per message/frame; the
  proxy does not reassemble unbounded fragmented streams in memory.
- `text/event-stream` responses are streamed through a bounded channel and parsed
  incrementally. Captured events are capped at 1 MiB each and the first 10,000 events
  per flow; response **body** rewrite rules are skipped for the stream, while
  status/header rules still run. The client always receives the original bytes.
- The ClientHello sniff is capped at 64 KiB and 10 s; a client that sends less and
  then stalls falls back to an opaque tunnel.
- The cache TTL/capacity are fixed at the defaults; there is no settings surface yet.
- ECH (encrypted ClientHello) is not supported; the SNI-less fallback is the
  `CONNECT` authority.
- Bypassed, non-TLS and failed-handshake tunnels record **no** flow — the app never
  claims capture it did not perform.

## Rule pipeline

The applied `rule_set` is compiled into one immutable `Pipeline` per revision and
shared through `RuleStore` (`RwLock<Arc<Pipeline>>`); every request takes a snapshot,
so a live `rules` update never mixes two revisions inside one exchange. Stages run in
a fixed order regardless of document order, and rules inside a stage keep document
order (stable sort).

| Stage | Actions | Behavior |
| --- | --- | --- |
| `host-filter` | `host-filter` | Global allow-list: when any enabled filter exists and no filter matches the method+host substring, **all** rules are skipped for that exchange |
| `hosts` | `hosts` | Rewrites only the URL authority (`target` = plain `host[:port]`) |
| `block` | `drop` | Ends the exchange; client gets `502` and the flow records `"Request dropped by rule"` |
| `rewrite` | `mock`, `redirect`, `request-header`, `request-body`, `response-header`, `response-body` | `mock`/`redirect` synthesize a local reply (short-circuit); header/body rewrites apply on their leg |
| `map` | `map-remote`, `gateway`, `mirror` | `map-remote` replaces the whole URL, `gateway` swaps origin and keeps path/query, `mirror` copies the request to another origin without `authorization`/`cookie`/`proxy-authorization` |
| `throttle` | `delay` | Sleeps `delayMs` (capped at 30 s) before forwarding |
| `script` | `script` | Runs the JS hook (see below) |
| record-only | `decrypt` | AES-decrypts the **recorded** request/response body; wire bytes stay untouched (see below) |

`mock`/`redirect`/script `respond` and `drop` short-circuit the request leg; the
response leg still runs `response-header`/`response-body`/response scripts over the
synthesized reply, so traces stay truthful. URL changes synchronize the outgoing
`host` header, and hop-by-hop headers (including `content-length`) are recalculated by
`reqwest` instead of being replayed stale.

Trace ids follow the sidecar format: the bare rule id for a normal application, plus
`<rule-id>:mirror-ok` / `:mirror-error` / `:mirror-body-limit` for mirrors,
`<rule-id>:script-error` / `:script-budget` for scripts, and
`<rule-id>:decrypt-ok` / `:decrypt-error` for stored-body decryption. A failing,
timing-out or invalid script is **fail-open**: the exchange keeps flowing unchanged and
the trace names the rule that failed. At most 8 script rules run per phase; later script
rules record `:script-budget` and are skipped.

Engine scoping is enforced at validation: the Rust core rejects `breakpoint` and
`response-breakpoint` with `unsupported`, and the sidecar rejects the Rust-only
`host-filter`/`hosts`/`script`/`decrypt` actions, so neither engine silently ignores a
rule it cannot honor.

### Rule-based body decryption

`decrypt` rules exist to inspect encrypted payloads without changing traffic. The rule's
`body` is a JSON cipher spec (≤ 4 KiB) and `key` selects the phase (`request`,
`response`, `both`; empty means both):

```jsonc
{"id":"<uuid>","enabled":true,"match":"api.example.test","action":"decrypt","key":"response",
 "body":"{\"mode\":\"cbc\",\"key\":\"<hex/base64/utf8>\",\"iv\":\"...\",\"padding\":true,\"keyEncoding\":\"hex\"}"}
```

Supported modes are AES-CBC, AES-ECB and AES-CTR with 16/24/32-byte keys; PKCS#7
padding is applied only when `padding: true` and only for CBC/ECB. Rule bodies are always
decrypted as raw wire bytes; key/IV text encodings are honoured, while the decoder-only
`inputEncoding` field is ignored here. The cipher spec is
parsed once at `Pipeline::compile`, so a bad mode, key length or IV rejects the whole
rule update at `rules` time. Decryption runs immediately before bodies are spooled: the
first successful rule per phase replaces the recorded copy, up to four matching rules
are attempted, and failures fail open (`:decrypt-error`) so the wire bytes are stored
unchanged. What the client receives is never decrypted or re-encrypted by this rule.

The same cipher is available on demand through the `aes_decrypt` command (used by the
Decoder tool); it accepts the same fields plus `input`, returns `text` when the
plaintext is valid UTF-8, always returns `base64`, and reports `bytes`, `sha256`,
`keyBits` and `mode`. Decoded bodies are capped at 8 MiB.

Cipher keys live in the rule document itself (workspace database), not in the encrypted
secrets vault, so use a key you can rotate and avoid sharing exported rule sets.

## Hook ABI

Built-in rules and script rules share one contract (`mitm/hook.rs`): a hook receives
a request (and, on the response leg, a response) and answers with exactly one action.

```jsonc
// request seen by the script (binary bodies arrive as body:null + binaryBody:true)
{"method":"GET","url":"http://host/path","headers":[{"key":"host","value":"host"}],
 "body":"text or null","binaryBody":false}

// allowed answers
{"action":"continue"}
{"action":"modify","request":{"method":"POST","url":"...","headers":[...],"body":"..."}}
{"action":"modify","response":{"status":200,"headers":[...],"body":"..."}}
{"action":"respond","status":200,"headers":[...],"body":"text"}
{"action":"drop"}
```

A missing callback, `null` or `continue` leaves the exchange untouched. `Modify`
fields are optional per field; omitted fields keep their current value. The response
callback receives `onResponse(request, response)` and may also answer `respond`/`drop`.
Callback names accept snake_case and camelCase.

Script rules reuse the existing `rule_set` shape: `action: "script"`, source in
`body`, `key` selecting the phase (`request`, `response` or `both`, default `both`)
and the optional `adapter` selecting the runtime:

| `adapter` | `body` | Isolation |
| --- | --- | --- |
| `js` (default) | JavaScript source | `rquickjs`: fresh context, no bindings, 16 MiB heap, 256 KiB stack, 1 s interrupt |
| `wasm` | base64 binary module (optional `data:application/wasm;base64,` prefix), ≤512 KiB decoded / 720 KiB encoded | `wasmtime`: no imports/WASI, 5M fuel, 16 MiB memory, 512 KiB stack, fresh instance per call |
| `python` | Python source | **none** — a persistent worker runs with the app's own privileges |

Shared limits across adapters: 4 MiB body, 200 headers, 8 KiB per header value,
8 KiB URL, 1 MiB returned action, 256 KiB input and one second per call. Non-UTF-8
bodies are preserved byte-for-byte when no script replaces them.

### WASM guest contract

Guests are ordinary `wasm32` modules without WASI imports (Rust `#[no_mangle]
extern "C"` or TinyGo with `-target=wasm-unknown`). They must export:

```wat
(memory (export "memory") 1)                 ;; linear memory
(func (export "alloc") (param i32) (result i32))   ;; input buffer offset
(func (export "on_request")  (param i32 i32) (result i64))  ;; ptr, len
(func (export "on_response") (param i32 i32) (result i64))  ;; optional
;; optional: (func (export "dealloc") (param i32 i32))
```

The host writes the input JSON at the `alloc` result, then calls the phase export
with `(ptr, len)`. Return `0` for `continue`, or pack the reply as
`(ptr << 32) | len`; those bytes must be a JSON action. A guest may also export
`onRequest`/`onResponse` instead. A module that imports anything fails to
instantiate, and fuel exhaustion is reported as `<rule-id>:script-error` (fail-open).

### Python worker

The first call starts the interpreter (`-u -B`) and reuses it for later calls, so
module-level state persists between exchanges for that rule. Requests are one JSON
object per line (`id`, `phase`, `source`, `input`), replies are one bounded line
(`ok`/`result` or `ok:false`/`error`). An error, crash or one-second timeout kills
the worker; the next call starts a fresh process. The interpreter is the bundled
`.runtime` Python from `capture-runtime.json`, or `TRAFFIC_STUDIO_PYTHON` when set.
When no interpreter is found, compiling a rule set with Python hooks fails with
`unsupported` instead of silently degrading the rule to `continue`.

Python hooks are **not sandboxed**: `import os` and the filesystem are available to
the script under the application's account. Only use Python rules authored by the
local operator; untrusted rules belong in the WASM adapter. The UI/docs must state
this instead of implying all script adapters are equal.

## Capability matrix

| Capability | Rust core |
| --- | --- |
| HTTP/1.1 forward proxying | yes |
| HTTP/2 client leg (ALPN `h2` and cleartext prior knowledge) | yes — same pipeline, hooks and flow contract |
| CONNECT tunnelling | yes (opaque, not recorded) |
| HTTPS interception with the stored CA | yes, opt-in via `ssl_intercept` |
| Per-host certificate cache | yes (1 h TTL, 256 hosts, LRU) |
| Host bypass list | yes (`ssl_bypass`) |
| Decrypted flows through the sidecar event contract | yes |
| WebSocket upgrades over HTTP/1.1 (framed relay + message capture) | yes |
| WebSocket over HTTP/2 extended CONNECT | **no** — explicit `501` flow |
| `text/event-stream` streaming with bounded event capture | yes |
| Native frame viewer (`flow_frames`, Detail/Frames/SSE tabs) | yes — paged from SQLite, payload previews read on demand |
| CA download endpoint (`/ca.crt`, `/ca.pem`, `/ca.der`) | yes — localhost/traffic.studio only, never recorded |
| Ordered rule pipeline (`host-filter → hosts → block → rewrite → map → throttle → script`) | yes |
| Rule actions: `host-filter`, `hosts`, `drop`, `mock`, `redirect`, `request/response-header`, `request/response-body`, `map-remote`, `gateway`, `mirror`, `delay` | yes |
| Script rules with the built-in JS adapter (`rquickjs`, request and response hooks) | yes |
| Script rules with the WASM adapter (`wasmtime`, Rust/TinyGo guests, fuel + memory bounds) | yes |
| Script rules with the Python worker adapter (persistent stdio JSON-RPC, 1 s timeout) | yes — interpreter required (`unsupported` at apply time otherwise), **not sandboxed** |
| Breakpoints (`breakpoint`, `response-breakpoint`) | **no** — rejected with `unsupported` |
| Rule control command (`rules`) | yes — compiled and swapped live |
| Breakpoint control command (`decision`) | **no** — `unsupported` |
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
 "error":null,"trace":[],"clientAddress":["127.0.0.1",1234],"app":"chrome.exe",
 "serverAddress":["127.0.0.1",443],"droppedEvents":0}
```

`requestBody`/`responseBody` are omitted when there is no body. Bodies are written to
the capture spool directory as `<sha256>` (temp file + rename) **before** the event is
queued, and `crate::capture::Database::capture_event` re-verifies the checksum while
copying them into the content store. Raw body bytes never enter the event.

The event queue is a bounded `sync_channel(128)`; overflow increments `droppedEvents`
on later events instead of blocking the proxy or inventing data.

### Streaming events

WebSocket and server-sent-event traffic keeps the handshake flow and adds `frame`
events that share the flow id:

```json
{"type":"frame","id":"<uuid v4>","flowId":"<flow uuid>","direction":"request",
 "opcode":1,"timestamp":1699999999500,"stream":"websocket",
 "body":{"sha256":"<64 hex>","size":5}}
```

- A WebSocket handshake produces one `flow` with `status: 101` and
  `"tunnel":"websocket"`; every text/binary/ping/pong/close message becomes a frame
  (`opcode` 1/2/9/10/8, `direction` `request` or `response`).
- An SSE response produces one `flow` with `"streaming":"sse"` and a frame per parsed
  event with `"stream":"sse"`, `opcode: 1`, `direction: "response"`, plus `event` and
  `lastEventId`. Comment lines and `retry` fields are not recorded.
- Frame payloads are spooled through the same `sha256` contract as flow bodies, so raw
  bytes never enter the event.

### Process attribution

`app` names the executable (for example `chrome.exe`) that owns the client socket. The
Rust core asks the Windows extended TCP table (`GetExtendedTcpTable`, owner-PID class)
for the PID bound to the client's loopback port, then `QueryFullProcessImageNameW` for
its image name. Attribution is loopback-only: a LAN client cannot be mapped to a local
process, so those flows carry `app: null`. Lookups are cached for one second (bounded to
256 ports) so a burst of flows does not snapshot the table per request, and any failure
is non-fatal — the flow simply has no application. Service PIDs (≤ 4) are rejected.

### Body decoding and large tables

Stored bodies can be decoded as `identity`, `gzip`, `deflate`, `br` or `zstd`; stacked
or unknown `Content-Encoding` values are rejected with `unsupported` instead of guessed,
and decompressed output is capped at 8 MiB.

The traffic table is windowed in both code paths: only the rows intersecting the
viewport (plus an overscan) are mounted, and spacers preserve the real scrollbar. The
window math lives in `src/features/capture/virtualWindow.ts` (pure, unit-tested against
100k rows in `tests/virtual-window.mjs`); scroll offsets are applied at most once per
animation frame and React state changes only when the mounted row range changes, not on
every pixel. Header height is measured instead of hard-coded so density/theme changes
stay aligned, and keyboard navigation scrolls by exact row offsets.

The native explorer reads flows through `flow_index`, a compact metadata query (`id`,
`startedAt`, `method`, `url`, `status`, `error`, `protocol`, `durationMs`, `sizeBytes`,
`app`, `sessionId`, `type`). It returns one page plus the exact `total` and an opaque
`(updatedAt,id)` cursor; search and session filters run in SQLite/FTS. Fields are projected
with `json_extract`, so headers, trace and body references stay in the database until a row
is opened (`entity_get` + `body_read`). The capture table shows 500-row pages and the
browser explorer requests a 2000-row metadata page; neither scales with payload size.
`entity_query`/`flow_search` keep their 200-row clamp for older callers. Cursor paging is
also supported through `offset`/`cursor`, and the 10k-row test walks the full chain.

Streaming frames are stored as `kind='flow'` entities with `type:"frame"`, so
`flow_index` excludes them (`type IN ('flow','paused')`). They are read back with
`flow_frames(workspaceId, flowId, limit, offset)`, which returns metadata in insertion
order plus the optional spooled `body` reference. Database schema v9 adds a partial
expression index on `(workspace_id, json_extract(payload,'$.flowId'))` for frame rows, so
the per-flow query does not scan the request table. The native inspector exposes
**Detail / Frames / SSE** tabs: they load up to 500 frames in one page, read at most 2 KiB
per payload for the first 60 rows, and state when the list is truncated. Frames are whole
messages capped at 1 MiB; a frame payload is never synthesized when the body was not
spooled.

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

While the Rust core runs, the `rules` control command validates the document, rejects
listener-recursion targets, compiles a new `Pipeline` and swaps it atomically; a rule
the core cannot honor (a breakpoint) rejects the whole update with `unsupported` and
the previous pipeline keeps serving traffic. The update is synchronous, so the caller
never sees a rule revision the proxy is not already using.

Lifecycle for the Rust engine mirrors the sidecar path: a `session` entity is created
(`source: "native_capture"`, `engine: "rust"`, `sslIntercept`, `state: "starting"`),
the ingestion thread funnels events through `capture_event` and the revision callback,
then the session moves to `recording`. On stop the ingestion thread ends the session
and `CaptureRuntime::stop` marks it `stopped`; unexpected worker/ingestion failures end
it with `error`.

Honest status text while the Rust core runs:

> Rust core: loopback HTTP/1.1 and HTTP/2 forwarding with HTTPS interception through the
> selected CA. WebSocket and SSE streams are relayed and captured. Bypassed hosts and
> failed handshakes stay opaque tunnels and record no flow.

(tunnel-only runs keep the older "Rust core v0: loopback HTTP/1.1 and HTTP/2
forwarding only…" message.) When the applied rule set is non-empty the status appends
`N rule(s) run in pipeline order (host-filter, hosts, block, rewrite, map, throttle, script).`

### Engine selection in the UI

Capture setup exposes `engine` (`sidecar` default, `rust` experimental) and, for Rust
interception, a `ssl_bypass` textarea (one pattern per line or comma-separated, at most 64
patterns of 256 characters). Choosing Rust pins mode to `regular` and hides
reverse/upstream targets; the dialog states that HTTP/1.1 + HTTP/2, WebSocket, SSE and the
CA download endpoint are supported while breakpoints are rejected. The bypass list is only
visible for Rust because the sidecar has no equivalent per-host list — it decides
interception from the single checkbox.

Rules themselves are still edited as raw JSON in the existing native rules view; the
`host-filter`/`hosts`/`script` actions and the `adapter` field are not exposed as form
controls, so the Python "not sandboxed" warning lives in these docs rather than the UI.

## Next slices

1. **Rule editor support** for the pipeline actions and script adapters, including a
   prominent isolation note for Python rules and a module picker for WASM.
2. **HTTP/2 extended CONNECT** upgrades and configurable certificate cache TTL/size.
3. **Decoder form** for saved baseline keys instead of per-rule JSON cipher specs, plus
   app/host facets over the compact flow index.
4. **CA trust guidance** in the engine selector (warn when the selected CA is not
   trust-installed), a copyable `http://traffic.studio/ca.crt` link, and a live smoke
   test against a real browser.
