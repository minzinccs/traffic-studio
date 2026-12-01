//! Unified capture hook ABI.
//!
//! Built-in rules and script rules share one contract: a hook receives an
//! immutable [`HookRequest`] (plus a [`HookResponse`] on the response phase) and
//! answers with [`HookAction::Continue`], [`HookAction::Modify`],
//! [`HookAction::Respond`] or [`HookAction::Drop`]. The rule pipeline owns the
//! matching/ordering; adapters only translate one exchange.
//!
//! The first adapter is [`JsHook`], which evaluates a user script through the
//! bounded `rquickjs` runtime. Script sources are untrusted: they get no
//! file/network/shell/module bindings, a 16 MiB heap, a 256 KiB stack and a
//! one-second deadline. A hook that fails, times out or returns an invalid action
//! is reported in the flow trace (`<rule-id>:script-error`) and the request keeps
//! flowing unchanged — capture never invents a rewrite it did not perform.

use crate::domain::{ApiError, ApiResult};
use serde::{Deserialize, Serialize};

/// Maximum script source accepted from a rule document.
pub const SCRIPT_LIMIT: usize = 64 * 1024;
/// Per-flow body ceiling exposed to hook scripts (and accepted back).
pub const BODY_LIMIT: usize = 4 * 1024 * 1024;
/// Header list ceilings for script output.
pub const HEADER_COUNT_LIMIT: usize = 200;
pub const HEADER_VALUE_LIMIT: usize = 8 * 1024;
pub const HEADER_BYTES_LIMIT: usize = 64 * 1024;
pub const URL_LIMIT: usize = 8 * 1024;

/// A header pair in the hook contract, matching the flow-event shape (`{key,value}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookHeader {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<HookHeader>,
    /// UTF-8 body, or `None` for an empty/binary body.
    pub body: Option<String>,
    /// Set when the real body exists but is not valid UTF-8; scripts then see
    /// `body: null` and can still replace it with UTF-8 text.
    pub binary_body: bool,
    /// Original bytes for a non-UTF-8 body, kept so forwarding never drops the
    /// payload. Hidden from scripts; cleared when a hook replaces the body.
    #[serde(skip)]
    pub raw_body: Vec<u8>,
}

