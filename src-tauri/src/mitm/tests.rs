use super::*;
use crate::storage::Database;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};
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
        rules: None,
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
        rules: None,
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
        rules: None,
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
        rules: None,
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
        rules: None,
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

/// A self-signed origin CA and a leaf for `127.0.0.1` (IP SAN).
struct OriginCertificate {
    config: Arc<ServerConfig>,
    leaf_der: Vec<u8>,
    ca_der: Vec<u8>,
    ca_pem: String,
}

fn origin_certificate() -> OriginCertificate {
    let ca_key = KeyPair::generate().expect("origin CA key");
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "Traffic Studio Test Origin CA");
    ca_params.distinguished_name = name;
    let ca_cert = ca_params.self_signed(&ca_key).expect("origin CA is signed");
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).expect("origin issuer loads");

    let leaf_key = KeyPair::generate().expect("origin leaf key");
    let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()])
        .expect("origin leaf parameters accept an IP literal");
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let leaf = leaf_params
        .signed_by(&leaf_key, &issuer)
        .expect("origin leaf is signed");
    let leaf_der = leaf.der().as_ref().to_vec();
    let chain = vec![
        CertificateDer::from(leaf_der.clone()),
        CertificateDer::from(ca_cert.der().as_ref().to_vec()),
    ];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("origin server config accepts the chain");
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    OriginCertificate {
        config: Arc::new(config),
        leaf_der,
        ca_der: ca_cert.der().as_ref().to_vec(),
        ca_pem: ca_cert.pem(),
    }
}

/// Serve `body` over TLS on loopback for up to `connections` accepted sockets.
///
/// An intercepting engine dials the upstream before it decides to terminate, so one
/// connection per intercepted run is dropped without a ClientHello. Every accepted
/// socket therefore gets its own handler and failed handshakes are ignored.
fn spawn_https_origin(
    config: Arc<ServerConfig>,
    body: &'static [u8],
    connections: usize,
) -> (std::net::SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("origin binds");
    let address = listener.local_addr().expect("origin address");
    let (requests, inbox) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..connections {
            let Ok((socket, _)) = listener.accept() else {
                return;
            };
            let config = config.clone();
            let requests = requests.clone();
            std::thread::spawn(move || {
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let Ok(connection) = ServerConnection::new(config) else {
                    return;
                };
                let mut stream = StreamOwned::new(connection, socket);
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                        Err(_) => return,
                    }
                }
                if request.is_empty() {
                    // The dialled-but-unused connection: nothing to answer.
                    return;
                }
                let _ = requests.send(request);
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(body);
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            });
        }
    });
    (address, inbox)
}

/// Open a CONNECT tunnel through the engine and return the socket past the 200.
fn connect_tunnel(port: u16, authority: std::net::SocketAddr) -> std::net::TcpStream {
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("proxy connects");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("client read timeout");
    write!(
        client,
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"
    )
    .expect("CONNECT is written");
    let head = read_head_text(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    client
}

/// Finish a client TLS handshake over a socket that already answered CONNECT.
fn tls_client(
    socket: std::net::TcpStream,
    roots: Vec<Vec<u8>>,
    name: &str,
) -> std::io::Result<StreamOwned<ClientConnection, std::net::TcpStream>> {
    let mut store = RootCertStore::empty();
    for der in roots {
        store
            .add(CertificateDer::from(der))
            .map_err(std::io::Error::other)?;
    }
    let config = Arc::new(
        ClientConfig::builder()
            .with_root_certificates(store)
            .with_no_client_auth(),
    );
    let server_name = ServerName::try_from(name.to_string()).map_err(std::io::Error::other)?;
    let mut connection =
        ClientConnection::new(config, server_name).map_err(std::io::Error::other)?;
    let mut socket = socket;
    // Handshake explicitly so certificate failures surface here, not on first read.
    connection.complete_io(&mut socket)?;
    Ok(StreamOwned::new(connection, socket))
}

/// Read until the response ends with `tail`; a missing TLS close_notify is fine.
fn read_until(stream: &mut impl Read, tail: &[u8]) -> Vec<u8> {
    let mut response = Vec::new();
    let mut buffer = [0u8; 1024];
    while !response.ends_with(tail) && response.len() < 1024 * 1024 {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => response.extend_from_slice(&buffer[..read]),
        }
    }
    response
}

