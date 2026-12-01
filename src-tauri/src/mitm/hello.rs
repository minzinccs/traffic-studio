//! TLS ClientHello inspection for CONNECT interception.
//!
//! Parses the first handshake record from a proxied connection so the engine can
//! learn the SNI (or decide the stream is not TLS at all) before it either mints a
//! certificate or falls back to an opaque tunnel.
