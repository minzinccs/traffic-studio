//! Persistent Python capture-hook worker.
//!
//! The worker is spawned lazily on the first hook call and reused afterwards:
//! one JSON object per stdin line, one reply per stdout line, 1 s per call,
//! 64 KiB source, 256 KiB input and 1 MiB reply. A timeout, crash or protocol
//! error kills the worker so the next call starts from a clean process.
//!
//! Python has no sandbox here: the source runs with the application's own
//! privileges. Rules that execute untrusted code should use the WASM adapter;
//! the UI/docs must say so instead of implying Python is isolated.

use crate::domain::{ApiError, ApiResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError},
        Mutex,
    },
    time::{Duration, Instant},
};

pub const PYTHON_SOURCE_LIMIT: usize = 64 * 1024;
pub const PYTHON_INPUT_LIMIT: usize = 256 * 1024;
pub const PYTHON_RESULT_LIMIT: usize = 1024 * 1024;
const WORKER_LINE_LIMIT: usize = 2 * 1024 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeConfig {
    python: String,
}

/// Whether a Python interpreter can be found for hook rules.
pub fn available() -> bool {
    interpreter().is_some()
}

fn interpreter() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("TRAFFIC_STUDIO_PYTHON") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Some(path);
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .to_path_buf();
    let data = std::fs::read(root.join(".runtime").join("capture-runtime.json")).ok()?;
    let config: RuntimeConfig = serde_json::from_slice(&data).ok()?;
    let path = PathBuf::from(config.python);
    path.is_file().then_some(path)
}

/// A lazily started worker bound to one script source.
pub struct PythonRunner {
    source: String,
    worker: Mutex<Option<Worker>>,
}

impl PythonRunner {
    pub fn new(source: &str) -> ApiResult<Self> {
        if source.trim().is_empty() || source.len() > PYTHON_SOURCE_LIMIT {
            return Err(ApiError::new(
                "validation",
                "Python hook rules need 1 byte to 64 KiB of Python in body.",
            ));
        }
        Ok(Self {
            source: source.to_string(),
            worker: Mutex::new(None),
        })
    }

    /// Evaluate one phase for one exchange. The worker is started on demand.
    pub fn run(&self, phase: &str, input: &Value) -> ApiResult<Value> {
        let encoded = serde_json::to_string(input)?;
        if encoded.len() > PYTHON_INPUT_LIMIT {
            return Err(ApiError::new("validation", "Hook limit: 256 KiB input."));
        }
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| ApiError::new("script", "Python hook worker unavailable."))?;
        if guard.is_none() {
            *guard = Some(Worker::spawn()?);
        }
        let worker = guard.as_mut().expect("worker");
        let result = worker.call(phase, &self.source, input);
        if result.is_err() {
            // Any failure leaves the pipe in an unknown state; reset the process.
            if let Some(mut worker) = guard.take() {
                worker.stop();
            }
        }
        result
    }
}

impl Drop for PythonRunner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(mut worker) = guard.take() {
                worker.stop();
            }
        }
    }
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next: u64,
}