#[test]
fn intercepted_connect_records_the_decrypted_https_flow() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Intercept fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "Intercept session");
    let spool = spool_root(directory.path(), &session);

    let origin = origin_certificate();
    let (origin_address, origin_requests) =
        spawn_https_origin(origin.config.clone(), b"intercepted", 2);

    let ca = MitmCa::ephemeral();
    let cache = Arc::new(CertCache::new(ca.clone(), DEFAULT_TTL, DEFAULT_CAPACITY));
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: Some(cache),
        bypass: Vec::new(),
        upstream_ca: Some(
            reqwest::Certificate::from_pem(origin.ca_pem.as_bytes()).expect("origin CA parses"),
        ),
        rules: None,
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

    let socket = connect_tunnel(port, origin_address);
    let mut tls =
        tls_client(socket, vec![ca.cert_der().to_vec()], "127.0.0.1").expect("MITM handshake");
    write!(
        tls,
        "GET /secure?q=1 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        origin_address.port()
    )
    .unwrap();
    let response = read_until(&mut tls, b"intercepted");
    let text = String::from_utf8_lossy(&response).to_string();
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.ends_with("intercepted"), "{text}");

    let upstream = origin_requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the origin receives the decrypted request");
    let upstream_text = String::from_utf8_lossy(&upstream).to_ascii_lowercase();
    assert!(
        upstream_text.starts_with("get /secure?q=1 http/1.1"),
        "{upstream_text}"
    );
    assert!(
        upstream_text.contains(&format!("host: 127.0.0.1:{}", origin_address.port())),
        "{upstream_text}"
    );

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 1);
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    let payload = &rows[0].payload;
    assert_eq!(
        payload["url"],
        format!("https://{origin_address}/secure?q=1")
    );
    assert_eq!(payload["method"], "GET");
    assert_eq!(payload["status"], 200);
    assert_eq!(payload["protocol"], "HTTP/1.1");
    assert_eq!(payload["error"], Value::Null);
    assert_eq!(payload["clientAddress"][0], "127.0.0.1");
    assert_eq!(payload["serverAddress"][0], "127.0.0.1");
    assert_eq!(payload["serverAddress"][1], origin_address.port());
    let digest = format!("{:x}", Sha256::digest(b"intercepted"));
    assert_eq!(payload["responseBody"]["sha256"], digest);
    assert_eq!(payload["responseBody"]["size"], 11);
    assert_eq!(std::fs::read(spool.join(&digest)).unwrap(), b"intercepted");
}

