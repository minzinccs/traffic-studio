//! Local root CA material for TLS interception.
//!
//! Loads the selected `device_certificates` row, unprotects its private key through
//! the Windows credential vault, and exposes an `rcgen` issuer for leaf minting.