impl HookRequest {
    pub fn from_parts(method: &str, url: &str, headers: Vec<HookHeader>, body: &[u8]) -> Self {
        let (text, binary_body) = body_text(body);
        Self {
            method: method.to_string(),
            url: url.to_string(),
            headers,
            body: text,
            binary_body,
            raw_body: if binary_body {
                body.to_vec()
            } else {
                Vec::new()
            },
        }
    }
    pub fn body_bytes(&self) -> Vec<u8> {
        if self.binary_body {
            self.raw_body.clone()
        } else {
            self.body.as_deref().unwrap_or("").as_bytes().to_vec()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookResponse {
    pub status: u16,
    pub headers: Vec<HookHeader>,
    pub body: Option<String>,
    pub binary_body: bool,
    /// See [`HookRequest::raw_body`].
    #[serde(skip)]
    pub raw_body: Vec<u8>,
}

impl HookResponse {
    pub fn from_parts(status: u16, headers: Vec<HookHeader>, body: &[u8]) -> Self {
        let (text, binary_body) = body_text(body);
        Self {
            status,
            headers,
            body: text,
            binary_body,
            raw_body: if binary_body {
                body.to_vec()
            } else {
                Vec::new()
            },
        }
    }
    pub fn body_bytes(&self) -> Vec<u8> {
        if self.binary_body {
            self.raw_body.clone()
        } else {
            self.body.as_deref().unwrap_or("").as_bytes().to_vec()
        }
    }
}

fn body_text(body: &[u8]) -> (Option<String>, bool) {
    if body.is_empty() {
        return (None, false);
    }
    match std::str::from_utf8(body) {
        Ok(text) => (Some(text.to_string()), false),
        Err(_) => (None, true),
    }
}

/// Fields a script may change on the request leg.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestPatch {
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<Vec<HookHeader>>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Fields a script may change on the response leg.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResponsePatch {
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub headers: Option<Vec<HookHeader>>,
    #[serde(default)]
    pub body: Option<String>,
}

/// The unified hook result.
///
/// Scripts return JSON shaped as
/// `{"action":"continue"}`, `{"action":"modify","request":{...},"response":{...}}`,
/// `{"action":"respond","status":200,"headers":[...],"body":"..."}` or
/// `{"action":"drop"}`. A missing/`null` return is treated as `continue`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum HookAction {
    Continue,
    Modify {
        #[serde(default)]
        request: RequestPatch,
        #[serde(default)]
        response: ResponsePatch,
    },
    Respond {
        status: u16,
        #[serde(default)]
        headers: Vec<HookHeader>,
        #[serde(default)]
        body: String,
    },
    Drop,
}

impl HookAction {
    /// Validate every value a script can hand back before it reaches the proxy.
    pub fn validate(&self) -> ApiResult<()> {
        match self {
            Self::Continue | Self::Drop => Ok(()),
            Self::Modify { request, response } => {
                validate_request_patch(request)?;
                validate_response_patch(response)
            }
            Self::Respond {
                status,
                headers,
                body,
            } => {
                validate_status(*status)?;
                validate_headers(headers)?;
                if body.len() > BODY_LIMIT {
                    return Err(ApiError::new(
                        "validation",
                        "Hook response body exceeds the 4 MiB script limit.",
                    ));
                }
                Ok(())
            }
        }
    }
}

fn validate_status(status: u16) -> ApiResult<()> {
    if (200..=599).contains(&status) {
        Ok(())
    } else {
        Err(ApiError::new(
            "validation",
            "Hook responses must use a 200–599 status.",
        ))
    }
}

fn validate_request_patch(patch: &RequestPatch) -> ApiResult<()> {
    if let Some(method) = &patch.method {
        if method.is_empty()
            || method.len() > 20
            || !method.bytes().all(|c| c.is_ascii_uppercase() || c == b'-')
        {
            return Err(ApiError::new(
                "validation",
                "Hook request methods must be uppercase HTTP tokens.",
            ));
        }
    }
    if let Some(url) = &patch.url {
        if url.len() > URL_LIMIT {
            return Err(ApiError::new(
                "validation",
                "Hook request URL exceeds the 8 KiB limit.",
            ));
        }
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| ApiError::new("validation", "Hook request URL is invalid."))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(ApiError::new(
                "validation",
                "Hook request URLs must be plain HTTP(S) without credentials.",
            ));
        }
    }
    if let Some(headers) = &patch.headers {
        validate_headers(headers)?;
    }
    if let Some(body) = &patch.body {
        if body.len() > BODY_LIMIT {
            return Err(ApiError::new(
                "validation",
                "Hook request body exceeds the 4 MiB script limit.",
            ));
        }
    }
    Ok(())
}

fn validate_response_patch(patch: &ResponsePatch) -> ApiResult<()> {
    if let Some(status) = patch.status {
        validate_status(status)?;
    }
    if let Some(headers) = &patch.headers {
        validate_headers(headers)?;
    }
    if let Some(body) = &patch.body {
        if body.len() > BODY_LIMIT {
            return Err(ApiError::new(
                "validation",
                "Hook response body exceeds the 4 MiB script limit.",
            ));
        }
    }
    Ok(())
}

fn validate_headers(headers: &[HookHeader]) -> ApiResult<()> {
    if headers.len() > HEADER_COUNT_LIMIT {
        return Err(ApiError::new(
            "quota",
            "Hook header lists are limited to 200 entries.",
        ));
    }
    let mut total = 0;
    for header in headers {
        if header.key.is_empty()
            || header.key.len() > 128
            || !header
                .key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
            || header.value.len() > HEADER_VALUE_LIMIT
            || header.value.contains(['\r', '\n'])
        {
            return Err(ApiError::new(
                "validation",
                "Hook headers must use valid names without CR/LF.",
            ));
        }
        total += header.key.len() + header.value.len();
    }
    if total > HEADER_BYTES_LIMIT {
        return Err(ApiError::new(
            "quota",
            "Hook header lists are limited to 64 KiB.",
        ));
    }
    Ok(())
}

/// Which script callbacks a rule opts into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookPhase {
    Request,
    Response,
    Both,
}

