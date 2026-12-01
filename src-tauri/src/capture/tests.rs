use super::*;
#[test]
fn actual_http_capture_and_rule_effect() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Native capture fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let port_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = port_listener.local_addr().unwrap().port();
    drop(port_listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut request = [0; 8192];
        socket.read(&mut request).unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture")
            .unwrap();
    });
    let runtime = CaptureRuntime::default();
    let status = runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Fixture session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: None,
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    assert_eq!(status.state, "recording");
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(client,"GET http://{address}/fixture HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer local-fixture\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("fixture"));
    origin_thread.join().unwrap();
    runtime.rules(json!([{"id":"fixture-rule","match":"/mock","action":"mock","status":201,"body":"mocked","enabled":true}]),1).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "GET http://{address}/mock HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.contains("201"));
    assert!(response.ends_with("mocked"));
    std::thread::sleep(Duration::from_millis(300));
    runtime.stop().unwrap();
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    let records = db.query(&workspace.id, "flow", 200, 0).unwrap();
    assert_eq!(records.len(), 2);
    let captured = records
        .iter()
        .find(|row| row.payload["status"] == 200)
        .unwrap();
    assert_eq!(captured.payload["source"], "native_capture");
    assert!(captured.payload["requestHeaders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|header| header["key"]
            .as_str()
            .is_some_and(|key| key.eq_ignore_ascii_case("authorization"))
            && header["value"] == "Bearer local-fixture"));
    let body_id = captured.payload["responseBody"]["id"].as_str().unwrap();
    assert!(db.body_read(&workspace.id, body_id, 0, 100).unwrap().eof);
    drop(db);
    let reopened = Database::open(directory.path()).unwrap();
    assert_eq!(
        reopened.query(&workspace.id, "flow", 200, 0).unwrap().len(),
        2
    );
}

#[test]
fn actual_http3_reverse_capture() {
    struct Fixture(std::process::Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("HTTP3 fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let runtime_root = root.join(".runtime");
    let runtime: RuntimeConfig =
        serde_json::from_slice(&std::fs::read(runtime_root.join("capture-runtime.json")).unwrap())
            .unwrap();
    let free_port = || {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let origin_port = free_port();
    let capture_port = free_port();
    let mut origin = Command::new(&runtime.python)
        .arg(root.join("engine-sidecar/quic_fixture.py"))
        .arg("serve")
        .arg(origin_port.to_string())
        .arg(directory.path())
        .env("PYTHONPATH", &runtime.site_packages)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(origin.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&ready).unwrap()["ready"],
        true
    );
    let _origin = Fixture(origin);
    let runtime_capture = CaptureRuntime::default();
    runtime_capture
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "HTTP3 session".into(),
                port: capture_port,
                certificate_id: ca.id,
                upstream_ca_pem: Some(
                    std::fs::read_to_string(directory.path().join("origin.pem")).unwrap(),
                ),
                mode: "reverse".into(),
                target: Some(format!("http3://localhost:{origin_port}")),
                ssl_intercept: true,
                ssl_bypass: Vec::new(),
                engine: None,
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    let ca_path = directory.path().join("capture-ca.pem");
    std::fs::write(&ca_path, ca.pem).unwrap();
    let result = Command::new(&runtime.python)
        .arg(root.join("engine-sidecar/quic_fixture.py"))
        .arg("client")
        .arg(capture_port.to_string())
        .arg(&ca_path)
        .env("PYTHONPATH", &runtime.site_packages)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "HTTP3 client failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["body"],
        "cXVpYy1maXh0dXJl"
    );
    std::thread::sleep(Duration::from_millis(250));
    runtime_capture.stop().unwrap();
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1, "expected one captured HTTP3 flow");
    assert_eq!(rows[0].payload["protocol"], "HTTP/3");
}

