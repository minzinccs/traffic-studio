use super::*;
use crate::storage::Database;
use std::io::{Read, Write};

fn spool_root(directory: &Path, session: &str) -> PathBuf {
    let root = directory.join("capture-spool").join(session);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn session_entity(db: &Database, workspace: &str, name: &str) -> String {
    let session = uuid::Uuid::new_v4().to_string();
    db.save(crate::domain::SaveEntity {
        workspace_id: workspace.into(),
        id: session.clone(),
        kind: "session".into(),
        name: name.into(),
        expected_revision: 0,
        payload: json!({"source":"native_capture","state":"recording"}),
    })
    .unwrap();
    session
}

/// Ingestion loop in the same shape the capture runtime uses.
fn ingest(
    db: Database,
    workspace: String,
    session: String,
    spool: PathBuf,
    inbox: std::sync::mpsc::Receiver<Value>,
) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        let mut stored = 0;
        for mut event in inbox {
            db.capture_event(&workspace, &session, &spool, &mut event)
                .unwrap();
            stored += 1;
        }
        stored
    })
}

fn read_head_text(stream: &mut std::net::TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = stream.read(&mut byte).unwrap();
        if read == 0 {
            break;
        }
        head.push(byte[0]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&head).to_string()
}

#[test]
fn forwards_absolute_form_http_and_records_spooled_flow() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Rust core fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "Rust core session");
    let spool = spool_root(directory.path(), &session);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = socket.read(&mut buffer).unwrap();
            request.extend_from_slice(&buffer[..read]);
            if read == 0 || request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&request);
        assert!(
            text.starts_with("GET /fixture?x=1 HTTP/1.1"),
            "unexpected origin request: {text}"
        );
        assert!(text.to_ascii_lowercase().contains("x-fixture: rust"));
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture",
            )
            .unwrap();
    });
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
    })
    .unwrap();
    let port = engine.port();
    let worker = ingest(
        db.clone(),
        workspace.id.clone(),
        session.clone(),
        spool.clone(),
        inbox,
    );
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(client,"GET http://{address}/fixture?x=1 HTTP/1.1\r\nHost: {address}\r\nX-Fixture: rust\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("fixture"), "{response}");
    origin_thread.join().unwrap();
    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 1);
    assert!(!engine.healthy());
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    let payload = &rows[0].payload;
    assert_eq!(payload["source"], "native_capture");
    assert_eq!(payload["method"], "GET");
    assert_eq!(payload["url"], format!("http://{address}/fixture?x=1"));
    assert_eq!(payload["status"], 200);
    assert_eq!(payload["protocol"], "HTTP/1.1");
    assert!(payload["durationMs"]
        .as_i64()
        .is_some_and(|value| value >= 0));
    assert_eq!(payload["error"], Value::Null);
    assert!(payload.get("requestBody").is_none());
    assert!(payload["requestHeaders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|header| header["key"] == "x-fixture" && header["value"] == "rust"));
    assert!(payload["responseHeaders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|header| header["key"] == "content-type" && header["value"] == "text/plain"));
    let digest = format!("{:x}", Sha256::digest(b"fixture"));
    assert_eq!(payload["responseBody"]["sha256"], digest);
    assert_eq!(payload["responseBody"]["size"], 7);
    assert_eq!(std::fs::read(spool.join(&digest)).unwrap(), b"fixture");
    assert_eq!(payload["clientAddress"][0], "127.0.0.1");
    assert_eq!(payload["serverAddress"][1], address.port());
    assert_eq!(payload["trace"], json!([]));
    assert_eq!(payload["droppedEvents"], 0);
}

#[test]
fn request_bodies_are_forwarded_and_spooled() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Body fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "Body session");
    let spool = spool_root(directory.path(), &session);
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut socket, _) = origin.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let head = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| position + 4)
            .unwrap_or(request.len());
        let text = String::from_utf8_lossy(&request[..head]).to_ascii_lowercase();
        assert!(text.starts_with("post /submit http/1.1"), "{text}");
        assert!(text.contains("content-length: 7"), "{text}");
        socket
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
    })
    .unwrap();
    let port = engine.port();
    let worker = ingest(
        db.clone(),
        workspace.id.clone(),
        session.clone(),
        spool.clone(),
        inbox,
    );
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(client,"POST http://{address}/submit HTTP/1.1\r\nHost: {address}\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    origin_thread.join().unwrap();
    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 1);
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    let payload = &rows[0].payload;
    assert_eq!(payload["method"], "POST");
    assert_eq!(payload["status"], 201);
    let digest = format!("{:x}", Sha256::digest(b"payload"));
    assert_eq!(payload["requestBody"]["sha256"], digest);
    assert_eq!(payload["requestBody"]["size"], 7);
    assert_eq!(std::fs::read(spool.join(&digest)).unwrap(), b"payload");
    assert!(payload.get("responseBody").is_none());
}

