//! Ordered capture-rule pipeline.
//!
//! Rules come from the existing `rule_set` documents and are grouped into a fixed
//! stage order regardless of how they were stored:
//!
//! `host-filter → hosts → block → rewrite → map → throttle → script`
//!
//! Within a stage the document order is preserved. Matching stays the sidecar
//! convention (enabled, URL substring, method); `host-filter` additionally gates
//! the whole set on the request host. Trace ids match the sidecar format
//! (`<rule-id>` plus `:mirror-ok`/`:mirror-error`/`:script-error` suffixes).
//!
//! Request rules can short-circuit (`drop`, `mock`, `redirect`, a script
//! `respond`/`drop`); response rules still run so the synthesized reply can be
//! rewritten. A script that fails never breaks traffic: the trace records
//! `<rule-id>:script-error` and the exchange continues unchanged.

use super::hook::{
    Hook, HookAction, HookHeader, HookPhase, HookRequest, HookResponse, JsHook, PythonHook,
    RequestPatch, ResponsePatch, WasmHook,
};
use crate::domain::{ApiError, ApiResult};
use crate::rules::Rule;
use futures_util::StreamExt;
use std::{
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::time::sleep;

/// Maximum script rules executed per phase and exchange.
const SCRIPT_BUDGET: usize = 8;
const MIRROR_LIMIT: usize = 1024 * 1024;
const MIRROR_TIMEOUT: Duration = Duration::from_secs(4);

/// Stage order. The numeric value is the sort key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum Stage {
    HostFilter = 0,
    Hosts = 1,
    Block = 2,
    Rewrite = 3,
    Map = 4,
    Throttle = 5,
    Script = 6,
}

impl Stage {
    fn of(action: &str) -> Option<Self> {
        match action {
            "host-filter" => Some(Self::HostFilter),
            "hosts" => Some(Self::Hosts),
            "drop" => Some(Self::Block),
            "mock" | "redirect" | "request-header" | "request-body" | "response-header"
            | "response-body" => Some(Self::Rewrite),
            "map-remote" | "gateway" | "mirror" => Some(Self::Map),
            "delay" => Some(Self::Throttle),
            "script" => Some(Self::Script),
            _ => None,
        }
    }
}

/// A compiled rule plus its script adapter, if any.
struct RuleEntry {
    rule: Rule,
    hook: Option<Box<dyn Hook>>,
}

/// A `decrypt` rule with its cipher spec parsed once at compile time.
struct DecryptEntry {
    rule: Rule,
    cipher: crate::decoder::AesCipher,
    request: bool,
    response: bool,
}

/// Bodies decrypted for recording. `None` means "keep the wire bytes".
#[derive(Default)]
pub struct DecryptedBodies {
    pub request: Option<Vec<u8>>,
    pub response: Option<Vec<u8>>,
}

/// A response produced locally (mock, redirect or a script `respond`).
pub struct SyntheticResponse {
    pub status: u16,
    pub headers: Vec<HookHeader>,
    pub body: Vec<u8>,
}

pub enum RequestOutcome {
    Forward,
    Respond(SyntheticResponse),
    Drop,
}

pub enum ResponseOutcome {
    Continue,
    Respond(SyntheticResponse),
    Drop,
}

/// Immutable, stage-ordered rule set. Compile once per revision.
pub struct Pipeline {
    rules: Vec<RuleEntry>,
    decryptors: Vec<DecryptEntry>,
}

impl Pipeline {
    pub fn empty() -> Self {
        Self {
            rules: Vec::new(),
            decryptors: Vec::new(),
        }
    }

