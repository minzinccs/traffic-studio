use crate::{domain::*, storage::Database};
use base64::Engine as _;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

/// Base64 body ceiling for WASM rule modules (fits the 1 MB document limit).
pub(crate) const WASM_BODY_LIMIT: usize = 720 * 1024;
/// Decoded WASM module ceiling.
pub(crate) const WASM_MODULE_LIMIT: usize = 512 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Rule {
    pub(crate) id: String,
    pub(crate) enabled: bool,
    #[serde(rename = "match")]
    pub(crate) matcher: String,
    #[serde(default)]
    pub(crate) method: String,
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) adapter: String,
    #[serde(default)]
    pub(crate) value: String,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) target: String,
    #[serde(default)]
    pub(crate) status: u16,
    #[serde(default)]
    pub(crate) delay_ms: u32,
    #[serde(default)]
    pub(crate) content_type: String,
}
pub fn validate(rules: &[Rule]) -> ApiResult<()> {
    if rules.len() > 200 {
        return Err(ApiError::new("validation", "Limit rule sets to 200 rules."));
    }
    let mut ids = std::collections::HashSet::new();
    let mut total = 0;
    let mut mirrors = 0;
    for rule in rules {
        valid_id(&rule.id)?;
        if !ids.insert(&rule.id) || rule.matcher.is_empty() || rule.matcher.len() > 2048 {
            return Err(ApiError::new(
                "validation",
                "Rules need unique UUIDs and nonempty URL substring matches.",
            ));
        }
        if !rule.method.is_empty()
            && rule.method != "*"
            && (!rule
                .method
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c == b'-')
                || rule.method.len() > 20)
        {
            return Err(ApiError::new(
                "validation",
                "Rule method must be an uppercase HTTP method or *.",
            ));
        }
        if ![
            "mock",
            "request-header",
            "request-body",
            "response-header",
            "response-body",
            "redirect",
            "map-remote",
            "gateway",
            "mirror",
            "delay",
            "drop",
            "breakpoint",
            "response-breakpoint",
            // Rust-core pipeline stages. The sidecar adapter ignores these, so
            // `validate_for_engine(.., false)` rejects them for that engine.
            "host-filter",
            "hosts",
            "script",
            "decrypt",
        ]
        .contains(&rule.action.as_str())
        {
            return Err(ApiError::new(
                "unsupported",
                "This rule action has no native implementation.",
            ));
        }
        if rule.enabled && rule.action == "mirror" {
            mirrors += 1;
            if mirrors > 4 {
                return Err(ApiError::new(
                    "quota",
                    "At most four enabled mirror targets are allowed.",
                ));
            }
        }
        total += rule.value.len() + rule.target.len() + rule.matcher.len();
        // WASM bodies carry binary modules; they are bounded separately instead
        // of counting against the 200 KiB text budget.
        if !(rule.action == "script" && rule.adapter == "wasm") {
            total += rule.body.len();
        }
        if total > 200 * 1024 || rule.delay_ms > 30000 {
            return Err(ApiError::new(
                "validation",
                "Rule size/delay limit exceeded.",
            ));
        }
        if rule.action.ends_with("-header") {
            if rule.key.is_empty()
                || rule.key.len() > 128
                || !rule
                    .key
                    .bytes()
                    .all(|v| v.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&v))
                || rule.value.contains(['\r', '\n'])
                || [
                    "host",
                    "content-length",
                    "transfer-encoding",
                    "connection",
                    "upgrade",
                ]
                .contains(&rule.key.to_lowercase().as_str())
            {
                return Err(ApiError::new(
                    "validation",
                    "Invalid header or transport-owned header.",
                ));
            }
        }
        if ["mock", "redirect"].contains(&rule.action.as_str())
            && !(200..=599).contains(&rule.status)
        {
            return Err(ApiError::new(
                "validation",
                "Response status must be 200–599.",
            ));
        }
        if ["redirect", "map-remote", "gateway", "mirror"].contains(&rule.action.as_str()) {
            let url = reqwest::Url::parse(&rule.target)
                .map_err(|_| ApiError::new("validation", "Invalid rule target URL."))?;
            if !["http", "https"].contains(&url.scheme())
                || !url.username().is_empty()
                || url.password().is_some()
                || ["gateway", "mirror"].contains(&rule.action.as_str())
                    && (!matches!(url.path(), "" | "/")
                        || url.query().is_some()
                        || url.fragment().is_some())
            {
                return Err(ApiError::new("validation","Use an HTTP(S) target without credentials; gateway/mirror need an origin only."));
            }
        }
        if rule.content_type.contains(['\r', '\n']) || rule.content_type.len() > 160 {
            return Err(ApiError::new(
                "validation",
                "Invalid response Content-Type.",
            ));
        }
        if rule.action == "host-filter" && rule.matcher.len() > 253 {
            return Err(ApiError::new(
                "validation",
                "Host filters match a host, not a URL: keep the match under 254 characters.",
            ));
        }
        if rule.action == "hosts" && parse_host_target(&rule.target).is_none() {
            return Err(ApiError::new(
                "validation",
                "Hosts rules need a host[:port] target without a scheme or path.",
            ));
        }
        if rule.action == "script" {
            match rule.adapter.as_str() {
                "" | "js" | "python" => {
                    if rule.body.is_empty() || rule.body.len() > 64 * 1024 {
                        return Err(ApiError::new(
                            "validation",
                            "Script rules need 1 byte to 64 KiB of script source in body.",
                        ));
                    }
                }
                "wasm" => {
                    wasm_module(&rule.body)?;
                }
                _ => {
                    return Err(ApiError::new(
                        "validation",
                        "Script rule adapter must be js, wasm or python.",
                    ))
                }
            }
            if !matches!(
                rule.key.to_ascii_lowercase().as_str(),
                "" | "both" | "request" | "response"
            ) {
                return Err(ApiError::new(
                    "validation",
                    "Script rule phase (key) must be request, response or both.",
                ));
            }
        } else if !rule.adapter.is_empty() {
            return Err(ApiError::new(
                "validation",
                "Only script rules use an adapter.",
            ));
        }
        if rule.action == "decrypt" {
            if rule.body.is_empty() || rule.body.len() > 4096 {
                return Err(ApiError::new(
                    "validation",
                    "Decrypt rules need a 1–4096 byte JSON cipher spec in body.",
                ));
            }
            crate::decoder::AesCipher::parse(&rule.body)?;
            if !matches!(
                rule.key.to_ascii_lowercase().as_str(),
                "" | "both" | "request" | "response"
            ) {
                return Err(ApiError::new(
                    "validation",
                    "Decrypt rule phase (key) must be request, response or both.",
                ));
            }
        }
    }
    Ok(())
}

