//! Sandboxed WASM capture-hook runner.
//!
//! Guest contract (implemented by Rust and TinyGo scripts):
//!
//! * export `memory`
//! * export `alloc(len: i32) -> i32` returning a guest offset for the input JSON
//! * export `on_request(ptr: i32, len: i32) -> i64` and/or
//!   `on_response(ptr: i32, len: i32) -> i64`
//! * return `0` to opt out (`continue`), otherwise pack the reply as
//!   `(ptr << 32) | len`; the bytes at that range must be a JSON hook action
//! * optional `dealloc(ptr: i32, len: i32)` is called for both buffers
//!
//! Camellia note: guests get no imports, no WASI, no clock and no entropy. CPU is
//! bounded by fuel, memory by a store limiter, and stack by the engine config.
//! A guest that imports anything fails to instantiate instead of gaining a host
//! capability.

use crate::domain::{ApiError, ApiResult};
use serde_json::Value;
use wasmtime::{
    Config, Engine, Instance, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
};

/// Largest compiled module accepted from a rule document.
pub const WASM_SOURCE_LIMIT: usize = 512 * 1024;
/// Guest linear memory ceiling.
pub const WASM_MEMORY_LIMIT: usize = 16 * 1024 * 1024;
/// Guest stack ceiling (engine-level).
pub const WASM_STACK_LIMIT: usize = 512 * 1024;
/// Deterministic CPU budget per hook call.
pub const WASM_FUEL: u64 = 5_000_000;
/// Largest JSON reply accepted from a guest.
pub const WASM_RESULT_LIMIT: usize = 1024 * 1024;
/// Largest JSON input handed to a guest (matches the JS adapter).
pub const WASM_INPUT_LIMIT: usize = 256 * 1024;

fn script_error(message: &'static str) -> ApiError {
    ApiError::new("script", message)
}

/// One compiled module. Instances are created per call so hook state cannot leak
/// between exchanges, matching the stateless JS adapter.
pub struct WasmRunner {
    engine: Engine,
    module: Module,
}

impl WasmRunner {
    pub fn new(bytes: &[u8]) -> ApiResult<Self> {
        if bytes.len() > WASM_SOURCE_LIMIT {
            return Err(ApiError::new(
                "validation",
                "WASM hook modules are limited to 512 KiB.",
            ));
        }
        if !bytes.starts_with(b"\0asm") {
            return Err(ApiError::new(
                "validation",
                "WASM hook body must be a binary module (base64 of \\0asm...).",
            ));
        }
        let mut config = Config::new();
        config.consume_fuel(true);
        config.max_wasm_stack(WASM_STACK_LIMIT);
        let engine = Engine::new(&config)
            .map_err(|_| script_error("Could not create the WASM hook engine."))?;
        let module = Module::new(&engine, bytes)
            .map_err(|_| script_error("WASM hook module could not be compiled."))?;
        Ok(Self { engine, module })
    }

    /// Evaluate one phase for one exchange. `phase` is `request` or `response`.
    pub fn run(&self, phase: &str, input: &Value) -> ApiResult<Value> {
        let encoded = serde_json::to_string(input)?;
        if encoded.len() > WASM_INPUT_LIMIT {
            return Err(ApiError::new("validation", "Hook limit: 256 KiB input."));
        }
        let limits = StoreLimitsBuilder::new()
            .memory_size(WASM_MEMORY_LIMIT)
            .instances(1)
            .build();
        let mut store = Store::new(&self.engine, limits);
        store.limiter(|limits| limits);
        store
            .set_fuel(WASM_FUEL)
            .map_err(|_| script_error("WASM fuel metering is unavailable."))?;
        let linker: Linker<StoreLimits> = Linker::new(&self.engine);
        // A guest with imports cannot link: there are no host functions to grant.
        let instance = linker
            .instantiate(&mut store, &self.module)
            .map_err(|_| script_error("WASM hook failed to instantiate."))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| script_error("WASM hooks must export linear memory."))?;
        let Some(entry) = phase_entry(&instance, &mut store, phase) else {
            return Ok(serde_json::json!({ "action": "continue" }));
        };