#[test]
fn connect_tunnel_round_trips_without_recording_a_flow() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Tunnel fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "Tunnel session");
    let spool = spool_root(directory.path(), &session);
    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_address = echo.local_addr().unwrap();
    let echo_thread = std::thread::spawn(move || {
        let (mut socket, _) = echo.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut buffer = [0u8; 64];
        let read = socket.read(&mut buffer).unwrap();
        socket.write_all(&buffer[..read]).unwrap();
    });
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
    })
    .unwrap();
    let port = engine.port();
    let worker = ingest(db.clone(), workspace.id.clone(), session, spool, inbox);
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        client,
        "CONNECT {echo_address} HTTP/1.1\r\nHost: {echo_address}\r\n\r\n"
    )
    .unwrap();
    let head = read_head_text(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    client.write_all(b"echo-through-tunnel").unwrap();
    let mut echoed = vec![0u8; b"echo-through-tunnel".len()];
    client.read_exact(&mut echoed).unwrap();
    assert_eq!(echoed.as_slice(), b"echo-through-tunnel");
    drop(client);
    echo_thread.join().unwrap();
    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 0);
    assert_eq!(db.query(&workspace.id, "flow", 10, 0).unwrap().len(), 0);
}

#[test]
fn unsupported_forms_get_explicit_errors_instead_of_hanging() {
    let directory = tempfile::tempdir().unwrap();
    let spool = spool_root(directory.path(), "session");
    let (events, _inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool,
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
    })
    .unwrap();
    let port = engine.port();
    let mut origin_form = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    origin_form
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    origin_form
        .write_all(b"GET /local HTTP/1.1\r\nHost: example.invalid\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    origin_form.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.contains("absolute-form"), "{response}");
    let mut preface = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    preface
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    preface
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    preface.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.contains("HTTP/2"), "{response}");
    let mut malformed = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    malformed
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    malformed
        .write_all(b"CONNECT example.invalid/path HTTP/1.1\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    let _ = malformed.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    engine.stop().unwrap();
}

#[test]
fn port_conflict_is_reported_without_starting_the_engine() {
    let directory = tempfile::tempdir().unwrap();
    let spool = spool_root(directory.path(), "session");
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let (events, _inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let error = MitmEngine::start(MitmConfig {
        port,
        spool,
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
    })
    .err()
    .expect("port conflict must fail");
    assert_eq!(error.code, "conflict");
    drop(held);
}

#[test]
fn body_spooling_matches_the_sidecar_contract() {
    let directory = tempfile::tempdir().unwrap();
    assert!(spool_body(directory.path(), b"", 16).unwrap().is_none());
    let stored = spool_body(directory.path(), b"hello", 16).unwrap().unwrap();
    let digest = stored["sha256"].as_str().unwrap().to_string();
    assert_eq!(digest.len(), 64);
    assert_eq!(stored["size"], 5);
    assert_eq!(
        std::fs::read(directory.path().join(&digest)).unwrap(),
        b"hello"
    );
    let oversized = spool_body(directory.path(), b"0123456789", 4)
        .unwrap()
        .unwrap();
    assert!(oversized.get("sha256").is_none());
    assert!(oversized["unavailable"].as_str().unwrap().contains("limit"));
    assert_eq!(oversized["size"], 10);
}

#[test]
fn connect_authority_validation_rejects_bad_targets() {
    assert_eq!(
        split_authority("example.invalid:443"),
        Some(("example.invalid", 443))
    );
    assert_eq!(split_authority("[::1]:8080"), Some(("::1", 8080)));
    assert_eq!(split_authority("127.0.0.1:0"), None);
    assert_eq!(split_authority("example.invalid"), None);
    assert_eq!(split_authority("user@example.invalid:443"), None);
    assert_eq!(split_authority("example.invalid/path:443"), None);
    assert_eq!(split_authority("exa mple.invalid:443"), None);
}