#[test]
fn worker_exit_is_not_reported_as_recording() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Exit fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Exit session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: None,
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    {
        let mut guard = runtime.running.lock().unwrap();
        match guard.as_mut().unwrap().engine {
            Engine::Sidecar { ref mut child, .. } => child.kill().unwrap(),
            Engine::Rust { .. } => panic!("fixture expects the sidecar engine"),
        }
    }
    let mut status = runtime.status().unwrap();
    for _ in 0..50 {
        if status.state == "error" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
        status = runtime.status().unwrap();
    }
    assert_eq!(status.state, "error");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    let session = db.query(&workspace.id, "session", 1, 0).unwrap();
    assert_eq!(session[0].payload["state"], "error");
}

#[test]
fn gateway_preserves_path_and_method_filter() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Gateway fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let upstream = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut input = [0; 8192];
        let n = socket.read(&mut input).unwrap();
        let request = String::from_utf8_lossy(&input[..n]);
        assert!(request.starts_with("GET /path?x=1 HTTP/"), "{request}");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ngateway")
            .unwrap();
    });
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Gateway session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: None,
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    runtime.rules(json!([{"id":"skip-post","match":"/path","method":"POST","action":"mock","status":201,"body":"wrong","enabled":true},{"id":"gateway","match":"/path","method":"GET","action":"gateway","target":format!("http://127.0.0.1:{origin_port}"),"enabled":true}]),1).unwrap();
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(client,"GET http://example.invalid/path?x=1 HTTP/1.1\r\nHost: example.invalid\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("gateway"), "{response}");
    upstream.join().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    runtime.stop().unwrap();
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].payload["status"], 200);
    assert_eq!(rows[0].payload["trace"], json!(["gateway"]));
}