#[test]
fn bypassed_connect_stays_opaque_and_records_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Bypass fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "Bypass session");
    let spool = spool_root(directory.path(), &session);

    let origin = origin_certificate();
    let (origin_address, origin_requests) =
        spawn_https_origin(origin.config.clone(), b"opaque-body", 2);

    let ca = MitmCa::ephemeral();
    let cache = Arc::new(CertCache::new(ca.clone(), DEFAULT_TTL, DEFAULT_CAPACITY));
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: Some(cache),
        bypass: vec!["127.0.0.1".into()],
        upstream_ca: None,
        rules: None,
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

    // A client that only trusts the MITM CA must not reach the origin: the tunnel
    // stays opaque, so the origin's own certificate is the one on the wire.
    let socket = connect_tunnel(port, origin_address);
    assert!(
        tls_client(socket, vec![ca.cert_der().to_vec()], "127.0.0.1").is_err(),
        "an opaque tunnel must not serve a MITM certificate"
    );

    // A client that trusts the origin CA succeeds and sees the origin's own leaf.
    let socket = connect_tunnel(port, origin_address);
    let mut tls = tls_client(socket, vec![origin.ca_der.clone()], "127.0.0.1")
        .expect("opaque tunnel reaches the origin");
    let peer = tls
        .conn
        .peer_certificates()
        .expect("the origin presents a certificate");
    assert_eq!(peer[0].as_ref(), origin.leaf_der.as_slice());
    write!(
        tls,
        "GET /plain HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        origin_address.port()
    )
    .unwrap();
    let response = read_until(&mut tls, b"opaque-body");
    let text = String::from_utf8_lossy(&response).to_string();
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.ends_with("opaque-body"), "{text}");
    let upstream = origin_requests
        .recv_timeout(Duration::from_secs(5))
        .expect("the origin receives the tunnelled request");
    assert!(String::from_utf8_lossy(&upstream).starts_with("GET /plain HTTP/1.1"));

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 0);
    assert_eq!(db.query(&workspace.id, "flow", 10, 0).unwrap().len(), 0);
}

#[test]
fn non_tls_bytes_on_an_intercepting_connect_reach_the_upstream_verbatim() {
    let payload = b"GET /plain HTTP/1.1\r\n\r\nnot-tls";
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("Replay fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "Replay session");
    let spool = spool_root(directory.path(), &session);

    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_address = echo.local_addr().unwrap();
    let echo_thread = std::thread::spawn(move || {
        let (mut socket, _) = echo.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 64];
        while request.len() < payload.len() {
            let read = socket.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        socket.write_all(&request).unwrap();
        request
    });

    let ca = MitmCa::ephemeral();
    let cache = Arc::new(CertCache::new(ca, DEFAULT_TTL, DEFAULT_CAPACITY));
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: Some(cache),
        bypass: Vec::new(),
        upstream_ca: None,
        rules: None,
    })
    .unwrap();
    let port = engine.port();
    let worker = ingest(db.clone(), workspace.id.clone(), session, spool, inbox);

    let mut client = connect_tunnel(port, echo_address);
    client.write_all(payload).unwrap();
    let mut echoed = vec![0u8; payload.len()];
    client.read_exact(&mut echoed).unwrap();
    assert_eq!(echoed, payload);
    assert_eq!(echo_thread.join().unwrap(), payload);

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 0);
    assert_eq!(db.query(&workspace.id, "flow", 10, 0).unwrap().len(), 0);
}

async fn read_async_head(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        let read = stream.read(&mut byte).await.unwrap();
        if read == 0 {
            break;
        }
        head.push(byte[0]);
    }
    head
}

async fn read_until_marker(
    stream: &mut tokio::net::TcpStream,
    marker: &[u8],
    buffer: &mut Vec<u8>,
) -> bool {
    use tokio::io::AsyncReadExt;
    let mut chunk = [0u8; 2048];
    loop {
        if buffer.windows(marker.len()).any(|window| window == marker) {
            return true;
        }
        match stream.read(&mut chunk).await {
            Ok(0) => return buffer.windows(marker.len()).any(|window| window == marker),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => return false,
        }
    }
}

async fn h2_get(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    uri: String,
) -> (u16, Vec<u8>) {
    let (mut client, connection) = h2::client::handshake(io).await.expect("h2 handshake");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = hyper::Request::builder()
        .method("GET")
        .uri(uri)
        .body(())
        .expect("h2 request");
    let (response, _send) = client.send_request(request, true).expect("h2 send");
    let response = response.await.expect("h2 response");
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut collected = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.expect("h2 data");
        let _ = body.flow_control().release_capacity(chunk.len());
        collected.extend_from_slice(&chunk);
    }
    (status, collected)
}

