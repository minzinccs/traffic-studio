//! Capture-hook adapter on the shared bounded `rquickjs` runtime.
//!
//! Separate from the API-script runner because capture hooks return an action
//! (`continue`/`modify`/`respond`/`drop`) instead of request/assertion summaries.
//! The hardening is identical: fresh context, no host bindings, 16 MiB heap,
//! 256 KiB stack, one-second deadline and a 1 MiB result ceiling.

use crate::domain::{ApiError, ApiResult};
use rquickjs::{Context, Runtime};
use serde_json::Value;
use std::time::{Duration, Instant};

/// Evaluate one hook phase for one exchange. `phase` is `request` or `response`.
pub fn run_hook(phase: &str, source: &str, input: &Value) -> ApiResult<Value> {
    let encoded = serde_json::to_string(input)?;
    if source.len() > 65536 || encoded.len() > 256 * 1024 {
        return Err(ApiError::new(
            "validation",
            "Hook limit: 64 KiB source and 256 KiB input.",
        ));
    }
    let runtime =
        Runtime::new().map_err(|_| ApiError::new("script", "Could not create hook runtime."))?;
    runtime.set_memory_limit(16 * 1024 * 1024);
    runtime.set_max_stack_size(256 * 1024);
    let deadline = Instant::now() + Duration::from_secs(1);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context = Context::full(&runtime)
        .map_err(|_| ApiError::new("script", "Could not create hook context."))?;
    let output: String = context.with(|ctx| -> ApiResult<String> {
        ctx.globals()
            .set("__input", encoded)
            .map_err(|_| ApiError::new("script", "Hook input unavailable."))?;
        ctx.globals()
            .set("__source", source)
            .map_err(|_| ApiError::new("script", "Hook source unavailable."))?;
        ctx.globals()
            .set("__phase", phase)
            .map_err(|_| ApiError::new("script", "Hook phase unavailable."))?;
        ctx.eval(include_str!("hook_runner.js")).map_err(|_| {
            ApiError::new(
                "script",
                "Hook failed, exceeded limits, or used an unsupported API. No exception text is logged.",
            )
        })
    })?;
    if output.len() > 1024 * 1024 {
        return Err(ApiError::new("quota", "Hook result exceeds 1 MiB."));
    }
    serde_json::from_str(&output)
        .map_err(|_| ApiError::new("script", "Hook returned invalid JSON."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input() -> Value {
        json!({
            "request": {
                "method": "GET",
                "url": "http://example.test/",
                "headers": [],
                "body": null,
                "binaryBody": false
            }
        })
    }

    #[test]
    fn missing_callbacks_continue() {
        let output = run_hook("request", "// no hooks", &input()).expect("hook");
        assert_eq!(output["action"], "continue");
    }

    #[test]
    fn hooks_receive_the_exchange_and_return_actions() {
        let source = "function on_request(request) { return {action:'modify', request:{body: request.url}}; }";
        let output = run_hook("request", source, &input()).expect("hook");
        assert_eq!(output["action"], "modify");
        assert_eq!(output["request"]["body"], "http://example.test/");
    }

    #[test]
    fn async_hooks_are_rejected() {
        let error = run_hook(
            "request",
            "async function onRequest(){ return {action:'continue'}; }",
            &input(),
        )
        .unwrap_err();
        assert_eq!(error.code, "script");
    }

    #[test]
    fn source_and_input_limits_apply() {
        assert_eq!(
            run_hook("request", &"x".repeat(65537), &json!({}))
                .unwrap_err()
                .code,
            "validation"
        );
        let big = json!({ "request": { "body": "x".repeat(300 * 1024) } });
        assert_eq!(
            run_hook("request", "function onRequest(){}", &big)
                .unwrap_err()
                .code,
            "validation"
        );
    }
}