#[test]
fn response_breakpoint_edits_real_reply() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Response breakpoint fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let upstream = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut input = [0; 8192];
        socket.read(&mut input).unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nbefore")
            .unwrap();
    });
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Breakpoint session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: None,
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    runtime.rules(json!([{"id":"response-break","match":"/break","method":"GET","action":"response-breakpoint","enabled":true}]),1).unwrap();
    let client = std::thread::spawn(move || {
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            socket,
            "GET http://{address}/break HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    });
    let mut paused = None;
    for _ in 0..100 {
        paused = db
            .query(&workspace.id, "flow", 10, 0)
            .unwrap()
            .into_iter()
            .find(|row| row.payload["type"] == "paused" && row.payload["phase"] == "response");
        if paused.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let paused = paused.expect("response breakpoint did not pause");
    assert_eq!(paused.payload["status"], 200);
    runtime.control(json!({"command":"decision","flowId":paused.id,"decision":"resume","status":202,"body":"after"})).unwrap();
    let response = client.join().unwrap();
    assert!(response.contains("202"), "{response}");
    assert!(response.ends_with("after"), "{response}");
    upstream.join().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    runtime.stop().unwrap();
    let saved = db.get(&workspace.id, &paused.id).unwrap();
    assert_eq!(saved.payload["type"], "flow");
    assert_eq!(saved.payload["status"], 202);
}

#[test]
fn mirror_copies_request_without_credential_headers() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Mirror fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let primary = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let primary_port = primary.local_addr().unwrap().port();
    let first = std::thread::spawn(move || {
        let (mut socket, _) = primary.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut input = [0; 8192];
        let n = socket.read(&mut input).unwrap();
        assert!(String::from_utf8_lossy(&input[..n]).starts_with("POST /copy?x=1 HTTP/"));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nprimary")
            .unwrap();
    });
    let mirror = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mirror_port = mirror.local_addr().unwrap().port();
    mirror.set_nonblocking(true).unwrap();
    let second = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let (mut socket, _) = loop {
            match mirror.accept() {
                Ok(value) => break value,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(8) =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("mirror origin not contacted: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut input = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            let n = socket.read(&mut buffer).unwrap();
            if n == 0 {
                break;
            }
            input.extend_from_slice(&buffer[..n]);
            if input.windows(4).any(|v| v == b"\r\n\r\n") && input.ends_with(b"data") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&input);
        assert!(text.starts_with("POST /copy?x=1 HTTP/"), "{text}");
        let lower = text.to_ascii_lowercase();
        assert!(
            !lower.contains("authorization:")
                && !lower.contains("x-auth-token:")
                && !lower.contains("cookie:")
        );
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Mirror session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: None,
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    runtime.rules(json!([{"id":"mirror-rule","match":"/copy","method":"POST","action":"mirror","target":format!("http://127.0.0.1:{mirror_port}"),"enabled":true}]),1).unwrap();
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(client,"POST http://127.0.0.1:{primary_port}/copy?x=1 HTTP/1.1\r\nHost: 127.0.0.1:{primary_port}\r\nAuthorization: Bearer local-secret\r\nX-Auth-Token: another-secret\r\nCookie: session=secret\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("primary"), "{response}");
    first.join().unwrap();
    second.join().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    runtime.stop().unwrap();
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].payload["trace"]
        .as_array()
        .unwrap()
        .contains(&json!("mirror-rule:mirror-ok")));
}

#[test]
fn applied_rules_reload_before_capture_listener_starts() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Durable rules fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let rule_id = uuid::Uuid::new_v4().to_string();
    let document_id = uuid::Uuid::new_v4().to_string();
    let rules = json!([{"id":rule_id,"enabled":true,"match":"/mock","method":"GET","action":"mock","status":201,"body":"durable"}]);
    let saved = db
        .save(SaveEntity {
            workspace_id: workspace.id.clone(),
            id: document_id.clone(),
            kind: "rule_set".into(),
            name: "Durable rules".into(),
            expected_revision: 0,
            payload: json!({"documentType":"capture_rules","rules":rules}),
        })
        .unwrap();
    db.set_active_rules(&workspace.id, &document_id, saved.revision)
        .unwrap();
    let runtime = CaptureRuntime::default();
    for index in 0..2 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        runtime
            .start(
                &db,
                CaptureInput {
                    workspace_id: workspace.id.clone(),
                    name: format!("Capture {index}"),
                    port,
                    certificate_id: ca.id.clone(),
                    upstream_ca_pem: None,
                    mode: "regular".into(),
                    target: None,
                    ssl_intercept: false,
                    ssl_bypass: Vec::new(),
                    engine: None,
                },
                Arc::new(|_, _, _, _| {}),
            )
            .unwrap();
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(client,"GET http://example.invalid/mock HTTP/1.1\r\nHost: example.invalid\r\nConnection: close\r\n\r\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(
            response.contains("201") && response.ends_with("durable"),
            "{response}"
        );
        runtime.stop().unwrap();
    }
    let changed = db
        .save(SaveEntity {
            workspace_id: workspace.id.clone(),
            id: document_id,
            kind: "rule_set".into(),
            name: "Changed rules".into(),
            expected_revision: saved.revision,
            payload: json!({"rules":rules}),
        })
        .unwrap();
    assert_eq!(changed.revision, 2);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let result = runtime.start(
        &db,
        CaptureInput {
            workspace_id: workspace.id,
            name: "Stale rules".into(),
            port,
            certificate_id: ca.id,
            upstream_ca_pem: None,
            mode: "regular".into(),
            target: None,
            ssl_intercept: false,
            ssl_bypass: Vec::new(),
            engine: None,
        },
        Arc::new(|_, _, _, _| {}),
    );
    assert!(result.is_err());
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

#[test]
fn rust_engine_captures_http_end_to_end() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust engine fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut request = [0u8; 8192];
        socket.read(&mut request).unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nrust")
            .unwrap();
    });
    let runtime = CaptureRuntime::default();
    let status = runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Rust session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    assert_eq!(status.state, "recording");
    assert_eq!(status.port, Some(port));
    assert!(
        status.message.contains("Rust core v0"),
        "{}",
        status.message
    );
    runtime
        .rules(
            json!([{"id":"11111111-1111-4111-8111-111111111111","match":"/mock","action":"mock","status":201,"body":"mocked","enabled":true}]),
            1,
        )
        .expect("rules apply while the Rust core runs");
    assert!(runtime
        .status()
        .unwrap()
        .message
        .contains("1 rule(s) run in pipeline order"));
    assert_eq!(
        runtime
            .rules(
                json!([{"id":"22222222-2222-4222-8222-222222222222","match":"/","action":"breakpoint","enabled":true}]),
                2,
            )
            .unwrap_err()
            .code,
        "unsupported"
    );
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "GET http://{address}/rust HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("rust"), "{response}");
    let mut mocked = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    mocked
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        mocked,
        "GET http://{address}/mock HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut mocked_response = String::new();
    mocked.read_to_string(&mut mocked_response).unwrap();
    assert!(mocked_response.contains("201"), "{mocked_response}");
    assert!(mocked_response.ends_with("mocked"), "{mocked_response}");
    origin_thread.join().unwrap();
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
        if rows.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rows.len(), 2, "expected two Rust-core flows");
    let forwarded = rows
        .iter()
        .find(|row| row.payload["status"] == 200)
        .unwrap();
    assert_eq!(forwarded.payload["method"], "GET");
    assert_eq!(forwarded.payload["url"], format!("http://{address}/rust"));
    let mocked_flow = rows
        .iter()
        .find(|row| row.payload["status"] == 201)
        .unwrap();
    assert_eq!(mocked_flow.payload["url"], format!("http://{address}/mock"));
    assert_eq!(
        mocked_flow.payload["trace"][0],
        "11111111-1111-4111-8111-111111111111"
    );
    let session = db.query(&workspace.id, "session", 1, 0).unwrap();
    assert_eq!(session[0].payload["state"], "recording");
    assert_eq!(session[0].payload["engine"], "rust");
    runtime.stop().unwrap();
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    let session = db.query(&workspace.id, "session", 1, 0).unwrap();
    assert_eq!(session[0].payload["state"], "stopped");
    assert_eq!(runtime.status().unwrap().state, "stopped");
    let rules = runtime.rules(json!([]), 1);
    assert_eq!(
        rules
            .err()
            .expect("rules must be rejected when stopped")
            .code,
        "not_found"
    );
}