impl Worker {
    fn spawn() -> ApiResult<Self> {
        let python = interpreter().ok_or_else(|| {
            ApiError::new(
                "script",
                "Python hook rules need a local Python runtime. Install the bundled runtime or set TRAFFIC_STUDIO_PYTHON.",
            )
        })?;
        let mut command = Command::new(python);
        command
            .args(["-u", "-B", "-c", include_str!("hook_worker.py")])
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: hooks must never flash a console window.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|_| ApiError::new("script", "Could not start the Python hook worker."))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ApiError::new("script", "Python hook worker has no input pipe."))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ApiError::new("script", "Python hook worker has no output pipe."))?;
        let (sender, lines) = mpsc::channel();
        std::thread::Builder::new()
            .name("traffic-studio-python-hook".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) if line.len() <= WORKER_LINE_LIMIT => {
                            if sender.send(line.clone()).is_err() {
                                break;
                            }
                        }
                        Ok(_) => break,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|_| ApiError::new("script", "Could not start the Python hook reader."))?;
        let mut worker = Self {
            child,
            stdin,
            lines,
            next: 0,
        };
        match worker.lines.recv_timeout(START_TIMEOUT) {
            Ok(line) if line.contains("\"ready\"") => Ok(worker),
            _ => {
                worker.stop();
                Err(ApiError::new("script", "Python hook worker did not start."))
            }
        }
    }

    fn call(&mut self, phase: &str, source: &str, input: &Value) -> ApiResult<Value> {
        self.next = self.next.wrapping_add(1);
        let id = self.next;
        let request = serde_json::json!({
            "id": id,
            "phase": phase,
            "source": source,
            "input": input,
        });
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|_| ApiError::new("script", "Python hook worker stopped."))?;
        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ApiError::new(
                    "timeout",
                    "Python hook exceeded its one-second deadline.",
                ));
            }
            match self.lines.recv_timeout(remaining) {
                Ok(line) => {
                    let Ok(reply) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if reply.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                        let encoded = serde_json::to_string(&reply["result"])?;
                        if encoded.len() > PYTHON_RESULT_LIMIT {
                            return Err(ApiError::new(
                                "quota",
                                "Python hook result exceeds 1 MiB.",
                            ));
                        }
                        return Ok(reply["result"].clone());
                    }
                    return Err(ApiError::new(
                        "script",
                        "Python hook failed or returned an invalid action.",
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(ApiError::new(
                        "timeout",
                        "Python hook exceeded its one-second deadline.",
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ApiError::new("script", "Python hook worker exited."))
                }
            }
        }
    }

    /// Ask the worker to exit, then terminate it if it does not comply.
    fn stop(&mut self) {
        let _ = self.stdin.write_all(b"{\"shutdown\":true}\n");
        let _ = self.stdin.flush();
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(body: &str) -> Value {
        serde_json::json!({
            "request": {
                "method": "GET",
                "url": "http://example.test/",
                "headers": [],
                "body": body,
                "binaryBody": false
            }
        })
    }

    #[test]
    fn source_limits_apply() {
        assert_eq!(
            PythonRunner::new("   ").err().expect("blank source").code,
            "validation"
        );
        assert_eq!(
            PythonRunner::new(&"x".repeat(PYTHON_SOURCE_LIMIT + 1))
                .err()
                .expect("oversized source")
                .code,
            "validation"
        );
    }

    #[test]
    fn missing_runtime_is_reported_honestly() {
        if available() {
            return;
        }
        let error =
            PythonRunner::new("def on_request(request):\n    return {'action': 'continue'}\n")
                .unwrap()
                .run("request", &input(""))
                .unwrap_err();
        assert_eq!(error.code, "script");
    }

    #[test]
    fn worker_is_persistent_and_returns_actions() {
        if !available() {
            return;
        }
        let runner = PythonRunner::new(
            "counter = globals().get('counter', 0) + 1\n\
             def on_request(request):\n\
             \x20   return {'action': 'modify', 'request': {'body': str(counter)}}\n",
        )
        .unwrap();
        assert_eq!(
            runner.run("request", &input("")).unwrap()["request"]["body"],
            "1"
        );
        assert_eq!(
            runner.run("request", &input("")).unwrap()["request"]["body"],
            "2"
        );
    }

    #[test]
    fn respond_drop_and_errors_use_the_hook_abi() {
        if !available() {
            return;
        }
        let respond = PythonRunner::new(
            "def on_response(request, response):\n\
             \x20   return {'action': 'respond', 'status': 204, 'body': 'python'}\n",
        )
        .unwrap();
        let value = respond.run("response", &input("")).unwrap();
        assert_eq!(value["action"], "respond");
        assert_eq!(value["status"], 204);
        let drop =
            PythonRunner::new("def on_request(request):\n    return {'action': 'drop'}\n").unwrap();
        assert_eq!(drop.run("request", &input("")).unwrap()["action"], "drop");
        let failing =
            PythonRunner::new("def on_request(request):\n    raise RuntimeError('boom')\n")
                .unwrap();
        assert_eq!(
            failing.run("request", &input("")).unwrap_err().code,
            "script"
        );
    }

    #[test]
    fn infinite_loops_time_out_and_kill_the_worker() {
        if !available() {
            return;
        }
        let runner =
            PythonRunner::new("def on_request(request):\n    while True:\n        pass\n").unwrap();
        let started = Instant::now();
        assert_eq!(
            runner.run("request", &input("")).unwrap_err().code,
            "timeout"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let recovered =
            PythonRunner::new("def on_request(request):\n    return {'action': 'continue'}\n")
                .unwrap();
        assert_eq!(
            recovered.run("request", &input("")).unwrap()["action"],
            "continue"
        );
    }
}