    /// Validate and group rules. Fails with `unsupported` for breakpoints and
    /// with `validation` for malformed script/hosts rules.
    pub fn compile(rules: Vec<Rule>) -> ApiResult<Self> {
        crate::rules::validate(&rules)?;
        crate::rules::validate_for_engine(&rules, true)?;
        let mut entries = Vec::with_capacity(rules.len());
        let mut decryptors = Vec::new();
        for rule in rules {
            let hook: Option<Box<dyn Hook>> = if rule.action == "script" {
                let phase = HookPhase::parse(&rule.key)?;
                Some(match rule.adapter.as_str() {
                    "" | "js" => Box::new(JsHook::new(&rule.body, phase)?),
                    "wasm" => Box::new(WasmHook::new(
                        &crate::rules::wasm_module(&rule.body)?,
                        phase,
                    )?),
                    "python" => Box::new(PythonHook::new(&rule.body, phase)?),
                    _ => {
                        return Err(ApiError::new(
                            "validation",
                            "Script rule adapter must be js, wasm or python.",
                        ))
                    }
                })
            } else {
                None
            };
            if rule.action == "decrypt" {
                let phase = HookPhase::parse(&rule.key)?;
                decryptors.push(DecryptEntry {
                    cipher: crate::decoder::AesCipher::parse(&rule.body)?,
                    request: phase.request(),
                    response: phase.response(),
                    rule: rule.clone(),
                });
            }
            entries.push(RuleEntry { rule, hook });
        }
        entries.sort_by_key(|entry| Stage::of(&entry.rule.action).map_or(9, |stage| stage as u8));
        Ok(Self {
            rules: entries,
            decryptors,
        })
    }

