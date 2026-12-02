//! Leaf certificate minting and the per-host rustls configuration cache.
//!
//! Interception needs one server configuration per host name, each carrying a
//! leaf certificate signed by the local CA. Minting is comparatively expensive
//! (key generation plus signing), so finished configurations are cached per
//! normalized host name and reused until they expire or the cache evicts them.
use super::ca::MitmCa;
use crate::domain::{ApiError, ApiResult};
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    ServerConfig,
};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use time::OffsetDateTime;

/// Cached interception configs live for one hour before they are re-minted.
pub(crate) const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
/// Upper bound on cached per-host configs, so a hostile client cannot grow it forever.
pub(crate) const DEFAULT_CAPACITY: usize = 256;

/// Length ceiling for a normalized host name (DNS maximum presentation length).
const MAX_NAME: usize = 253;
/// Longest leaf lifetime; the CA expiry caps it further when it is sooner.
const LEAF_LIFETIME: time::Duration = time::Duration::days(7);
/// Clock-skew allowance so freshly minted leaves are not "not yet valid" upstream.
const BACKDATE: time::Duration = time::Duration::minutes(5);

struct Entry {
    config: Arc<ServerConfig>,
    created: Instant,
    last_used: u64,
}

/// Mints and caches rustls server configurations keyed by normalized host name.
pub(crate) struct CertCache {
    ca: Arc<MitmCa>,
    ttl: Duration,
    capacity: usize,
    entries: Mutex<HashMap<String, Entry>>,
    /// Monotonic usage clock; larger values mean "used more recently".
    clock: AtomicU64,
}

impl CertCache {
    pub(crate) fn new(ca: Arc<MitmCa>, ttl: Duration, capacity: usize) -> Self {
        Self {
            ca,
            ttl,
            capacity,
            entries: Mutex::new(HashMap::new()),
            clock: AtomicU64::new(0),
        }
    }

    /// The CA backing this cache, so callers can present it to clients.
    pub(crate) fn ca(&self) -> &Arc<MitmCa> {
        &self.ca
    }

    /// Build (or reuse) a rustls server config whose certificate covers `name`.
    ///
    /// Repeated lookups of a live entry return the very same `Arc`, so callers
    /// can cheaply detect that nothing changed.
    pub(crate) fn server_config(&self, name: &str) -> ApiResult<Arc<ServerConfig>> {
        let name = normalize(name)?;
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        {
            let mut entries = self.lock()?;
            entries.retain(|_, entry| entry.created.elapsed() < self.ttl);
            if let Some(entry) = entries.get_mut(&name) {
                entry.last_used = tick;
                return Ok(Arc::clone(&entry.config));
            }
        }
        let config = Arc::new(build_config(&self.ca, &name)?);
        if self.capacity == 0 || self.ttl.is_zero() {
            // Nothing would ever be reused, so do not pay for bookkeeping.
            return Ok(config);
        }
        let mut entries = self.lock()?;
        // Another thread may have finished the same host while we minted outside the lock.
        if let Some(entry) = entries.get_mut(&name) {
            entry.last_used = tick;
            return Ok(Arc::clone(&entry.config));
        }
        while entries.len() >= self.capacity {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(host, _)| host.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(
            name,
            Entry {
                config: Arc::clone(&config),
                created: Instant::now(),
                last_used: tick,
            },
        );
        Ok(config)
    }

    fn lock(&self) -> ApiResult<MutexGuard<'_, HashMap<String, Entry>>> {
        self.entries
            .lock()
            .map_err(|_| ApiError::new("runtime", "The certificate cache is unavailable."))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }
}