async fn h2_extended_connect(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    uri: String,
    protocol: &'static str,
) -> (u16, Vec<u8>) {
    let (mut client, connection) = h2::client::handshake(io).await.expect("h2 handshake");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client.clone().ready().await.expect("h2 ready");
    let mut request = hyper::Request::builder()
        .method("CONNECT")
        .uri(uri)
        .body(())
        .expect("h2 connect request");
    request
        .extensions_mut()
        .insert(h2::ext::Protocol::from_static(protocol));
    let (response, _send) = client.send_request(request, true).expect("h2 send");
    let response = response.await.expect("h2 response");
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut collected = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.expect("h2 data");
        let _ = body.flow_control().release_capacity(chunk.len());
        collected.extend_from_slice(&chunk);
    }
    (status, collected)
}

#[tokio::test]
async fn http2_extended_connect_is_rejected_and_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("h2 connect fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "h2 connect session");
    let spool = spool_root(directory.path(), &session);

    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
        rules: None,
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

    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (status, body) =
        h2_extended_connect(tcp, "https://example.test/socket".to_string(), "websocket").await;
    assert_eq!(status, 501);
    assert!(String::from_utf8_lossy(&body).contains("HTTP/1.1 only"));

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 1);
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].payload["protocol"], "HTTP/2.0");
    assert_eq!(rows[0].payload["status"], 501);
    assert_eq!(rows[0].payload["url"], "https://example.test/socket");
}

#[tokio::test]
async fn cleartext_http2_preface_is_forwarded_and_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("h2 fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "h2 session");
    let spool = spool_root(directory.path(), &session);

    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = origin.local_addr().unwrap();
    let origin_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = origin.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 2048];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let text = String::from_utf8_lossy(&request);
        assert!(text.starts_with("GET /h2?x=1 HTTP/1.1"), "{text}");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        let _ = socket.shutdown().await;
    });

    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
        rules: None,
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

    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (status, body) = h2_get(tcp, format!("http://{address}/h2?x=1")).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"ok");
    origin_task.await.unwrap();

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 1);
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].payload["protocol"], "HTTP/2.0");
    assert_eq!(rows[0].payload["url"], format!("http://{address}/h2?x=1"));
}

#[tokio::test]
async fn intercepted_tls_negotiates_http2_and_records_it() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("h2 tls fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "h2 tls session");
    let spool = spool_root(directory.path(), &session);

    let origin = origin_certificate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_address = listener.local_addr().unwrap();
    let origin_config = origin.config.clone();
    let origin_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let config = origin_config.clone();
            tokio::spawn(async move {
                let acceptor = tokio_rustls::TlsAcceptor::from(config);
                let Ok(mut tls) = acceptor.accept(socket).await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match tls.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });

    let ca = MitmCa::ephemeral();
    let cache = Arc::new(CertCache::new(ca.clone(), DEFAULT_TTL, DEFAULT_CAPACITY));
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: Some(cache),
        bypass: Vec::new(),
        upstream_ca: Some(
            reqwest::Certificate::from_pem(origin.ca_pem.as_bytes()).expect("origin CA parses"),
        ),
        rules: None,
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

    use tokio::io::AsyncWriteExt;
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    tcp.write_all(
        format!("CONNECT {origin_address} HTTP/1.1\r\nHost: {origin_address}\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let head = read_async_head(&mut tcp).await;
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));

    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca.cert_der().to_vec()))
        .expect("MITM CA is trusted");
    let mut client_config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let name = ServerName::try_from("127.0.0.1").expect("server name");
    let tls = connector.connect(name, tcp).await.expect("MITM handshake");
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));

    let (status, body) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        h2_get(tls, format!("https://{origin_address}/h2tls?q=1")),
    )
    .await
    .expect("h2 over TLS completes");
    assert_eq!(status, 200);
    assert_eq!(body, b"ok");

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 1);
    let rows = db.query(&workspace.id, "flow", 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].payload["protocol"], "HTTP/2.0");
    assert_eq!(
        rows[0].payload["url"],
        format!("https://{origin_address}/h2tls?q=1")
    );
    origin_task.abort();
}