    /// Decrypt bodies for the *recorded* copy of an exchange.
    ///
    /// Rules never change what the client receives: callers pass the wire bodies
    /// to `decrypt_for_record` and spool the returned plaintext instead. The
    /// first successful decryption wins per phase; up to four matching rules are
    /// attempted so one bad key cannot mask a later working profile. Failures
    /// fail open (`<id>:decrypt-error`) and leave the wire bytes untouched.
    pub fn decrypt_for_record(
        &self,
        request: &HookRequest,
        response: Option<&HookResponse>,
        trace: &mut Vec<String>,
    ) -> DecryptedBodies {
        let mut result = DecryptedBodies::default();
        if !self.host_allowed(request) {
            return result;
        }
        let mut request_attempts = 0usize;
        let mut response_attempts = 0usize;
        for entry in &self.decryptors {
            if !matches(&entry.rule, request) {
                continue;
            }
            if entry.request && result.request.is_none() && request_attempts < 4 {
                request_attempts += 1;
                match entry.cipher.decrypt(&request.body_bytes()) {
                    Ok(bytes) => {
                        trace.push(format!("{}:decrypt-ok", entry.rule.id));
                        result.request = Some(bytes);
                    }
                    Err(_) => trace.push(format!("{}:decrypt-error", entry.rule.id)),
                }
            }
            if let Some(response) = response {
                if entry.response && result.response.is_none() && response_attempts < 4 {
                    response_attempts += 1;
                    match entry.cipher.decrypt(&response.body_bytes()) {
                        Ok(bytes) => {
                            trace.push(format!("{}:decrypt-ok", entry.rule.id));
                            result.response = Some(bytes);
                        }
                        Err(_) => trace.push(format!("{}:decrypt-error", entry.rule.id)),
                    }
                }
            }
        }
        result
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// True when any rule decrypts recorded bodies (skips the extra body copy).
    pub fn has_decryptors(&self) -> bool {
        !self.decryptors.is_empty()
    }

    /// True when a `host-filter` set exists and the request host matches none.
    fn host_allowed(&self, request: &HookRequest) -> bool {
        let filters: Vec<&Rule> = self
            .rules
            .iter()
            .map(|entry| &entry.rule)
            .filter(|rule| rule.action == "host-filter" && rule.enabled)
            .collect();
        if filters.is_empty() {
            return true;
        }
        let host = host_of(&request.url);
        filters
            .iter()
            .any(|rule| method_matches(rule, &request.method) && host.contains(&rule.matcher))
    }

    pub async fn apply_request(
        &self,
        client: &reqwest::Client,
        request: &mut HookRequest,
        trace: &mut Vec<String>,
    ) -> RequestOutcome {
        if !self.host_allowed(request) {
            return RequestOutcome::Forward;
        }
        let mut scripts = 0usize;
        for entry in &self.rules {
            let rule = &entry.rule;
            if !matches(rule, request) {
                continue;
            }
            match rule.action.as_str() {
                "host-filter" => trace.push(rule.id.clone()),
                "drop" => {
                    trace.push(rule.id.clone());
                    return RequestOutcome::Drop;
                }
                "mock" => {
                    trace.push(rule.id.clone());
                    return RequestOutcome::Respond(mock_response(rule));
                }
                "redirect" => {
                    trace.push(rule.id.clone());
                    return RequestOutcome::Respond(SyntheticResponse {
                        status: rule.status,
                        headers: vec![HookHeader {
                            key: "location".into(),
                            value: rule.target.clone(),
                        }],
                        body: Vec::new(),
                    });
                }
                "request-header" => {
                    set_header(&mut request.headers, &rule.key, &rule.value);
                    trace.push(rule.id.clone());
                }
                "request-body" => {
                    request.body = Some(rule.body.clone());
                    request.binary_body = false;
                    request.raw_body.clear();
                    trace.push(rule.id.clone());
                }
                "hosts" => match rewrite_host(&request.url, &rule.target) {
                    Some(url) => {
                        request.url = url;
                        trace.push(rule.id.clone());
                    }
                    None => trace.push(format!("{}:invalid-target", rule.id)),
                },
                "map-remote" => {
                    request.url = rule.target.clone();
                    trace.push(rule.id.clone());
                }
                "gateway" => match gateway_url(&request.url, &rule.target) {
                    Some(url) => {
                        request.url = url;
                        trace.push(rule.id.clone());
                    }
                    None => trace.push(format!("{}:invalid-target", rule.id)),
                },
                "mirror" => {
                    trace.push(rule.id.clone());
                    let suffix = mirror(client, rule, request).await;
                    trace.push(format!("{}:{suffix}", rule.id));
                }
                "delay" => {
                    trace.push(rule.id.clone());
                    sleep(Duration::from_millis(u64::from(rule.delay_ms.min(30_000)))).await;
                }
                "script" => {
                    if scripts >= SCRIPT_BUDGET {
                        trace.push(format!("{}:script-budget", rule.id));
                        continue;
                    }
                    scripts += 1;
                    let Some(hook) = &entry.hook else {
                        continue;
                    };
                    if !hook.handles_request() {
                        continue;
                    }
                    let outcome = hook
                        .on_request(request)
                        .and_then(|action| action.validate().map(|_| action));
                    match outcome {
                        Ok(HookAction::Continue) => trace.push(rule.id.clone()),
                        Ok(HookAction::Modify { request: patch, .. }) => {
                            apply_request_patch(request, patch);
                            trace.push(rule.id.clone());
                        }
                        Ok(HookAction::Respond {
                            status,
                            headers,
                            body,
                        }) => {
                            trace.push(rule.id.clone());
                            return RequestOutcome::Respond(SyntheticResponse {
                                status,
                                headers,
                                body: body.into_bytes(),
                            });
                        }
                        Ok(HookAction::Drop) => {
                            trace.push(rule.id.clone());
                            return RequestOutcome::Drop;
                        }
                        Err(_) => trace.push(format!("{}:script-error", rule.id)),
                    }
                }
                _ => {}
            }
        }
        RequestOutcome::Forward
    }

    pub fn apply_response(
        &self,
        request: &HookRequest,
        response: &mut HookResponse,
        trace: &mut Vec<String>,
    ) -> ResponseOutcome {
        if !self.host_allowed(request) {
            return ResponseOutcome::Continue;
        }
        let mut scripts = 0usize;
        for entry in &self.rules {
            let rule = &entry.rule;
            if !matches(rule, request) {
                continue;
            }
            match rule.action.as_str() {
                "response-header" => {
                    set_header(&mut response.headers, &rule.key, &rule.value);
                    trace.push(rule.id.clone());
                }
                "response-body" => {
                    response.body = Some(rule.body.clone());
                    response.binary_body = false;
                    response.raw_body.clear();
                    trace.push(rule.id.clone());
                }
                "script" => {
                    if scripts >= SCRIPT_BUDGET {
                        trace.push(format!("{}:script-budget", rule.id));
                        continue;
                    }
                    scripts += 1;
                    let Some(hook) = &entry.hook else {
                        continue;
                    };
                    if !hook.handles_response() {
                        continue;
                    }
                    let outcome = hook
                        .on_response(request, response)
                        .and_then(|action| action.validate().map(|_| action));
                    match outcome {
                        Ok(HookAction::Continue) => trace.push(rule.id.clone()),
                        Ok(HookAction::Modify {
                            response: patch, ..
                        }) => {
                            apply_response_patch(response, patch);
                            trace.push(rule.id.clone());
                        }
                        Ok(HookAction::Respond {
                            status,
                            headers,
                            body,
                        }) => {
                            trace.push(rule.id.clone());
                            return ResponseOutcome::Respond(SyntheticResponse {
                                status,
                                headers,
                                body: body.into_bytes(),
                            });
                        }
                        Ok(HookAction::Drop) => {
                            trace.push(rule.id.clone());
                            return ResponseOutcome::Drop;
                        }
                        Err(_) => trace.push(format!("{}:script-error", rule.id)),
                    }
                }
                _ => {}
            }
        }
        ResponseOutcome::Continue
    }
}

/// Shared, atomically replaceable rule set. Capture swaps one `Arc<Pipeline>`
/// per applied revision, so in-flight requests keep a consistent snapshot.
pub struct RuleStore {
    current: RwLock<Arc<Pipeline>>,
}

impl RuleStore {
    pub fn new(pipeline: Pipeline) -> Arc<Self> {
        Arc::new(Self {
            current: RwLock::new(Arc::new(pipeline)),
        })
    }