impl HookPhase {
    pub fn parse(value: &str) -> ApiResult<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "both" => Ok(Self::Both),
            "request" => Ok(Self::Request),
            "response" => Ok(Self::Response),
            _ => Err(ApiError::new(
                "validation",
                "Script rule phase must be request, response or both.",
            )),
        }
    }
    pub fn request(self) -> bool {
        matches!(self, Self::Request | Self::Both)
    }
    pub fn response(self) -> bool {
        matches!(self, Self::Response | Self::Both)
    }
}

/// One script adapter. The pipeline calls exactly one phase method per leg.
pub trait Hook: Send + Sync {
    /// Whether this rule opted into the request leg.
    fn handles_request(&self) -> bool;
    /// Whether this rule opted into the response leg.
    fn handles_response(&self) -> bool;
    fn on_request(&self, request: &HookRequest) -> ApiResult<HookAction>;
    fn on_response(&self, request: &HookRequest, response: &HookResponse) -> ApiResult<HookAction>;
}

/// JavaScript adapter on top of the bounded `rquickjs` runner.
pub struct JsHook {
    source: String,
    phase: HookPhase,
}

impl JsHook {
    pub fn new(source: &str, phase: HookPhase) -> ApiResult<Self> {
        if source.trim().is_empty() || source.len() > SCRIPT_LIMIT {
            return Err(ApiError::new(
                "validation",
                "Script rules need 1 byte to 64 KiB of JavaScript.",
            ));
        }
        Ok(Self {
            source: source.to_string(),
            phase,
        })
    }
    fn call(&self, phase: &str, payload: serde_json::Value) -> ApiResult<HookAction> {
        let value = crate::scripts::run_hook(phase, &self.source, &payload)?;
        action_from_value(value)
    }
}

impl Hook for JsHook {
    fn handles_request(&self) -> bool {
        self.phase.request()
    }
    fn handles_response(&self) -> bool {
        self.phase.response()
    }
    fn on_request(&self, request: &HookRequest) -> ApiResult<HookAction> {
        if !self.phase.request() {
            return Ok(HookAction::Continue);
        }
        self.call("request", serde_json::json!({ "request": request }))
    }
    fn on_response(&self, request: &HookRequest, response: &HookResponse) -> ApiResult<HookAction> {
        if !self.phase.response() {
            return Ok(HookAction::Continue);
        }
        self.call(
            "response",
            serde_json::json!({ "request": request, "response": response }),
        )
    }
}

/// Sandboxed WASM adapter (Rust / TinyGo guests) with fuel and memory bounds.
pub struct WasmHook {
    runner: crate::scripts::WasmRunner,
    phase: HookPhase,
}

impl WasmHook {
    pub fn new(module: &[u8], phase: HookPhase) -> ApiResult<Self> {
        Ok(Self {
            runner: crate::scripts::WasmRunner::new(module)?,
            phase,
        })
    }
    fn call(&self, phase: &str, payload: serde_json::Value) -> ApiResult<HookAction> {
        action_from_value(self.runner.run(phase, &payload)?)
    }
}

impl Hook for WasmHook {
    fn handles_request(&self) -> bool {
        self.phase.request()
    }
    fn handles_response(&self) -> bool {
        self.phase.response()
    }
    fn on_request(&self, request: &HookRequest) -> ApiResult<HookAction> {
        if !self.phase.request() {
            return Ok(HookAction::Continue);
        }
        self.call("request", serde_json::json!({ "request": request }))
    }
    fn on_response(&self, request: &HookRequest, response: &HookResponse) -> ApiResult<HookAction> {
        if !self.phase.response() {
            return Ok(HookAction::Continue);
        }
        self.call(
            "response",
            serde_json::json!({ "request": request, "response": response }),
        )
    }
}

/// Persistent Python worker adapter. Not a sandbox; documented as such.
pub struct PythonHook {
    runner: crate::scripts::PythonRunner,
    phase: HookPhase,
}

impl PythonHook {
    pub fn new(source: &str, phase: HookPhase) -> ApiResult<Self> {
        if !crate::scripts::python_available() {
            return Err(ApiError::new(
                "unsupported",
                "Python hook rules need a local Python runtime. Install the bundled runtime or set TRAFFIC_STUDIO_PYTHON.",
            ));
        }
        Ok(Self {
            runner: crate::scripts::PythonRunner::new(source)?,
            phase,
        })
    }
    fn call(&self, phase: &str, payload: serde_json::Value) -> ApiResult<HookAction> {
        action_from_value(self.runner.run(phase, &payload)?)
    }
}