#[tokio::test]
async fn websocket_upgrade_relays_and_records_frames() {
    use tokio::io::AsyncWriteExt;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::tungstenite::Message;

    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("ws fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "ws session");
    let spool = spool_root(directory.path(), &session);

    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = origin.local_addr().unwrap();
    let origin_task = tokio::spawn(async move {
        let (socket, _) = origin.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        while let Some(message) = ws.next().await {
            let message = message.unwrap();
            if message.is_close() {
                break;
            }
            ws.send(message).await.unwrap();
        }
    });

    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
        rules: None,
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

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    stream
        .write_all(
            format!(
                "GET http://{address}/ws HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let head = read_async_head(&mut stream).await;
    let head_text = String::from_utf8_lossy(&head);
    assert!(head_text.starts_with("HTTP/1.1 101"), "{head_text}");
    let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
    assert!(
        head_text.to_ascii_lowercase().contains(&format!(
            "sec-websocket-accept: {}",
            accept.to_ascii_lowercase()
        )),
        "{head_text}"
    );

    let mut ws =
        tokio_tungstenite::WebSocketStream::from_raw_socket(stream, Role::Client, None).await;
    ws.send(Message::text("hello".to_string())).await.unwrap();
    let echoed = ws.next().await.unwrap().unwrap();
    assert_eq!(echoed.to_text().unwrap(), "hello");
    drop(ws);

    engine.stop().unwrap();
    let _ = origin_task.await;
    assert_eq!(worker.join().unwrap(), 3);
    let rows = db.query(&workspace.id, "flow", 20, 0).unwrap();
    let flow = rows
        .iter()
        .find(|row| row.payload["type"] == "flow")
        .expect("websocket handshake flow");
    assert_eq!(flow.payload["status"], 101);
    assert_eq!(flow.payload["tunnel"], "websocket");
    let frames: Vec<_> = rows
        .iter()
        .filter(|row| row.payload["type"] == "frame")
        .collect();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().any(|row| {
        row.payload["direction"] == "request" && row.payload["stream"] == "websocket"
    }));
    assert!(frames
        .iter()
        .any(|row| row.payload["direction"] == "response"));
    let digest = format!("{:x}", Sha256::digest(b"hello"));
    assert!(frames
        .iter()
        .any(|row| row.payload["body"]["sha256"] == digest));
    assert_eq!(std::fs::read(spool.join(&digest)).unwrap(), b"hello");

    // The native frame viewer reads through this exact query.
    let page = db
        .flow_frames(crate::storage::frames::FlowFramesInput {
            workspace_id: workspace.id.clone(),
            flow_id: flow.id.clone(),
            limit: 50,
            offset: 0,
        })
        .unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(page.frames.len(), 2);
    assert!(page.frames.iter().all(|frame| frame.stream == "websocket"));
    assert!(page.frames.iter().all(|frame| frame.body.is_some()));
    assert!(page.frames.iter().any(|frame| frame.direction == "request"));
    assert!(page
        .frames
        .iter()
        .any(|frame| frame.direction == "response"));
}

#[tokio::test]
async fn sse_response_streams_and_records_bounded_events() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("sse fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "sse session");
    let spool = spool_root(directory.path(), &session);

    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = origin.local_addr().unwrap();
    let (proceed, proceed_rx) = tokio::sync::oneshot::channel::<()>();
    let origin_task = tokio::spawn(async move {
        let (mut socket, _) = origin.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 2048];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        socket
            .write_all(b"event: hello\ndata: one\n\n")
            .await
            .unwrap();
        socket.flush().await.unwrap();
        let _ = proceed_rx.await;
        socket
            .write_all(b"event: update\ndata: two\n\n")
            .await
            .unwrap();
        let _ = socket.shutdown().await;
    });

    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: None,
        bypass: Vec::new(),
        upstream_ca: None,
        rules: None,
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

    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    client
        .write_all(
            format!(
                "GET http://{address}/events HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut seen = Vec::new();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            read_until_marker(&mut client, b"data: one", &mut seen),
        )
        .await
        .expect("the first SSE event arrives before the stream closes"),
        "first event marker"
    );
    proceed.send(()).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            read_until_marker(&mut client, b"data: two", &mut seen),
        )
        .await
        .expect("the second SSE event arrives"),
        "second event marker"
    );
    let mut chunk = [0u8; 1024];
    loop {
        match tokio::time::timeout(Duration::from_secs(5), client.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(read)) => seen.extend_from_slice(&chunk[..read]),
        }
    }
    origin_task.await.unwrap();

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 3);
    let rows = db.query(&workspace.id, "flow", 20, 0).unwrap();
    let flow = rows
        .iter()
        .find(|row| row.payload["type"] == "flow")
        .expect("SSE flow");
    assert_eq!(flow.payload["streaming"], "sse");
    assert_eq!(flow.payload["status"], 200);
    assert!(flow.payload.get("responseBody").is_none());
    let frames: Vec<_> = rows
        .iter()
        .filter(|row| row.payload["type"] == "frame")
        .collect();
    assert_eq!(frames.len(), 2);
    assert!(frames
        .iter()
        .any(|row| row.payload["stream"] == "sse" && row.payload["event"] == "hello"));
    assert!(frames
        .iter()
        .any(|row| row.payload["stream"] == "sse" && row.payload["event"] == "update"));
    let one = format!("{:x}", Sha256::digest(b"one"));
    assert_eq!(std::fs::read(spool.join(&one)).unwrap(), b"one");

    // The native frame viewer reads through this exact query.
    let page = db
        .flow_frames(crate::storage::frames::FlowFramesInput {
            workspace_id: workspace.id.clone(),
            flow_id: flow.id.clone(),
            limit: 50,
            offset: 0,
        })
        .unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(
        page.frames
            .iter()
            .map(|frame| frame.event.as_deref().unwrap_or(""))
            .collect::<Vec<_>>(),
        ["hello", "update"]
    );
}