#[test]
fn rust_engine_applies_script_rules_end_to_end() {
    use sha2::{Digest, Sha256};

    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust script fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut seen = String::new();
        let mut buffer = [0u8; 4096];
        while !seen.contains("scripted") {
            match socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => seen.push_str(&String::from_utf8_lossy(&buffer[..count])),
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\norigin")
            .unwrap();
        seen
    });
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Rust script session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    let script = "99999999-9999-4999-8999-999999999999";
    runtime
        .rules(
            json!([{
                "id": script,
                "enabled": true,
                "match": "/script",
                "action": "script",
                "key": "request",
                "body": "function onRequest(request) { return {action:'modify', request:{headers: request.headers.concat([{key:'x-script', value:'yes'}]), body:'scripted'}}; }"
            }]),
            1,
        )
        .expect("script rules apply while the Rust core runs");
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "POST http://{address}/script HTTP/1.1\r\nHost: {address}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("origin"), "{response}");
    let seen = origin_thread.join().unwrap();
    assert!(
        seen.to_ascii_lowercase().contains("x-script: yes"),
        "{seen}"
    );
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
        if !rows.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rows.len(), 1, "expected one scripted flow");
    let flow = &rows[0].payload;
    assert_eq!(flow["method"], "POST");
    assert_eq!(flow["trace"][0], script);
    assert_eq!(
        flow["requestBody"]["sha256"],
        format!("{:x}", Sha256::digest(b"scripted"))
    );
    runtime.stop().unwrap();
}

#[test]
fn rust_engine_rejects_breakpoint_rules_before_start() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust breakpoint fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let document = uuid::Uuid::new_v4().to_string();
    let rules = json!([{
        "id": uuid::Uuid::new_v4().to_string(),
        "enabled": true,
        "match": "/",
        "action": "breakpoint"
    }]);
    let saved = db
        .save(SaveEntity {
            workspace_id: workspace.id.clone(),
            id: document.clone(),
            kind: "rule_set".into(),
            name: "Breakpoint rules".into(),
            expected_revision: 0,
            payload: json!({"documentType":"capture_rules","rules":rules}),
        })
        .unwrap();
    db.set_active_rules(&workspace.id, &document, saved.revision)
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let runtime = CaptureRuntime::default();
    let error = runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Breakpoint session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .err()
        .expect("breakpoint rules must be rejected by the Rust core");
    assert_eq!(error.code, "unsupported");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    assert!(db
        .query(&workspace.id, "session", 10, 0)
        .unwrap()
        .is_empty());
}