    pub fn empty() -> Arc<Self> {
        Self::new(Pipeline::empty())
    }

    pub fn replace(&self, pipeline: Pipeline) -> ApiResult<()> {
        let mut guard = self
            .current
            .write()
            .map_err(|_| ApiError::new("runtime", "Rule store unavailable."))?;
        *guard = Arc::new(pipeline);
        Ok(())
    }

    pub fn snapshot(&self) -> Arc<Pipeline> {
        self.current
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| Arc::new(Pipeline::empty()))
    }

    pub fn rule_count(&self) -> usize {
        self.snapshot().len()
    }
}

fn matches(rule: &Rule, request: &HookRequest) -> bool {
    rule.enabled && request.url.contains(&rule.matcher) && method_matches(rule, &request.method)
}

fn method_matches(rule: &Rule, method: &str) -> bool {
    rule.method.is_empty() || rule.method == "*" || rule.method == method
}

fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

fn mock_response(rule: &Rule) -> SyntheticResponse {
    let content_type = if rule.content_type.is_empty() {
        "text/plain"
    } else {
        rule.content_type.as_str()
    };
    SyntheticResponse {
        status: rule.status,
        headers: vec![HookHeader {
            key: "content-type".into(),
            value: content_type.into(),
        }],
        body: rule.body.as_bytes().to_vec(),
    }
}

fn set_header(headers: &mut Vec<HookHeader>, key: &str, value: &str) {
    headers.retain(|header| !header.key.eq_ignore_ascii_case(key));
    headers.push(HookHeader {
        key: key.to_string(),
        value: value.to_string(),
    });
}

fn apply_request_patch(request: &mut HookRequest, patch: RequestPatch) {
    if let Some(method) = patch.method {
        request.method = method;
    }
    if let Some(url) = patch.url {
        request.url = url;
    }
    if let Some(headers) = patch.headers {
        request.headers = headers;
    }
    if let Some(body) = patch.body {
        request.body = Some(body);
        request.binary_body = false;
        request.raw_body.clear();
    }
}

fn apply_response_patch(response: &mut HookResponse, patch: ResponsePatch) {
    if let Some(status) = patch.status {
        response.status = status;
    }
    if let Some(headers) = patch.headers {
        response.headers = headers;
    }
    if let Some(body) = patch.body {
        response.body = Some(body);
        response.binary_body = false;
        response.raw_body.clear();
    }
}

fn rewrite_host(url: &str, target: &str) -> Option<String> {
    let (host, port) = crate::rules::parse_host_target(target)?;
    let mut parsed = reqwest::Url::parse(url).ok()?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    parsed.set_host(Some(&host)).ok()?;
    parsed.set_port(port).ok()?;
    Some(parsed.to_string())
}

fn gateway_url(url: &str, target: &str) -> Option<String> {
    let mut target = reqwest::Url::parse(target).ok()?;
    let current = reqwest::Url::parse(url).ok()?;
    target.set_path(current.path());
    target.set_query(current.query());
    Some(target.to_string())
}