#[test]
fn ca_download_is_served_from_the_listener_and_not_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path()).unwrap();
    let workspace = db.create_workspace("CA fixture").unwrap();
    let session = session_entity(&db, &workspace.id, "CA session");
    let spool = spool_root(directory.path(), &session);

    let ca = MitmCa::ephemeral();
    let cache = Arc::new(CertCache::new(ca.clone(), DEFAULT_TTL, DEFAULT_CAPACITY));
    let (events, inbox) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let mut engine = MitmEngine::start(MitmConfig {
        port: 0,
        spool: spool.clone(),
        events,
        tls: Some(cache),
        bypass: Vec::new(),
        upstream_ca: None,
        rules: None,
    })
    .unwrap();
    let port = engine.port();
    let worker = ingest(db.clone(), workspace.id.clone(), session, spool, inbox);

    let mut pem = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    pem.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        pem,
        "GET http://traffic.studio/ca.crt HTTP/1.1\r\nHost: traffic.studio\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    pem.read_to_end(&mut response).unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(
        text.to_ascii_lowercase()
            .contains("content-type: application/x-pem-file"),
        "{text}"
    );
    assert!(text.contains("BEGIN CERTIFICATE"), "{text}");
    assert!(text.contains(ca.cert_pem().trim_end()));

    let mut der = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    der.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        der,
        "GET /ca.der HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    der.read_to_end(&mut response).unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)
        .unwrap();
    let head = String::from_utf8_lossy(&response[..split]);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/pkix-cert"),
        "{head}"
    );
    assert_eq!(&response[split..], ca.cert_der());

    engine.stop().unwrap();
    assert_eq!(worker.join().unwrap(), 0);
    assert_eq!(db.query(&workspace.id, "flow", 10, 0).unwrap().len(), 0);
}