/// Normalize a host name from a CONNECT target into a cache key and SAN value.
fn normalize(name: &str) -> ApiResult<String> {
    let mut value = name.trim();
    if let Some(inner) = value.strip_suffix('.') {
        value = inner;
    }
    if let Some(inner) = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        value = inner;
    }
    let value = value.to_ascii_lowercase();
    if value.is_empty() || value.len() > MAX_NAME {
        return Err(invalid_name());
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid_name());
    }
    // Bare IP literals may legitimately contain ':' (IPv6); everything else may not.
    if value.parse::<IpAddr>().is_ok() {
        return Ok(value);
    }
    if value.contains(['*', '/', ':', '@', '[', ']']) {
        return Err(invalid_name());
    }
    Ok(value)
}

fn invalid_name() -> ApiError {
    ApiError::new("certificate", "Invalid certificate host name.")
}

/// Mint an ECDSA P-256 leaf for `name`: certificate DER plus PKCS#8 private key.
fn mint_leaf(ca: &MitmCa, name: &str) -> ApiResult<(Vec<u8>, Vec<u8>)> {
    let key = KeyPair::generate().map_err(|_| {
        ApiError::new(
            "certificate",
            "Could not generate a key for the intercepted TLS certificate.",
        )
    })?;
    let mut params = CertificateParams::default();
    let mut distinguished = DistinguishedName::new();
    distinguished.push(DnType::CommonName, name);
    params.distinguished_name = distinguished;
    params.subject_alt_names = vec![match name.parse::<IpAddr>() {
        Ok(ip) => SanType::IpAddress(ip),
        Err(_) => SanType::DnsName(name.try_into().map_err(|_| invalid_name())?),
    }];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - BACKDATE;
    params.not_after = (now + LEAF_LIFETIME).min(ca.not_after());
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let certificate = params.signed_by(&key, ca.issuer()).map_err(|_| {
        ApiError::new(
            "certificate",
            "Could not sign an intercepted TLS certificate with the local CA.",
        )
    })?;
    Ok((certificate.der().as_ref().to_vec(), key.serialize_der()))
}