/// Reject rules an engine cannot honour instead of silently ignoring them.
///
/// Breakpoints exist only in the sidecar; `host-filter`/`hosts`/`script`/`decrypt`
/// exist only in the Rust core pipeline.
pub fn validate_for_engine(rules: &[Rule], rust: bool) -> ApiResult<()> {
    for rule in rules {
        if rust {
            if matches!(rule.action.as_str(), "breakpoint" | "response-breakpoint") {
                return Err(ApiError::new(
                    "unsupported",
                    "Breakpoints are not implemented in the Rust capture core. Remove breakpoint rules before starting capture.",
                ));
            }
        } else if matches!(
            rule.action.as_str(),
            "host-filter" | "hosts" | "script" | "decrypt"
        ) {
            return Err(ApiError::new(
                "unsupported",
                "host-filter, hosts, script and decrypt rules are only supported by the Rust capture core. Use rules with a sidecar action or select the Rust engine.",
            ));
        }
    }
    Ok(())
}

/// Decode the base64 WASM module stored in a script rule's `body`.
///
/// Accepts an optional `data:application/wasm;base64,` prefix so pasted modules
/// work, and rejects anything that is not a binary WebAssembly module.
pub(crate) fn wasm_module(body: &str) -> ApiResult<Vec<u8>> {
    if body.len() > WASM_BODY_LIMIT {
        return Err(ApiError::new(
            "validation",
            "WASM script bodies are limited to 720 KiB of base64.",
        ));
    }
    let trimmed = body.trim();
    let encoded = trimmed
        .strip_prefix("data:application/wasm;base64,")
        .unwrap_or(trimmed);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| {
            ApiError::new(
                "validation",
                "WASM script body must be base64-encoded binary.",
            )
        })?;
    if bytes.len() > WASM_MODULE_LIMIT || !bytes.starts_with(b"\0asm") {
        return Err(ApiError::new(
            "validation",
            "WASM script body must be a binary module of at most 512 KiB.",
        ));
    }
    Ok(bytes)
}