#[test]
fn rust_engine_runs_wasm_script_rules_end_to_end() {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust wasm fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut seen = String::new();
        let mut buffer = [0u8; 4096];
        while !seen.contains("wasm body") {
            match socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => seen.push_str(&String::from_utf8_lossy(&buffer[..count])),
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\norigin")
            .unwrap();
        seen
    });
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Rust wasm session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    let script = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    assert_eq!(
        runtime
            .rules(
                json!([{"id": script, "enabled": true, "match": "/wasm", "action": "script",
                        "adapter": "lua", "key": "request", "body": "x"}]),
                1,
            )
            .unwrap_err()
            .code,
        "validation"
    );
    let action = r#"{"action":"modify","request":{"body":"wasm body"}}"#;
    let guest = format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "on_request") (param i32 i32) (result i64) i64.const {}))"#,
        action.replace('"', "\\\""),
        action.len()
    );
    let module =
        base64::engine::general_purpose::STANDARD.encode(wat::parse_str(&guest).expect("wat"));
    runtime
        .rules(
            json!([{"id": script, "enabled": true, "match": "/wasm", "action": "script",
                    "adapter": "wasm", "key": "request", "body": module}]),
            2,
        )
        .expect("wasm script rules apply");
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "POST http://{address}/wasm HTTP/1.1\r\nHost: {address}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("origin"), "{response}");
    let seen = origin_thread.join().unwrap();
    assert!(seen.contains("wasm body"), "{seen}");
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
        if !rows.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rows.len(), 1, "expected one wasm flow");
    let flow = &rows[0].payload;
    assert_eq!(flow["trace"][0], script);
    assert_eq!(
        flow["requestBody"]["sha256"],
        format!("{:x}", Sha256::digest(b"wasm body"))
    );
    runtime.stop().unwrap();
}

#[test]
fn rust_engine_runs_python_script_rules_end_to_end() {
    use sha2::{Digest, Sha256};

    if !crate::scripts::python_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust python fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut seen = String::new();
        let mut buffer = [0u8; 4096];
        while !(seen.contains("python body") && seen.contains("x-python")) {
            match socket.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => seen.push_str(&String::from_utf8_lossy(&buffer[..count])),
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\norigin")
            .unwrap();
        seen
    });
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Rust python session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    let script = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    runtime
        .rules(
            json!([{
                "id": script, "enabled": true, "match": "/python", "action": "script",
                "adapter": "python", "key": "request",
                "body": "def on_request(request):\n    headers = list(request['headers'])\n    headers.append({'key': 'x-python', 'value': 'yes'})\n    return {'action': 'modify', 'request': {'headers': headers, 'body': 'python body'}}\n"
            }]),
            1,
        )
        .expect("python script rules apply");
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "POST http://{address}/python HTTP/1.1\r\nHost: {address}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("origin"), "{response}");
    let seen = origin_thread.join().unwrap();
    assert!(seen.contains("x-python: yes"), "{seen}");
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
        if !rows.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rows.len(), 1, "expected one python flow");
    let flow = &rows[0].payload;
    assert_eq!(flow["trace"][0], script);
    assert_eq!(
        flow["requestBody"]["sha256"],
        format!("{:x}", Sha256::digest(b"python body"))
    );
    runtime.stop().unwrap();
}

#[test]
fn rust_engine_port_conflict_leaves_no_partial_state() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust conflict fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let runtime = CaptureRuntime::default();
    let error = runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Conflict session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: false,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .err()
        .expect("occupied port must fail");
    assert_eq!(error.code, "conflict");
    assert!(db
        .query(&workspace.id, "session", 10, 0)
        .unwrap()
        .is_empty());
    assert_eq!(runtime.status().unwrap().state, "stopped");
    drop(held);
}