fn build_config(ca: &MitmCa, name: &str) -> ApiResult<ServerConfig> {
    let (leaf_der, leaf_key) = mint_leaf(ca, name)?;
    let chain = vec![
        CertificateDer::from(leaf_der),
        CertificateDer::from(ca.cert_der().to_vec()),
    ];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key));
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|_| {
            ApiError::new(
                "certificate",
                "The intercepted TLS certificate chain was rejected by rustls.",
            )
        })?;
    // Advertise HTTP/2 first: modern clients negotiate h2, and hyper serves both
    // protocols through the same request pipeline. Clients without h2 fall back
    // to HTTP/1.1 without any behaviour change.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, RootCertStore};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    fn cache() -> (Arc<MitmCa>, CertCache) {
        let ca = MitmCa::ephemeral();
        let cache = CertCache::new(ca.clone(), DEFAULT_TTL, DEFAULT_CAPACITY);
        (ca, cache)
    }

    #[test]
    fn repeated_dns_lookup_reuses_the_same_config() {
        let (ca, cache) = cache();
        assert!(Arc::ptr_eq(cache.ca(), &ca));
        let first = cache.server_config("example.com").expect("first config");
        let second = cache.server_config("example.com").expect("second config");
        assert!(Arc::ptr_eq(&first, &second));
        let other = cache.server_config("other.example").expect("other config");
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn ip_literals_are_accepted() {
        let (_, cache) = cache();
        for name in ["127.0.0.1", "::1"] {
            let config = cache.server_config(name).expect("IP literal mints");
            assert!(Arc::ptr_eq(
                &config,
                &cache.server_config(name).expect("IP literal is cached")
            ));
        }
    }

    #[test]
    fn invalid_names_are_rejected() {
        let (_, cache) = cache();
        let long = "a".repeat(300);
        for name in ["", "a b", "*", long.as_str(), "example.com/", "user@host"] {
            let error = cache.server_config(name).expect_err("name is rejected");
            assert_eq!(error.code, "certificate", "unexpected code for {name:?}");
        }
    }

    #[test]
    fn zero_ttl_always_mints() {
        let ca = MitmCa::ephemeral();
        let cache = CertCache::new(ca, Duration::ZERO, DEFAULT_CAPACITY);
        let first = cache.server_config("example.com").expect("first config");
        let second = cache.server_config("example.com").expect("second config");
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn capacity_one_keeps_only_the_newest() {
        let ca = MitmCa::ephemeral();
        let cache = CertCache::new(ca, DEFAULT_TTL, 1);
        let a = cache.server_config("a.example").expect("a mints");
        assert_eq!(cache.len(), 1);
        let b = cache.server_config("b.example").expect("b mints");
        assert_eq!(cache.len(), 1);
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(
            &b,
            &cache.server_config("b.example").expect("b is cached")
        ));
    }

    #[test]
    fn least_recently_used_entry_is_evicted() {
        let ca = MitmCa::ephemeral();
        let cache = CertCache::new(ca, DEFAULT_TTL, 2);
        let a = cache.server_config("a.example").expect("a mints");
        let b = cache.server_config("b.example").expect("b mints");
        // Touch `a` so `b` becomes the least recently used entry.
        assert!(Arc::ptr_eq(
            &a,
            &cache.server_config("a.example").expect("a is cached")
        ));
        let c = cache.server_config("c.example").expect("c mints");
        assert_eq!(cache.len(), 2);
        assert!(Arc::ptr_eq(
            &a,
            &cache.server_config("a.example").expect("a survived")
        ));
        assert!(Arc::ptr_eq(
            &c,
            &cache.server_config("c.example").expect("c survived")
        ));
        assert!(!Arc::ptr_eq(
            &b,
            &cache.server_config("b.example").expect("b was evicted")
        ));
    }

    #[test]
    fn leaf_carries_dns_san_and_server_auth_eku() {
        let ca = MitmCa::ephemeral();
        let (der, key) = mint_leaf(&ca, "example.com").expect("leaf mints");
        assert!(!key.is_empty());
        assert!(der.len() > 100);
        let san = b"example.com";
        assert!(der.windows(san.len()).any(|window| window == san));
        let server_auth = [0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
        assert!(der
            .windows(server_auth.len())
            .any(|window| window == server_auth));
        // A DNS leaf must not silently inherit an IP SAN.
        let ip_san = [0x87, 0x04, 127, 0, 0, 1];
        assert!(!der.windows(ip_san.len()).any(|window| window == ip_san));
    }

    #[test]
    fn leaf_for_ip_uses_an_ip_san() {
        let ca = MitmCa::ephemeral();
        let (der, _) = mint_leaf(&ca, "127.0.0.1").expect("leaf mints");
        let ip_san = [0x87, 0x04, 127, 0, 0, 1];
        assert!(der.windows(ip_san.len()).any(|window| window == ip_san));
    }

    #[tokio::test]
    async fn intercepted_connection_exchanges_http() {
        let ca = MitmCa::ephemeral();
        let cache = CertCache::new(ca.clone(), DEFAULT_TTL, DEFAULT_CAPACITY);

        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(ca.cert_der().to_vec()))
            .expect("test CA is trusted");
        let client = Arc::new(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = listener.local_addr().expect("address");
        let acceptor =
            TlsAcceptor::from(cache.server_config("example.com").expect("server config"));
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let mut stream = acceptor.accept(socket).await.expect("handshake");
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            assert!(String::from_utf8_lossy(&request).starts_with("GET / HTTP/1.1"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .expect("write response");
            stream.flush().await.expect("flush");
            stream.shutdown().await.expect("shutdown");
            request.len()
        });

        let tcp = TcpStream::connect(address).await.expect("connect");
        let connector = TlsConnector::from(client);
        let name = ServerName::try_from("example.com").expect("server name");
        let mut stream = connector
            .connect(name, tcp)
            .await
            .expect("client handshake");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .expect("write request");
        stream.flush().await.expect("flush request");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read response");
        assert!(String::from_utf8_lossy(&response).ends_with("\r\n\r\nok"));

        let request_len = server.await.expect("server task");
        assert!(request_len > 0);
    }
}