/// Parse a `host[:port]` authority (IPv6 in brackets, no scheme or path).
pub(crate) fn parse_host_target(target: &str) -> Option<(String, Option<u16>)> {
    if target.is_empty()
        || target.len() > 300
        || target.contains(['/', '\\', '@', '?', '#', ' ', '\t', '\r', '\n'])
    {
        return None;
    }
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        (host, port)
    } else {
        match target.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return None;
                }
                (host, Some(port))
            }
            None => (target, None),
        }
    };
    if host.is_empty()
        || host.len() > 253
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        return None;
    }
    let port = match port {
        None => None,
        Some(value) => {
            if value.is_empty() {
                return None;
            }
            let port = value.parse::<u16>().ok()?;
            if port == 0 {
                return None;
            }
            Some(port)
        }
    };
    Some((host.to_string(), port))
}
pub fn reject_listener_recursion(rules: &[Rule], port: u16) -> ApiResult<()> {
    for rule in rules {
        if rule.enabled && ["map-remote", "gateway", "mirror"].contains(&rule.action.as_str()) {
            let target = reqwest::Url::parse(&rule.target)
                .map_err(|_| ApiError::new("validation", "Invalid rule target URL."))?;
            if target.port_or_known_default() == Some(port)
                && matches!(target.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            {
                return Err(ApiError::new(
                    "validation",
                    "Rule target points back to the active proxy listener.",
                ));
            }
        }
    }
    Ok(())
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRules {
    pub id: String,
    pub revision: i64,
}
impl Database {
    pub fn active_rules(&self, workspace: &str) -> ApiResult<Option<ActiveRules>> {
        let connection = self.lock()?;
        Self::require_workspace(&connection, workspace)?;
        connection
            .query_row(
                "SELECT rule_set_id,revision FROM active_rules WHERE workspace_id=?1",
                [workspace],
                |r| {
                    Ok(ActiveRules {
                        id: r.get(0)?,
                        revision: r.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
    pub fn set_active_rules(&self, workspace: &str, id: &str, revision: i64) -> ApiResult<()> {
        valid_id(id)?;
        let mut connection = self.lock()?;
        Self::require_workspace(&connection, workspace)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<(String, i64)> = tx
            .query_row(
                "SELECT kind,revision FROM entities WHERE workspace_id=?1 AND id=?2",
                params![workspace, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if !current.is_some_and(|(kind, value)| kind == "rule_set" && value == revision) {
            return Err(ApiError::new(
                "conflict",
                "Applied rule set changed before activation could be saved.",
            ));
        }
        tx.execute("INSERT INTO active_rules(workspace_id,rule_set_id,revision) VALUES(?1,?2,?3) ON CONFLICT(workspace_id) DO UPDATE SET rule_set_id=excluded.rule_set_id,revision=excluded.revision",params![workspace,id,revision])?;
        tx.commit()?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mirror_target_and_limit_cannot_recurse() {
        let id = uuid::Uuid::new_v4().to_string();
        let one = serde_json::json!([{"id":id,"enabled":true,"match":"/","action":"mirror","target":"http://127.0.0.1:8899"}]);
        let rules: Vec<Rule> = serde_json::from_value(one).unwrap();
        validate(&rules).unwrap();
        assert!(reject_listener_recursion(&rules, 8899).is_err());
        let many=(0..5).map(|_|serde_json::json!({"id":uuid::Uuid::new_v4().to_string(),"enabled":true,"match":"/","action":"mirror","target":"http://example.invalid"})).collect::<Vec<_>>();
        let rules: Vec<Rule> = serde_json::from_value(serde_json::json!(many)).unwrap();
        assert!(validate(&rules).is_err());
    }

    #[test]
    fn rust_only_rules_are_engine_scoped() {
        let rules: Vec<Rule> = serde_json::from_value(serde_json::json!([{
            "id": uuid::Uuid::new_v4().to_string(),
            "enabled": true,
            "match": "api.example.test",
            "action": "host-filter"
        }]))
        .unwrap();
        validate_for_engine(&rules, true).unwrap();
        assert_eq!(
            validate_for_engine(&rules, false).unwrap_err().code,
            "unsupported"
        );

        let rules: Vec<Rule> = serde_json::from_value(serde_json::json!([{
            "id": uuid::Uuid::new_v4().to_string(),
            "enabled": true,
            "match": "/",
            "action": "breakpoint"
        }]))
        .unwrap();
        assert_eq!(
            validate_for_engine(&rules, true).unwrap_err().code,
            "unsupported"
        );
        validate_for_engine(&rules, false).unwrap();
    }

    #[test]
    fn hosts_targets_must_be_plain_authorities() {
        let rules = |target: &str| -> Vec<Rule> {
            serde_json::from_value(serde_json::json!([{
                "id": uuid::Uuid::new_v4().to_string(),
                "enabled": true,
                "match": "/",
                "action": "hosts",
                "target": target
            }]))
            .unwrap()
        };
        validate(&rules("127.0.0.1:8080")).unwrap();
        validate(&rules("[::1]:8080")).unwrap();
        validate(&rules("example.test")).unwrap();
        for bad in [
            "http://example.test",
            "example.test/path",
            "example.test:0",
            "::1",
        ] {
            assert!(validate(&rules(bad)).is_err(), "{bad}");
        }
        assert_eq!(
            parse_host_target("127.0.0.1:8080"),
            Some(("127.0.0.1".into(), Some(8080)))
        );
        assert_eq!(parse_host_target("[::1]"), Some(("::1".into(), None)));
    }

    #[test]
    fn script_rules_require_source_and_phase() {
        let rules = |body: &str, key: &str| -> serde_json::Value {
            serde_json::json!([{
                "id": uuid::Uuid::new_v4().to_string(),
                "enabled": true,
                "match": "/",
                "action": "script",
                "body": body,
                "key": key
            }])
        };
        let parsed: Vec<Rule> = serde_json::from_value(rules(
            "function onRequest(){return {action:'continue'}}",
            "request",
        ))
        .unwrap();
        validate(&parsed).unwrap();
        let parsed: Vec<Rule> = serde_json::from_value(rules("", "request")).unwrap();
        assert_eq!(validate(&parsed).unwrap_err().code, "validation");
        let parsed: Vec<Rule> =
            serde_json::from_value(rules("function onRequest(){}", "later")).unwrap();
        assert_eq!(validate(&parsed).unwrap_err().code, "validation");
    }

    #[test]
    fn script_adapters_are_validated() {
        use base64::Engine as _;
        let rule = |action: &str, adapter: &str, body: &str| -> Vec<Rule> {
            serde_json::from_value(serde_json::json!([{
                "id": uuid::Uuid::new_v4().to_string(),
                "enabled": true,
                "match": "/",
                "action": action,
                "adapter": adapter,
                "key": "request",
                "body": body
            }]))
            .unwrap()
        };
        validate(&rule("script", "", "x")).unwrap();
        validate(&rule("script", "js", "x")).unwrap();
        validate(&rule("script", "python", "x")).unwrap();
        let module = base64::engine::general_purpose::STANDARD.encode(b"\0asm\x01\0\0\0");
        validate(&rule("script", "wasm", &module)).unwrap();
        let prefixed = format!("data:application/wasm;base64,{module}");
        validate(&rule("script", "wasm", &prefixed)).unwrap();

        for adapter in ["lua", "wasm-time"] {
            assert_eq!(
                validate(&rule("script", adapter, "x")).unwrap_err().code,
                "validation",
                "{adapter}"
            );
        }
        assert_eq!(
            validate(&rule("script", "wasm", "not base64!"))
                .unwrap_err()
                .code,
            "validation"
        );
        assert_eq!(
            validate(&rule("script", "wasm", "eA==")).unwrap_err().code,
            "validation"
        );
        assert_eq!(
            validate(&rule("request-header", "js", ""))
                .unwrap_err()
                .code,
            "validation"
        );
        assert_eq!(wasm_module(&module).unwrap(), b"\0asm\x01\0\0\0");
    }
}