#[test]
fn rust_engine_rejects_unknown_engines_and_reverse_mode() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust validation fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let runtime = CaptureRuntime::default();
    let input = |engine: &str, mode: &str, intercept: bool| CaptureInput {
        workspace_id: workspace.id.clone(),
        name: "Validation session".into(),
        port,
        certificate_id: ca.id.clone(),
        upstream_ca_pem: None,
        mode: mode.into(),
        target: None,
        ssl_intercept: intercept,
        ssl_bypass: Vec::new(),
        engine: Some(engine.into()),
    };
    let unknown = runtime
        .start(
            &db,
            input("mitmproxy", "regular", false),
            Arc::new(|_, _, _, _| {}),
        )
        .err()
        .expect("unknown engine must fail");
    assert_eq!(unknown.code, "validation");
    let reverse = runtime
        .start(
            &db,
            input("rust", "reverse", false),
            Arc::new(|_, _, _, _| {}),
        )
        .err()
        .expect("reverse mode must fail");
    assert_eq!(reverse.code, "unsupported");
    assert!(db
        .query(&workspace.id, "session", 10, 0)
        .unwrap()
        .is_empty());
    assert_eq!(runtime.status().unwrap().state, "stopped");
}

#[test]
fn rust_engine_rejects_oversized_ssl_bypass() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust bypass fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let runtime = CaptureRuntime::default();
    let error = runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Bypass session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: true,
                ssl_bypass: (0..65)
                    .map(|index| format!("host{index}.example"))
                    .collect(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .err()
        .expect("oversized bypass list must fail");
    assert_eq!(error.code, "validation");
    assert!(db
        .query(&workspace.id, "session", 10, 0)
        .unwrap()
        .is_empty());
    assert_eq!(runtime.status().unwrap().state, "stopped");
}

/// Loopback HTTPS origin. A self-signed CA issues a `127.0.0.1` leaf; the engine
/// dials the origin before it decides to intercept and drops that socket, so the
/// origin keeps accepting until one handshake succeeds.
struct TlsOrigin {
    address: std::net::SocketAddr,
    /// Origin CA: trusted by the client in bypass mode and passed to the engine as
    /// `upstream_ca` when the proxy dials the origin itself.
    ca_pem: String,
    ca_der: Vec<u8>,
    thread: std::thread::JoinHandle<()>,
}

fn start_tls_origin(body: &str) -> TlsOrigin {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let mut name = rcgen::DistinguishedName::new();
    name.push(
        rcgen::DnType::CommonName,
        "Traffic Studio Capture Origin CA",
    );
    ca_params.distinguished_name = name;
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let mut leaf_params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let chain = vec![
        rustls::pki_types::CertificateDer::from(leaf.der().as_ref().to_vec()),
        rustls::pki_types::CertificateDer::from(ca_cert.der().as_ref().to_vec()),
    ];
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        leaf_key.serialize_der(),
    ));
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let config = std::sync::Arc::new(config);
    let ca_pem = ca_cert.pem();
    let ca_der = ca_cert.der().as_ref().to_vec();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let body = body.to_string();
    let thread = std::thread::spawn(move || {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let Ok(Ok((socket, _))) =
                    tokio::time::timeout_at(deadline, listener.accept()).await
                else {
                    return;
                };
                // The pre-decision dial by the proxy never sends a ClientHello.
                let Ok(mut stream) = tokio_rustls::TlsAcceptor::from(config.clone())
                    .accept(socket)
                    .await
                else {
                    continue;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                    if request.len() > 64 * 1024 {
                        return;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                return;
            }
        });
    });
    TlsOrigin {
        address,
        ca_pem,
        ca_der,
        thread,
    }
}

fn connect_reply(socket: &mut std::net::TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while socket.read(&mut byte).unwrap_or(0) > 0 {
        head.push(byte[0]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") || head.len() > 8192 {
            break;
        }
    }
    String::from_utf8_lossy(&head).to_string()
}