        let ptr = if encoded.is_empty() {
            0
        } else {
            let alloc = instance
                .get_typed_func::<i32, i32>(&mut store, "alloc")
                .map_err(|_| script_error("WASM hooks must export alloc(len)."))?;
            let checked = i32::try_from(encoded.len())
                .map_err(|_| script_error("WASM hook input is too large."))?;
            alloc
                .call(&mut store, checked)
                .map_err(|_| script_error("WASM hook alloc failed."))?
        };
        if !encoded.is_empty() {
            if ptr < 0 {
                return Err(script_error("WASM hook alloc returned an invalid offset."));
            }
            memory
                .write(&mut store, ptr as usize, encoded.as_bytes())
                .map_err(|_| script_error("WASM hook input did not fit guest memory."))?;
        }
        let length = i32::try_from(encoded.len())
            .map_err(|_| script_error("WASM hook input is too large."))?;
        let packed = entry
            .call(&mut store, (ptr, length))
            .map_err(|_| script_error("WASM hook failed or exceeded its fuel/memory limits."))?
            as u64;
        let out_ptr = (packed >> 32) as u32 as usize;
        let out_len = (packed & 0xffff_ffff) as u32 as usize;
        if out_len == 0 {
            return Ok(serde_json::json!({ "action": "continue" }));
        }
        if out_len > WASM_RESULT_LIMIT {
            return Err(ApiError::new("quota", "WASM hook result exceeds 1 MiB."));
        }
        let reply = {
            let data = memory.data(&store);
            data.get(out_ptr..out_ptr.saturating_add(out_len))
                .ok_or_else(|| script_error("WASM hook returned an out-of-bounds result."))?
                .to_vec()
        };
        dealloc(&instance, &mut store, ptr, length as i32);
        dealloc(&instance, &mut store, out_ptr as i32, out_len as i32);
        serde_json::from_slice(&reply).map_err(|_| script_error("WASM hook returned invalid JSON."))
    }
}

fn phase_entry(
    instance: &Instance,
    store: &mut Store<StoreLimits>,
    phase: &str,
) -> Option<TypedFunc<(i32, i32), i64>> {
    let names: &[&str] = if phase == "request" {
        &["on_request", "onRequest"]
    } else {
        &["on_response", "onResponse"]
    };
    for name in names {
        if let Ok(entry) = instance.get_typed_func(&mut *store, *name) {
            return Some(entry);
        }
    }
    None
}

fn dealloc(instance: &Instance, store: &mut Store<StoreLimits>, ptr: i32, len: i32) {
    if let Ok(free) = instance.get_typed_func::<(i32, i32), ()>(&mut *store, "dealloc") {
        let _ = free.call(&mut *store, (ptr, len));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wat_guest(action: &str, export: &str) -> String {
        let escaped = action.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{escaped}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "{export}") (param i32 i32) (result i64) i64.const {length}))"#,
            length = action.len()
        )
    }

    fn runner(source: &str) -> WasmRunner {
        let bytes = wat::parse_str(source).expect("guest parses");
        WasmRunner::new(&bytes).expect("guest compiles")
    }

    #[test]
    fn missing_callbacks_continue() {
        let runner = runner(r#"(module (memory (export "memory") 1))"#);
        let output = runner
            .run(
                "request",
                &serde_json::json!({"request": {"url": "http://example.test/"}}),
            )
            .expect("hook");
        assert_eq!(output["action"], "continue");
    }

    #[test]
    fn guests_return_actions_and_accept_camel_case_exports() {
        let action = r#"{"action":"modify","request":{"body":"from-wasm"}}"#;
        let output = runner(&wat_guest(action, "onRequest"))
            .run("request", &serde_json::json!({"request": {}}))
            .expect("hook");
        assert_eq!(output["action"], "modify");
        assert_eq!(output["request"]["body"], "from-wasm");
        assert_eq!(
            runner(&wat_guest(r#"{"action":"drop"}"#, "onRequest"))
                .run("request", &serde_json::json!({}))
                .unwrap(),
            serde_json::json!({"action": "drop"})
        );
    }

    #[test]
    fn zero_length_means_continue() {
        let guest = r#"(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "on_request") (param i32 i32) (result i64) i64.const 0))"#;
        let output = runner(guest)
            .run("request", &serde_json::json!({"request": {}}))
            .unwrap();
        assert_eq!(output["action"], "continue");
    }

    #[test]
    fn fuel_exhaustion_is_a_script_error() {
        let guest = r#"(module
  (memory (export "memory") 1)
  (func (export "on_request") (param i32 i32) (result i64)
    (loop br 0)
    i64.const 0))"#;
        let error = runner(guest)
            .run("request", &serde_json::json!({"request": {}}))
            .unwrap_err();
        assert_eq!(error.code, "script");
    }

    #[test]
    fn imports_and_missing_alloc_are_rejected() {
        let guest = r#"(module
  (import "env" "read" (func))
  (memory (export "memory") 1))"#;
        assert_eq!(
            runner(guest)
                .run("request", &serde_json::json!({"request": {}}))
                .unwrap_err()
                .code,
            "script"
        );
        let no_alloc = r#"(module
  (memory (export "memory") 1)
  (func (export "on_request") (param i32 i32) (result i64) i64.const 0))"#;
        assert_eq!(
            runner(no_alloc)
                .run("request", &serde_json::json!({"request": {}}))
                .unwrap_err()
                .code,
            "script"
        );
    }

    #[test]
    fn module_limits_apply() {
        assert_eq!(
            WasmRunner::new(b"not wasm")
                .err()
                .expect("invalid module")
                .code,
            "validation"
        );
        let oversized = vec![0u8; WASM_SOURCE_LIMIT + 1];
        assert_eq!(
            WasmRunner::new(&oversized)
                .err()
                .expect("oversized module")
                .code,
            "validation"
        );
    }
}
