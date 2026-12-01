//! Local root CA material for TLS interception.
//!
//! Loads the selected `device_certificates` row, unprotects its private key through
//! the Windows credential vault, and exposes an `rcgen` issuer for leaf minting.
use crate::domain::{now, ApiError, ApiResult};
use crate::storage::Database;
#[cfg(test)]
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyUsagePurpose,
};
use rcgen::{Issuer, KeyPair};
use rusqlite::OptionalExtension;
use std::sync::Arc;
use time::OffsetDateTime;

/// A loaded CA: public certificate material plus the signing issuer.
pub(crate) struct MitmCa {
    cert_der: Vec<u8>,
    /// Kept for tests and future trust/export affordances; leaves only need `cert_der`.
    #[cfg_attr(not(test), allow(dead_code))]
    cert_pem: String,
    not_after: OffsetDateTime,
    issuer: Issuer<'static, KeyPair>,
}

impl MitmCa {
    /// Load the CA selected by `certificate_id` from the device certificate table.
    pub(crate) fn from_db(db: &Database, certificate_id: &str) -> ApiResult<Arc<Self>> {
        let row = db
            .lock()?
            .query_row(
                "SELECT pem, der, protected_key, expires_at FROM device_certificates WHERE id=?1",
                [certificate_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((pem, der, protected, expires_at)) = row else {
            return Err(ApiError::new("not_found", "Selected CA no longer exists."));
        };
        if expires_at <= now() {
            return Err(ApiError::new("validation", "Selected CA is expired."));
        }
        let not_after = OffsetDateTime::from_unix_timestamp_nanos((expires_at as i128) * 1_000_000)
            .map_err(|_| ApiError::new("certificate", "The stored CA expiry date is not valid."))?;
        let mut key_bytes = crate::platform::secrets::unprotect_bytes(&protected, certificate_id)?;
        let key = {
            let parsed = match std::str::from_utf8(&key_bytes) {
                Ok(text) => KeyPair::from_pem(text).ok(),
                Err(_) => None,
            };
            // Best effort: rcgen already copied what it needs, so drop the plaintext PEM.
            key_bytes.fill(0);
            parsed.ok_or_else(|| {
                ApiError::new(
                    "certificate",
                    "The stored CA private key could not be parsed. Recreate the local CA.",
                )
            })?
        };
        let issuer = Issuer::from_ca_cert_pem(&pem, key).map_err(|_| {
            ApiError::new(
                "certificate",
                "The stored CA certificate could not be parsed. Recreate the local CA.",
            )
        })?;
        Ok(Arc::new(Self {
            cert_der: der,
            cert_pem: pem,
            not_after,
            issuer,
        }))
    }

    pub(crate) fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    pub(crate) fn not_after(&self) -> OffsetDateTime {
        self.not_after
    }

    pub(crate) fn issuer(&self) -> &Issuer<'static, KeyPair> {
        &self.issuer
    }

    /// Self-signed CA for tests only: 30-day lifetime, no OS trust involved.
    #[cfg(test)]
    pub(crate) fn ephemeral() -> Arc<Self> {
        let created = OffsetDateTime::now_utc();
        let expires = created + time::Duration::days(30);
        let mut params = CertificateParams::default();
        params.not_before = created - time::Duration::minutes(5);
        params.not_after = expires;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, "Traffic Studio Test CA");
        params.distinguished_name = name;
        match build(params, expires) {
            Ok(ca) => Arc::new(ca),
            // Test fixture only: failure here means rcgen or the RNG is broken.
            Err(_) => panic!("Could not build the ephemeral test CA."),
        }
    }
}

#[cfg(test)]
fn build(params: CertificateParams, expires: OffsetDateTime) -> Result<MitmCa, rcgen::Error> {
    let key = KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    let pem = cert.pem();
    let issuer = Issuer::from_ca_cert_pem(&pem, key)?;
    Ok(MitmCa {
        cert_der: cert.der().as_ref().to_vec(),
        cert_pem: pem,
        not_after: expires,
        issuer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ApiResult;
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose};

    fn sign_probe_leaf(ca: &MitmCa) -> ApiResult<Vec<u8>> {
        let key = KeyPair::generate().map_err(|_| ApiError::new("certificate", "no leaf key"))?;
        let mut params = CertificateParams::new(vec!["probe.test".to_string()])
            .map_err(|_| ApiError::new("certificate", "no probe params"))?;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params
            .signed_by(&key, ca.issuer())
            .map(|cert| cert.der().as_ref().to_vec())
            .map_err(|_| ApiError::new("certificate", "no probe certificate"))
    }

    #[test]
    fn ephemeral_ca_signs_a_leaf() {
        let ca = MitmCa::ephemeral();
        assert!(!ca.cert_der().is_empty());
        assert!(ca.cert_pem().contains("BEGIN CERTIFICATE"));
        assert!(ca.not_after() > OffsetDateTime::now_utc());
        let leaf = sign_probe_leaf(&ca).expect("leaf is signed");
        assert!(leaf.len() > 100);
    }

    #[test]
    fn missing_ca_is_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path()).unwrap();
        let error = MitmCa::from_db(&db, "no-such-certificate")
            .err()
            .expect("missing CA fails");
        assert_eq!(error.code, "not_found");
    }

    #[cfg(windows)]
    #[test]
    fn loads_stored_ca_and_signs_a_leaf() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path()).unwrap();
        let info = db.certificate_create().unwrap();
        let ca = MitmCa::from_db(&db, &info.id).expect("stored CA loads");
        let stored: Vec<u8> = db
            .lock()
            .unwrap()
            .query_row(
                "SELECT der FROM device_certificates WHERE id=?1",
                [&info.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ca.cert_der(), stored.as_slice());
        assert_eq!(ca.cert_pem(), info.pem);
        assert!(sign_probe_leaf(&ca).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn expired_ca_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path()).unwrap();
        let info = db.certificate_create().unwrap();
        db.lock()
            .unwrap()
            .execute(
                "UPDATE device_certificates SET expires_at=?2 WHERE id=?1",
                rusqlite::params![info.id, now() - 1],
            )
            .unwrap();
        let error = MitmCa::from_db(&db, &info.id)
            .err()
            .expect("expired CA is rejected");
        assert_eq!(error.code, "validation");
        assert_eq!(error.message, "Selected CA is expired.");
    }
}