async fn mirror(client: &reqwest::Client, rule: &Rule, request: &HookRequest) -> &'static str {
    let Some(mut url) = reqwest::Url::parse(&rule.target).ok() else {
        return "mirror-error";
    };
    let Ok(current) = reqwest::Url::parse(&request.url) else {
        return "mirror-error";
    };
    url.set_path(current.path());
    url.set_query(current.query());
    let body = request.body_bytes();
    if body.len() > MIRROR_LIMIT {
        return "mirror-body-limit";
    }
    let Ok(method) = reqwest::Method::from_bytes(request.method.as_bytes()) else {
        return "mirror-error";
    };
    let mut outbound = client.request(method, url);
    for header in &request.headers {
        let name = header.key.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "upgrade"
                | "proxy-connection"
        ) || ["auth", "token", "secret", "cookie", "credential", "api-key"]
            .iter()
            .any(|part| name.contains(part))
        {
            continue;
        }
        outbound = outbound.header(&header.key, &header.value);
    }
    let send = outbound.body(body).send();
    match tokio::time::timeout(MIRROR_TIMEOUT, send).await {
        Ok(Ok(response)) => {
            let mut stream = response.bytes_stream();
            let _ = stream.next().await;
            "mirror-ok"
        }
        _ => "mirror-error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{Read, Write};

    const FILTER: &str = "11111111-1111-4111-8111-111111111111";
    const HEADER: &str = "22222222-2222-4222-8222-222222222222";
    const BODY: &str = "33333333-3333-4333-8333-333333333333";
    const DELAY: &str = "44444444-4444-4444-8444-444444444444";
    const MOCK: &str = "55555555-5555-4555-8555-555555555555";
    const DROP: &str = "66666666-6666-4666-8666-666666666666";
    const RESPONSE_HEADER: &str = "77777777-7777-4777-8777-777777777777";
    const RESPONSE_BODY: &str = "88888888-8888-4888-8888-888888888888";
    const SCRIPT: &str = "99999999-9999-4999-8999-999999999999";
    const REDIRECT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const HOSTS: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const MAP: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const GATEWAY: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    const MIRROR: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    const DECRYPT: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";

    fn compile(rules: Value) -> Pipeline {
        Pipeline::compile(serde_json::from_value(rules).expect("rules deserialize"))
            .expect("rules compile")
    }

    fn request(url: &str) -> HookRequest {
        HookRequest::from_parts(
            "GET",
            url,
            vec![HookHeader {
                key: "host".into(),
                value: "example.test".into(),
            }],
            b"",
        )
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client")
    }

    #[tokio::test]
    async fn stages_run_in_fixed_order_not_document_order() {
        let pipeline = compile(json!([
            {"id": DELAY, "enabled": true, "match": "/x", "action": "delay", "delayMs": 0},
            {"id": HEADER, "enabled": true, "match": "/x", "action": "request-header", "key": "x-order", "value": "1"},
            {"id": FILTER, "enabled": true, "match": "example.test", "action": "host-filter"}
        ]));
        let mut request = request("http://example.test/x");
        let mut trace = Vec::new();
        let outcome = pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        assert!(matches!(outcome, RequestOutcome::Forward));
        assert_eq!(trace, vec![FILTER, HEADER, DELAY]);
        assert!(request
            .headers
            .iter()
            .any(|header| header.key == "x-order" && header.value == "1"));
    }

    #[tokio::test]
    async fn host_filter_skips_every_rule_for_other_hosts() {
        let pipeline = compile(json!([
            {"id": FILTER, "enabled": true, "match": "api.example.test", "action": "host-filter"},
            {"id": MOCK, "enabled": true, "match": "/x", "action": "mock", "status": 200, "body": "no"}
        ]));
        let mut request = request("http://other.test/x");
        let mut trace = Vec::new();
        let outcome = pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        assert!(matches!(outcome, RequestOutcome::Forward));
        assert!(trace.is_empty());
    }

    #[tokio::test]
    async fn hosts_rewrites_only_the_authority() {
        let pipeline = compile(json!([
            {"id": HOSTS, "enabled": true, "match": "/a", "action": "hosts", "target": "127.0.0.1:8080"}
        ]));
        let mut request = request("http://example.test/a?b=1");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        assert_eq!(request.url, "http://127.0.0.1:8080/a?b=1");
        assert_eq!(trace, vec![HOSTS]);
    }

    #[tokio::test]
    async fn block_short_circuits_the_request() {
        let pipeline = compile(json!([
            {"id": DROP, "enabled": true, "match": "/blocked", "action": "drop"}
        ]));
        let mut request = request("http://example.test/blocked");
        let mut trace = Vec::new();
        let outcome = pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        assert!(matches!(outcome, RequestOutcome::Drop));
        assert_eq!(trace, vec![DROP]);
    }

    #[tokio::test]
    async fn mock_and_redirect_produce_local_responses() {
        let pipeline = compile(json!([
            {"id": MOCK, "enabled": true, "match": "/mocked", "action": "mock", "status": 201, "body": "mocked", "contentType": "text/x-test"}
        ]));
        let mut mock_request = request("http://example.test/mocked");
        let mut trace = Vec::new();
        match pipeline
            .apply_request(&client(), &mut mock_request, &mut trace)
            .await
        {
            RequestOutcome::Respond(response) => {
                assert_eq!(response.status, 201);
                assert_eq!(response.body, b"mocked");
                assert_eq!(response.headers[0].value, "text/x-test");
            }
            _ => panic!("mock must respond"),
        }
        let pipeline = compile(json!([
            {"id": REDIRECT, "enabled": true, "match": "/old", "action": "redirect", "status": 302, "target": "https://example.test/new"}
        ]));
        let mut redirect_request = request("http://example.test/old");
        let mut trace = Vec::new();
        match pipeline
            .apply_request(&client(), &mut redirect_request, &mut trace)
            .await
        {
            RequestOutcome::Respond(response) => {
                assert_eq!(response.status, 302);
                assert_eq!(response.headers[0].key, "location");
                assert_eq!(response.headers[0].value, "https://example.test/new");
            }
            _ => panic!("redirect must respond"),
        }
    }

    #[tokio::test]
    async fn request_and_response_rewrites_apply_in_stage_order() {
        let pipeline = compile(json!([
            {"id": RESPONSE_BODY, "enabled": true, "match": "/edit", "action": "response-body", "body": "new body"},
            {"id": BODY, "enabled": true, "match": "/edit", "action": "request-body", "body": "new request"},
            {"id": RESPONSE_HEADER, "enabled": true, "match": "/edit", "action": "response-header", "key": "x-response", "value": "yes"},
            {"id": HEADER, "enabled": true, "match": "/edit", "action": "request-header", "key": "x-request", "value": "yes"}
        ]));
        let mut request = request("http://example.test/edit");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        assert_eq!(request.body.as_deref(), Some("new request"));
        assert!(request
            .headers
            .iter()
            .any(|header| header.key == "x-request"));
        let mut response = HookResponse::from_parts(200, Vec::new(), b"old body");
        let outcome = pipeline.apply_response(&request, &mut response, &mut trace);
        assert!(matches!(outcome, ResponseOutcome::Continue));
        assert_eq!(response.body.as_deref(), Some("new body"));
        assert!(response
            .headers
            .iter()
            .any(|header| header.key == "x-response"));
        // All four rules share the rewrite stage, so document order is preserved.
        assert_eq!(trace, vec![BODY, HEADER, RESPONSE_BODY, RESPONSE_HEADER]);
    }

    #[tokio::test]
    async fn map_remote_and_gateway_target_the_upstream() {
        let pipeline = compile(json!([
            {"id": MAP, "enabled": true, "match": "/map", "action": "map-remote", "target": "http://origin.test:9000/replaced"}
        ]));
        let mut map_request = request("http://example.test/map");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut map_request, &mut trace)
            .await;
        assert_eq!(map_request.url, "http://origin.test:9000/replaced");

        let pipeline = compile(json!([
            {"id": GATEWAY, "enabled": true, "match": "/gate", "action": "gateway", "target": "http://gateway.test:9001"}
        ]));
        let mut gateway_request = request("http://example.test/gate?q=1");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut gateway_request, &mut trace)
            .await;
        assert_eq!(gateway_request.url, "http://gateway.test:9001/gate?q=1");
    }

    #[tokio::test]
    async fn mirror_copies_without_credential_headers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("mirror listener");
        let address = listener.local_addr().expect("address");
        let origin = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let mut buffer = [0u8; 8192];
            let count = socket.read(&mut buffer).expect("read");
            socket
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .expect("write");
            String::from_utf8_lossy(&buffer[..count]).to_string()
        });
        let pipeline = compile(json!([
            {"id": MIRROR, "enabled": true, "match": "/copy", "action": "mirror", "target": format!("http://{address}")}
        ]));
        let mut request = HookRequest::from_parts(
            "POST",
            "http://example.test/copy",
            vec![
                HookHeader {
                    key: "host".into(),
                    value: "example.test".into(),
                },
                HookHeader {
                    key: "authorization".into(),
                    value: "Bearer secret".into(),
                },
                HookHeader {
                    key: "x-fixture".into(),
                    value: "kept".into(),
                },
            ],
            b"payload",
        );
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        let seen = origin.join().expect("mirror thread");
        assert!(!seen.to_ascii_lowercase().contains("authorization"));
        assert!(seen.to_ascii_lowercase().contains("x-fixture"));
        assert!(trace.iter().any(|entry| entry.ends_with(":mirror-ok")));
    }

    #[tokio::test]
    async fn script_on_request_can_modify_or_respond_or_drop() {
        let modify = json!([
            {"id": SCRIPT, "enabled": true, "match": "/script", "action": "script", "key": "request",
             "body": "function onRequest(request) { request.headers.push({key:'x-script', value:'yes'}); return {action:'modify', request:{headers:request.headers, body:'scripted request'}}; }"}
        ]);
        let pipeline = compile(modify);
        let mut modify_request = request("http://example.test/script");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut modify_request, &mut trace)
            .await;
        assert_eq!(modify_request.body.as_deref(), Some("scripted request"));
        assert!(modify_request
            .headers
            .iter()
            .any(|header| header.key == "x-script" && header.value == "yes"));
        assert_eq!(trace, vec![SCRIPT]);

        let respond = json!([
            {"id": SCRIPT, "enabled": true, "match": "/script", "action": "script", "key": "request",
             "body": "function onRequest() { return {action:'respond', status:201, body:'from script'}; }"}
        ]);
        let pipeline = compile(respond);
        let mut respond_request = request("http://example.test/script");
        let mut trace = Vec::new();
        match pipeline
            .apply_request(&client(), &mut respond_request, &mut trace)
            .await
        {
            RequestOutcome::Respond(response) => {
                assert_eq!(response.status, 201);
                assert_eq!(response.body, b"from script");
            }
            _ => panic!("script must respond"),
        }

        let drop = json!([
            {"id": SCRIPT, "enabled": true, "match": "/script", "action": "script", "key": "request",
             "body": "function onRequest() { return {action:'drop'}; }"}
        ]);
        let pipeline = compile(drop);
        let mut drop_request = request("http://example.test/script");
        let mut trace = Vec::new();
        let outcome = pipeline
            .apply_request(&client(), &mut drop_request, &mut trace)
            .await;
        assert!(matches!(outcome, RequestOutcome::Drop));
    }

    #[tokio::test]
    async fn wasm_and_python_scripts_use_the_same_hook_abi() {
        use base64::Engine as _;

        let action = r#"{"action":"modify","request":{"body":"wasm body"}}"#;
        let wat = format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "on_request") (param i32 i32) (result i64) i64.const {}))"#,
            action.replace('"', "\\\""),
            action.len()
        );
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(wat::parse_str(&wat).expect("wat"));
        let pipeline = compile(json!([{
            "id": SCRIPT, "enabled": true, "match": "/wasm", "action": "script",
            "adapter": "wasm", "key": "request", "body": encoded
        }]));
        let mut wasm_request = request("http://example.test/wasm");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut wasm_request, &mut trace)
            .await;
        assert_eq!(wasm_request.body.as_deref(), Some("wasm body"));
        assert_eq!(trace, vec![SCRIPT]);

        if !crate::scripts::python_available() {
            return;
        }
        let pipeline = compile(json!([{
            "id": SCRIPT, "enabled": true, "match": "/python", "action": "script",
            "adapter": "python", "key": "request",
            "body": "def on_request(request):\n    return {'action': 'modify', 'request': {'body': 'python body'}}\n"
        }]));
        let mut python_request = request("http://example.test/python");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut python_request, &mut trace)
            .await;
        assert_eq!(python_request.body.as_deref(), Some("python body"));
        assert_eq!(trace, vec![SCRIPT]);
    }

    #[tokio::test]
    async fn script_on_response_can_modify_the_reply() {
        let pipeline = compile(json!([
            {"id": SCRIPT, "enabled": true, "match": "/edit", "action": "script", "key": "response",
             "body": "function onResponse(request, response) { return {action:'modify', response:{status:202, body:'patched'}}; }"}
        ]));
        let request = request("http://example.test/edit");
        let mut response = HookResponse::from_parts(200, Vec::new(), b"original");
        let mut trace = Vec::new();
        let outcome = pipeline.apply_response(&request, &mut response, &mut trace);
        assert!(matches!(outcome, ResponseOutcome::Continue));
        assert_eq!(response.status, 202);
        assert_eq!(response.body.as_deref(), Some("patched"));
        assert_eq!(trace, vec![SCRIPT]);
    }

    #[tokio::test]
    async fn script_failures_are_traced_and_fail_open() {
        for source in [
            "function onRequest() { throw new Error('boom'); }",
            "function onRequest() { return {action:'explode'}; }",
            "async function onRequest() { return {action:'continue'}; }",
        ] {
            let pipeline = compile(json!([
                {"id": SCRIPT, "enabled": true, "match": "/edit", "action": "script", "key": "request", "body": source}
            ]));
            let mut request = request("http://example.test/edit");
            let mut trace = Vec::new();
            let outcome = pipeline
                .apply_request(&client(), &mut request, &mut trace)
                .await;
            assert!(matches!(outcome, RequestOutcome::Forward));
            assert_eq!(trace, vec![format!("{SCRIPT}:script-error")]);
        }
    }

    #[tokio::test]
    async fn script_budget_stops_after_eight_rules() {
        let rules: Vec<Value> = (0..9)
            .map(|index| {
                json!({
                    "id": uuid::Uuid::from_u128(index + 1).to_string(),
                    "enabled": true,
                    "match": "/x",
                    "action": "script",
                    "key": "request",
                    "body": "function onRequest() { return {action:'continue'}; }"
                })
            })
            .collect();
        let pipeline = compile(json!(rules));
        let mut request = request("http://example.test/x");
        let mut trace = Vec::new();
        pipeline
            .apply_request(&client(), &mut request, &mut trace)
            .await;
        assert!(trace.iter().any(|entry| entry.ends_with(":script-budget")));
    }

    #[test]
    fn decrypt_rules_rewrite_only_the_recorded_body() {
        use aes::cipher::generic_array::GenericArray;
        use aes::cipher::{BlockEncrypt, KeyInit};
        const KEY: &str = "2b7e151628aed2a6abf7158809cf4f3c";
        let key: Vec<u8> = (0..KEY.len() / 2)
            .map(|index| u8::from_str_radix(&KEY[index * 2..index * 2 + 2], 16).unwrap())
            .collect();
        let mut ciphertext = b"traffic-studio!!".to_vec();
        aes::Aes128::new_from_slice(&key)
            .unwrap()
            .encrypt_block(GenericArray::from_mut_slice(&mut ciphertext));

        let pipeline = compile(json!([
            {"id": DECRYPT, "enabled": true, "match": "example.test", "action": "decrypt",
             "key": "response",
             "body": format!(r#"{{"mode":"ecb","key":"{KEY}","keyEncoding":"hex"}}"#)}
        ]));
        let request = request("http://example.test/x");
        let response = HookResponse::from_parts(200, Vec::new(), &ciphertext);
        let mut trace = Vec::new();
        let decrypted = pipeline.decrypt_for_record(&request, Some(&response), &mut trace);
        assert_eq!(decrypted.request, None);
        assert_eq!(
            decrypted.response.as_deref(),
            Some(&b"traffic-studio!!"[..])
        );
        assert_eq!(trace, vec![format!("{DECRYPT}:decrypt-ok")]);

        // A body that cannot be a CBC/ECB ciphertext fails open and leaves the
        // wire bytes to be recorded as-is.
        let bad = compile(json!([
            {"id": DECRYPT, "enabled": true, "match": "example.test", "action": "decrypt",
             "key": "response",
             "body": r#"{"mode":"ecb","key":"00000000000000000000000000000000","keyEncoding":"hex"}"#}
        ]));
        let short = HookResponse::from_parts(200, Vec::new(), &ciphertext[..15]);
        let mut trace = Vec::new();
        let decrypted = bad.decrypt_for_record(&request, Some(&short), &mut trace);
        assert_eq!(decrypted.response, None);
        assert_eq!(trace, vec![format!("{DECRYPT}:decrypt-error")]);
    }
}