fn tls_client(
    socket: std::net::TcpStream,
    roots: &[Vec<u8>],
) -> rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream> {
    let mut store = rustls::RootCertStore::empty();
    for der in roots {
        store
            .add(rustls::pki_types::CertificateDer::from(der.clone()))
            .unwrap();
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(store)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap();
    let connection = rustls::ClientConnection::new(std::sync::Arc::new(config), name).unwrap();
    rustls::StreamOwned::new(connection, socket)
}

fn read_until_contains(
    stream: &mut impl Read,
    needle: &str,
    limit: usize,
) -> std::io::Result<String> {
    let mut text = String::new();
    let mut buffer = [0u8; 1024];
    while !text.contains(needle) && text.len() < limit {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        text.push_str(&String::from_utf8_lossy(&buffer[..read]));
    }
    Ok(text)
}

#[test]
fn rust_engine_intercepts_https_end_to_end() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust TLS fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let ca_der: Vec<u8> = db
        .lock()
        .unwrap()
        .query_row(
            "SELECT der FROM device_certificates WHERE id=?1",
            [&ca.id],
            |row| row.get(0),
        )
        .unwrap();
    let origin = start_tls_origin("secure-body");
    let origin_port = origin.address.port();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let runtime = CaptureRuntime::default();
    let status = runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Intercept session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: Some(origin.ca_pem.clone()),
                mode: "regular".into(),
                target: None,
                ssl_intercept: true,
                ssl_bypass: Vec::new(),
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    assert_eq!(status.state, "recording");
    assert!(
        status.message.contains("HTTPS interception"),
        "{}",
        status.message
    );
    let mut raw = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        raw,
        "CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\n\r\n"
    )
    .unwrap();
    let reply = connect_reply(&mut raw);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let mut tls = tls_client(raw, &[ca_der]);
    write!(
        tls,
        "GET /secure?q=1 HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let response = read_until_contains(&mut tls, "secure-body", 8192).unwrap();
    origin.thread.join().unwrap();
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
        if !rows.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        response.contains("secure-body"),
        "{response} flows={:?}",
        rows.iter().map(|row| &row.payload).collect::<Vec<_>>()
    );
    assert_eq!(rows.len(), 1, "expected one decrypted flow");
    assert_eq!(
        rows[0].payload["url"],
        format!("https://127.0.0.1:{origin_port}/secure?q=1")
    );
    assert_eq!(rows[0].payload["method"], "GET");
    assert_eq!(rows[0].payload["status"], 200);
    assert_eq!(rows[0].payload["responseBody"]["size"], 11);
    let session = db.query(&workspace.id, "session", 1, 0).unwrap();
    assert_eq!(session[0].payload["sslIntercept"], true);
    runtime.stop().unwrap();
}

#[test]
fn rust_engine_bypass_keeps_connect_tunnels_opaque() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust bypass fixture").unwrap();
    let ca = db.certificate_create().unwrap();
    let origin = start_tls_origin("bypass-body");
    let origin_port = origin.address.port();
    let origin_der = origin.ca_der.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let runtime = CaptureRuntime::default();
    runtime
        .start(
            &db,
            CaptureInput {
                workspace_id: workspace.id.clone(),
                name: "Bypass session".into(),
                port,
                certificate_id: ca.id,
                upstream_ca_pem: None,
                mode: "regular".into(),
                target: None,
                ssl_intercept: true,
                ssl_bypass: vec!["127.0.0.1".into()],
                engine: Some("rust".into()),
            },
            Arc::new(|_, _, _, _| {}),
        )
        .unwrap();
    let mut raw = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        raw,
        "CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\n\r\n"
    )
    .unwrap();
    let reply = connect_reply(&mut raw);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    // The bypassed tunnel is opaque: the client sees the origin certificate.
    let mut tls = tls_client(raw, &[origin_der]);
    write!(
        tls,
        "GET /bypass HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let response = read_until_contains(&mut tls, "bypass-body", 8192).unwrap();
    assert!(response.contains("bypass-body"), "{response}");
    origin.thread.join().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        db.query(&workspace.id, "flow", 10, 0).unwrap().is_empty(),
        "bypassed tunnels must not record flows"
    );
    runtime.stop().unwrap();
}