impl Hook for PythonHook {
    fn handles_request(&self) -> bool {
        self.phase.request()
    }
    fn handles_response(&self) -> bool {
        self.phase.response()
    }
    fn on_request(&self, request: &HookRequest) -> ApiResult<HookAction> {
        if !self.phase.request() {
            return Ok(HookAction::Continue);
        }
        self.call("request", serde_json::json!({ "request": request }))
    }
    fn on_response(&self, request: &HookRequest, response: &HookResponse) -> ApiResult<HookAction> {
        if !self.phase.response() {
            return Ok(HookAction::Continue);
        }
        self.call(
            "response",
            serde_json::json!({ "request": request, "response": response }),
        )
    }
}

fn action_from_value(value: serde_json::Value) -> ApiResult<HookAction> {
    let action: HookAction = serde_json::from_value(value).map_err(|_| {
        ApiError::new(
            "script",
            "Hook returned an unsupported action. Use continue, modify, respond or drop.",
        )
    })?;
    action.validate()?;
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_accept_the_documented_names() {
        assert_eq!(HookPhase::parse("").unwrap(), HookPhase::Both);
        assert_eq!(HookPhase::parse("both").unwrap(), HookPhase::Both);
        assert_eq!(HookPhase::parse("Request").unwrap(), HookPhase::Request);
        assert_eq!(HookPhase::parse("response").unwrap(), HookPhase::Response);
        assert_eq!(HookPhase::parse("later").unwrap_err().code, "validation");
    }

    #[test]
    fn actions_parse_the_script_abi() {
        let action: HookAction =
            serde_json::from_str(r#"{"action":"continue"}"#).expect("continue");
        assert_eq!(action, HookAction::Continue);
        let action: HookAction = serde_json::from_str(
            r#"{"action":"modify","request":{"headers":[{"key":"x-a","value":"1"}],"body":"new"}}"#,
        )
        .expect("modify");
        match action {
            HookAction::Modify { request, response } => {
                assert_eq!(request.body.as_deref(), Some("new"));
                assert_eq!(request.headers.unwrap()[0].key, "x-a");
                assert!(response.status.is_none());
            }
            _ => panic!("expected modify"),
        }
        let action: HookAction =
            serde_json::from_str(r#"{"action":"respond","status":201,"body":"ok"}"#)
                .expect("respond");
        assert_eq!(
            action,
            HookAction::Respond {
                status: 201,
                headers: Vec::new(),
                body: "ok".into()
            }
        );
        let action: HookAction = serde_json::from_str(r#"{"action":"drop"}"#).expect("drop");
        assert_eq!(action, HookAction::Drop);
    }

    #[test]
    fn invalid_actions_are_rejected_before_they_reach_the_proxy() {
        assert!(serde_json::from_str::<HookAction>(r#"{"action":"explode"}"#).is_err());
        let bad_status: HookAction =
            serde_json::from_str(r#"{"action":"respond","status":99}"#).unwrap();
        assert_eq!(bad_status.validate().unwrap_err().code, "validation");
        let bad_header: HookAction = serde_json::from_str(
            r#"{"action":"modify","request":{"headers":[{"key":"bad key","value":"1"}]}}"#,
        )
        .unwrap();
        assert_eq!(bad_header.validate().unwrap_err().code, "validation");
        let bad_url: HookAction =
            serde_json::from_str(r#"{"action":"modify","request":{"url":"file:///etc/passwd"}}"#)
                .unwrap();
        assert_eq!(bad_url.validate().unwrap_err().code, "validation");
    }

    #[test]
    fn binary_bodies_are_flagged_instead_of_mangled() {
        let request = HookRequest::from_parts(
            "POST",
            "http://example.test/",
            Vec::new(),
            &[0xff, 0xfe, 0xfd],
        );
        assert!(request.body.is_none());
        assert!(request.binary_body);
        assert_eq!(request.body_bytes(), vec![0xff, 0xfe, 0xfd]);
    }
}
