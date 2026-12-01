//! TLS ClientHello inspection for CONNECT interception.
//!
//! Parses the first handshake record from a proxied connection so the engine can
//! learn the SNI (or decide the stream is not TLS at all) before it either mints a
//! certificate or falls back to an opaque tunnel.
//!
//! The parser is deliberately incremental and total: it never panics, never slices
//! out of bounds and never loops without consuming input, for any byte string. The
//! caller is expected to feed it whatever bytes it has read so far and to keep
//! reading while the answer is [`HelloError::NeedMore`].

/// Why a buffer could not be turned into a [`ClientHello`].
#[derive(Debug, PartialEq)]
pub(crate) enum HelloError {
    /// The buffer holds a valid prefix but more bytes are required.
    NeedMore,
    /// The bytes are not a TLS handshake record.
    NotTls,
    /// A structural violation (bad lengths, bad UTF-8, nonsense fields).
    Malformed,
}

/// The fields of a ClientHello that matter for interception decisions.
#[derive(Debug, PartialEq)]
pub(crate) struct ClientHello {
    /// Lowercased DNS name from the SNI extension, when present and valid.
    pub sni: Option<String>,
}

const RECORD_HEADER_LEN: usize = 5;
const CONTENT_TYPE_HANDSHAKE: u8 = 0x16;
const HANDSHAKE_CLIENT_HELLO: u8 = 0x01;
const EXTENSION_SERVER_NAME: usize = 0x0000;
const NAME_TYPE_HOST: u8 = 0x00;
/// RFC 1035 limit for a fully qualified presentation-format domain name.
const MAX_HOSTNAME_LEN: usize = 253;

/// Parse the leading TLS handshake record as a ClientHello.
///
/// Returns [`HelloError::NeedMore`] when the buffer is a strict prefix of a
/// well-formed record, so callers can retry after reading more bytes. Trailing
/// bytes after the record are ignored; only the first record is inspected.
pub(crate) fn parse_client_hello(bytes: &[u8]) -> Result<ClientHello, HelloError> {
    // ---- Record layer ------------------------------------------------------
    // One byte is already enough to reject non-TLS streams: anything but 0x16 is
    // not a handshake record (application data, alerts, HTTP verbs, ...).
    let Some(&content_type) = bytes.first() else {
        return Err(HelloError::NeedMore);
    };
    if content_type != CONTENT_TYPE_HANDSHAKE {
        return Err(HelloError::NotTls);
    }
    if bytes.len() < 3 {
        return Err(HelloError::NeedMore);
    }
    // TLS 1.0 through 1.3 all use a 0x03 major with a minor of 0x00..=0x04 on the
    // wire; anything else means this was not a TLS record.
    if bytes[1] != 0x03 || bytes[2] > 0x04 {
        return Err(HelloError::NotTls);
    }
    if bytes.len() < RECORD_HEADER_LEN {
        return Err(HelloError::NeedMore);
    }
    let record_len = u16::from_be_bytes([bytes[3], bytes[4]]) as usize;
    let record_end = RECORD_HEADER_LEN
        .checked_add(record_len)
        .ok_or(HelloError::Malformed)?;
    let Some(record) = bytes.get(RECORD_HEADER_LEN..record_end) else {
        // The record header promises more bytes than we currently hold. The prefix
        // is still valid, so this is a "read more" condition rather than a defect.
        return Err(HelloError::NeedMore);
    };

    // ---- Handshake layer ---------------------------------------------------
    let mut handshake = Reader::new(record);
    let message_type = handshake.u8()?;
    if message_type != HANDSHAKE_CLIENT_HELLO {
        // A record content-type byte sitting where a handshake type belongs means
        // the stream is not a ClientHello exchange at all; every other unexpected
        // handshake type (including a server flight) is a broken tunnel.
        return Err(match message_type {
            0x14 | 0x15 | 0x17 => HelloError::NotTls,
            _ => HelloError::Malformed,
        });
    }
    let declared = handshake.u24()?;
    // The whole ClientHello must fit in this one record: fragmented handshake
    // messages are not reassembled here.
    if declared > handshake.remaining() {
        return Err(HelloError::Malformed);
    }
    let body = handshake.take(declared)?;

    parse_client_hello_body(body)
}

/// Walk the fixed vector fields of the ClientHello and pick out the SNI.
fn parse_client_hello_body(body: &[u8]) -> Result<ClientHello, HelloError> {
    let mut reader = Reader::new(body);
    let _legacy_version = reader.take(2)?;
    let _random = reader.take(32)?;
    let session_id_len = reader.u8()? as usize;
    let _session_id = reader.take(session_id_len)?;
    let cipher_suites_len = reader.u16()?;
    let _cipher_suites = reader.take(cipher_suites_len)?;
    let compression_len = reader.u8()? as usize;
    let _compression_methods = reader.take(compression_len)?;

    // Extensions are optional in TLS 1.0/1.1 hellos.
    if reader.is_empty() {
        return Ok(ClientHello { sni: None });
    }
    let extensions_len = reader.u16()?;
    let mut extensions = reader.sub(extensions_len)?;
    if !reader.is_empty() {
        // The extension block is the last field of the body; leftovers mean the
        // declared length was wrong.
        return Err(HelloError::Malformed);
    }

    let mut sni = None;
    while !extensions.is_empty() {
        let kind = extensions.u16()?;
        let len = extensions.u16()?;
        let data = extensions.sub(len)?;
        // Only the first server_name extension counts; duplicates are ignored
        // rather than merged (RFC 8446 forbids them anyway).
        if kind == EXTENSION_SERVER_NAME && sni.is_none() {
            sni = parse_server_name(data)?;
        }
    }
    Ok(ClientHello { sni })
}

/// Read `server_name` extension data and return the first host_name entry.
///
/// `Ok(None)` covers both "no host_name entry" and "host_name entry that is not a
/// usable DNS name": a malformed name must not fail the whole parse, because an
/// unusable SNI only degrades interception to an opaque tunnel. Broken *lengths*
/// are still fatal, since they mean the record itself is nonsense.
fn parse_server_name(mut data: Reader<'_>) -> Result<Option<String>, HelloError> {
    let list_len = data.u16()?;
    if list_len == 0 {
        // RFC 8446: the ServerNameList must not be empty.
        return Err(HelloError::Malformed);
    }
    let mut names = data.sub(list_len)?;
    if !data.is_empty() {
        return Err(HelloError::Malformed);
    }
    while !names.is_empty() {
        let name_type = names.u8()?;
        let name_len = names.u16()?;
        let name = names.take(name_len)?;
        if name_type == NAME_TYPE_HOST {
            // First host_name entry wins, valid or not: we never fall back to a
            // later entry, matching what a server would be expected to do.
            return Ok(normalize_hostname(name));
        }
    }
    Ok(None)
}

/// Turn raw SNI bytes into a safe, lowercased host name.
///
/// Returns `None` instead of an error for anything that is not a usable host name,
/// so a bad SNI still allows the tunnel to fall back to opaque forwarding.
fn normalize_hostname(name: &[u8]) -> Option<String> {
    if name.is_empty() || name.len() > MAX_HOSTNAME_LEN {
        return None;
    }
    // Restrict to printable ASCII so the value can be used for certificate minting
    // and logging: rejects NUL, controls and every non-ASCII byte (including
    // homoglyph tricks), plus the delimiters that would let a hostile SNI confuse
    // the CONNECT authority parser.
    if !name
        .iter()
        .all(|&byte| (0x21..=0x7e).contains(&byte) && byte != b',' && byte != b'/')
    {
        return None;
    }
    let lowered = name.to_ascii_lowercase();
    String::from_utf8(lowered).ok()
}

/// Bounds-checked cursor over a byte slice; every failure is [`HelloError::Malformed`].
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Borrow the next `count` bytes and advance the cursor.
    fn take(&mut self, count: usize) -> Result<&'a [u8], HelloError> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or(HelloError::Malformed)?;
        let slice = self
            .bytes
            .get(self.offset..end)
            .ok_or(HelloError::Malformed)?;
        self.offset = end;
        Ok(slice)
    }

    /// Borrow a sub-reader over the next `count` bytes.
    fn sub(&mut self, count: usize) -> Result<Reader<'a>, HelloError> {
        Ok(Reader::new(self.take(count)?))
    }

    fn u8(&mut self) -> Result<u8, HelloError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<usize, HelloError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]) as usize)
    }

    fn u24(&mut self) -> Result<usize, HelloError> {
        let bytes = self.take(3)?;
        Ok(u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a full ClientHello record around a raw extension block tail.
    ///
    /// `tail` is appended verbatim after `compression_methods`, so tests can pass
    /// either nothing (no extensions at all) or a length-prefixed extension block.
    fn encode_hello(session_id: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]); // legacy_version
        body.extend_from_slice(&[0x5a; 32]); // random
        body.push(session_id.len() as u8);
        body.extend_from_slice(session_id);
        body.extend_from_slice(&[0x00, 0x04, 0x13, 0x01, 0x13, 0x02]); // cipher_suites
        body.extend_from_slice(&[0x01, 0x00]); // compression_methods: null
        body.extend_from_slice(tail);

        let mut handshake = vec![0x01];
        handshake.extend_from_slice(&u24(body.len()));
        handshake.extend_from_slice(&body);

        let mut record = vec![0x16, 0x03, 0x01];
        record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
        record.extend_from_slice(&handshake);
        record
    }

    fn u24(value: usize) -> [u8; 3] {
        [(value >> 16) as u8, (value >> 8) as u8, value as u8]
    }

    /// Length-prefix a list of `(type, data)` extensions into a body tail.
    fn encode_extensions(extensions: &[(usize, Vec<u8>)]) -> Vec<u8> {
        let mut blob = Vec::new();
        for (kind, data) in extensions {
            blob.extend_from_slice(&(*kind as u16).to_be_bytes());
            blob.extend_from_slice(&(data.len() as u16).to_be_bytes());
            blob.extend_from_slice(data);
        }
        let mut tail = Vec::new();
        tail.extend_from_slice(&(blob.len() as u16).to_be_bytes());
        tail.extend_from_slice(&blob);
        tail
    }

    /// `server_name` extension payload for a single host_name entry.
    fn server_name(name: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&(3u16 + name.len() as u16).to_be_bytes());
        data.push(NAME_TYPE_HOST);
        data.extend_from_slice(&(name.len() as u16).to_be_bytes());
        data.extend_from_slice(name);
        data
    }

    /// One host_name entry, without the surrounding ServerNameList length.
    fn host_entry(name: &[u8]) -> Vec<u8> {
        let mut entry = vec![NAME_TYPE_HOST];
        entry.extend_from_slice(&(name.len() as u16).to_be_bytes());
        entry.extend_from_slice(name);
        entry
    }

    /// A TLS 1.2-shaped hello with SNI `Example.COM`.
    fn valid_hello() -> Vec<u8> {
        encode_hello(
            &[],
            &encode_extensions(&[(EXTENSION_SERVER_NAME, server_name(b"Example.COM"))]),
        )
    }

    #[test]
    fn parses_and_lowercases_sni() {
        let hello = parse_client_hello(&valid_hello()).expect("valid hello");
        assert_eq!(hello.sni.as_deref(), Some("example.com"));
    }

    #[test]
    fn parses_tls13_style_hello() {
        let session_id = [0xa5u8; 32];
        let hello = encode_hello(
            &session_id,
            &encode_extensions(&[
                (0x002b, vec![0x02, 0x03, 0x04]), // supported_versions
                (EXTENSION_SERVER_NAME, server_name(b"Example.COM")),
            ]),
        );
        let parsed = parse_client_hello(&hello).expect("tls1.3 hello");
        assert_eq!(parsed.sni.as_deref(), Some("example.com"));
    }

    #[test]
    fn ignores_trailing_bytes_after_the_record() {
        let mut hello = valid_hello();
        hello.extend_from_slice(&[0x16, 0x03, 0x03, 0x00, 0x01, 0x00]);
        let parsed = parse_client_hello(&hello).expect("valid hello");
        assert_eq!(parsed.sni.as_deref(), Some("example.com"));
    }

    #[test]
    fn every_prefix_before_the_record_needs_more() {
        let full = valid_hello();
        let record_len = u16::from_be_bytes([full[3], full[4]]) as usize;
        assert_eq!(full.len(), RECORD_HEADER_LEN + record_len);

        for cut in 0..full.len() {
            let result = parse_client_hello(&full[..cut]);
            assert_eq!(
                result,
                Err(HelloError::NeedMore),
                "prefix of {cut} bytes should need more"
            );
        }
        assert_eq!(
            parse_client_hello(&full)
                .expect("full hello")
                .sni
                .as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn all_prefixes_of_a_large_hello_are_safe() {
        let name = "a".repeat(200);
        let full = encode_hello(
            &[0x11; 32],
            &encode_extensions(&[
                (0x000a, vec![0x00, 0x02, 0x00, 0x17]),
                (EXTENSION_SERVER_NAME, server_name(name.as_bytes())),
            ]),
        );
        for cut in 0..=full.len() {
            // No panic is the contract; the value itself only matters at the end.
            let _ = parse_client_hello(&full[..cut]);
        }
        let parsed = parse_client_hello(&full).expect("full hello");
        assert_eq!(parsed.sni.as_deref(), Some(name.as_str()));
    }

    #[test]
    fn rejects_http_traffic() {
        assert_eq!(
            parse_client_hello(b"GET / HTTP/1.1\r\n"),
            Err(HelloError::NotTls)
        );
        assert_eq!(parse_client_hello(b"G"), Err(HelloError::NotTls));
        assert_eq!(
            parse_client_hello(b"\x15\x03\x03\x00\x02\x02\x28"),
            Err(HelloError::NotTls)
        );
    }

    #[test]
    fn rejects_application_data_record() {
        // Record content type 0x17 instead of 0x16, and the same byte sneaking into
        // the handshake type slot of a "handshake" record.
        let mut application_data = valid_hello();
        application_data[0] = 0x17;
        assert_eq!(
            parse_client_hello(&application_data),
            Err(HelloError::NotTls)
        );

        let mut wrong_handshake_type = valid_hello();
        wrong_handshake_type[5] = 0x17;
        assert_eq!(
            parse_client_hello(&wrong_handshake_type),
            Err(HelloError::NotTls)
        );
    }

    #[test]
    fn rejects_bad_record_versions() {
        for minor in [0x05u8, 0x10, 0xff] {
            let mut hello = valid_hello();
            hello[2] = minor;
            assert_eq!(parse_client_hello(&hello), Err(HelloError::NotTls));
        }
        let mut hello = valid_hello();
        hello[1] = 0x02;
        assert_eq!(parse_client_hello(&hello), Err(HelloError::NotTls));
    }

    #[test]
    fn truncated_record_header_needs_more() {
        assert_eq!(parse_client_hello(b""), Err(HelloError::NeedMore));
        assert_eq!(parse_client_hello(b"\x16"), Err(HelloError::NeedMore));
        assert_eq!(parse_client_hello(b"\x16\x03"), Err(HelloError::NeedMore));
        assert_eq!(
            parse_client_hello(b"\x16\x03\x03"),
            Err(HelloError::NeedMore)
        );
        assert_eq!(
            parse_client_hello(b"\x16\x03\x03\x00"),
            Err(HelloError::NeedMore)
        );
    }

    #[test]
    fn record_length_past_buffer_needs_more() {
        // Header claims 0x4000 bytes but the buffer is shorter.
        assert_eq!(
            parse_client_hello(b"\x16\x03\x01\x40\x00\x01\x00\x00\x10"),
            Err(HelloError::NeedMore)
        );
    }

    #[test]
    fn hello_without_extensions_has_no_sni() {
        let hello = encode_hello(&[], &[]);
        assert_eq!(parse_client_hello(&hello), Ok(ClientHello { sni: None }));
    }

    #[test]
    fn unrelated_extension_alone_has_no_sni() {
        let hello = encode_hello(
            &[0x01; 16],
            &encode_extensions(&[(0x000a, vec![0x00, 0x02, 0x00, 0x1d])]),
        );
        assert_eq!(parse_client_hello(&hello), Ok(ClientHello { sni: None }));
        // An empty extension block is valid too.
        let empty = encode_hello(&[], &[0x00, 0x00]);
        assert_eq!(parse_client_hello(&empty), Ok(ClientHello { sni: None }));
    }

    #[test]
    fn non_hostname_sni_degrades_to_none() {
        let cases: Vec<Vec<u8>> = vec![
            b"exa\x00mple.com".to_vec(),                   // NUL
            b"exa\x01mple.com".to_vec(),                   // control
            b"exa mple.com".to_vec(),                      // space
            b"exa,mple.com".to_vec(),                      // comma
            b"exa/mple.com".to_vec(),                      // slash
            b"exa\xc3\xa9.com".to_vec(),                   // non-ASCII
            Vec::new(),                                    // empty name
            "a".repeat(MAX_HOSTNAME_LEN + 1).into_bytes(), // too long
        ];
        for name in cases {
            let hello = encode_hello(
                &[],
                &encode_extensions(&[(EXTENSION_SERVER_NAME, server_name(&name))]),
            );
            assert_eq!(
                parse_client_hello(&hello),
                Ok(ClientHello { sni: None }),
                "name {name:?} should degrade to no SNI"
            );
        }
    }

    #[test]
    fn hostname_length_limit_is_enforced() {
        let name = "a".repeat(MAX_HOSTNAME_LEN);
        let hello = encode_hello(
            &[],
            &encode_extensions(&[(EXTENSION_SERVER_NAME, server_name(name.as_bytes()))]),
        );
        assert_eq!(
            parse_client_hello(&hello).expect("max length hello").sni,
            Some(name)
        );
    }

    #[test]
    fn first_host_name_entry_wins() {
        let mut data = Vec::new();
        let first = host_entry(b"First.Example");
        let second = host_entry(b"Second.Example");
        let entries_len = first.len() + second.len();
        data.extend_from_slice(&(entries_len as u16).to_be_bytes());
        data.extend_from_slice(&first);
        data.extend_from_slice(&second);

        let hello = encode_hello(&[], &encode_extensions(&[(EXTENSION_SERVER_NAME, data)]));
        assert_eq!(
            parse_client_hello(&hello)
                .expect("two entries")
                .sni
                .as_deref(),
            Some("first.example")
        );
    }

    #[test]
    fn empty_server_name_list_is_malformed() {
        let hello = encode_hello(
            &[],
            &encode_extensions(&[(EXTENSION_SERVER_NAME, vec![0x00, 0x00])]),
        );
        assert_eq!(parse_client_hello(&hello), Err(HelloError::Malformed));
    }

    #[test]
    fn extension_length_past_record_end_is_malformed() {
        // Extension block whose own length field exactly matches the bytes present,
        // while the single extension inside claims far more than it carries.
        let mut blob = Vec::new();
        blob.extend_from_slice(&0x0000u16.to_be_bytes()); // server_name
        blob.extend_from_slice(&0x00ffu16.to_be_bytes()); // lies: only 5 bytes follow
        blob.extend_from_slice(&[0x00, 0x05, 0x00, 0x00, 0x01, b'a']);
        let mut tail = Vec::new();
        tail.extend_from_slice(&(blob.len() as u16).to_be_bytes());
        tail.extend_from_slice(&blob);

        let hello = encode_hello(&[], &tail);
        assert_eq!(parse_client_hello(&hello), Err(HelloError::Malformed));
    }

    #[test]
    fn server_name_entry_length_past_list_is_malformed() {
        // name_length says 0x0100 but only two bytes remain in the list.
        let data = vec![0x00, 0x05, 0x00, 0x01, 0x00, b'x', b'y'];
        let hello = encode_hello(&[], &encode_extensions(&[(EXTENSION_SERVER_NAME, data)]));
        assert_eq!(parse_client_hello(&hello), Err(HelloError::Malformed));
    }

    #[test]
    fn extension_block_longer_than_body_is_malformed() {
        let mut tail = Vec::new();
        tail.extend_from_slice(&0x00ffu16.to_be_bytes());
        tail.extend_from_slice(&[0x00, 0x0a, 0x00, 0x00]);
        let hello = encode_hello(&[], &tail);
        assert_eq!(parse_client_hello(&hello), Err(HelloError::Malformed));
    }

    #[test]
    fn server_flight_is_malformed_not_tls() {
        let mut hello = valid_hello();
        hello[5] = 0x02; // ServerHello
        assert_eq!(parse_client_hello(&hello), Err(HelloError::Malformed));
    }

    #[test]
    fn handshake_length_past_record_is_malformed() {
        let mut hello = valid_hello();
        // Inflate the 3-byte handshake length so it exceeds the record payload.
        hello[6] = 0xff;
        hello[7] = 0xff;
        hello[8] = 0xfd;
        assert_eq!(parse_client_hello(&hello), Err(HelloError::Malformed));
    }

    #[test]
    fn empty_and_tiny_records_are_malformed() {
        // Valid header, zero-length record payload.
        assert_eq!(
            parse_client_hello(b"\x16\x03\x01\x00\x00"),
            Err(HelloError::Malformed)
        );
        // Header plus a lone message type but no length.
        assert_eq!(
            parse_client_hello(b"\x16\x03\x01\x00\x02\x01\x00"),
            Err(HelloError::Malformed)
        );
    }

    #[test]
    fn truncated_client_hello_body_is_malformed() {
        let full = valid_hello();
        // Rewrite the handshake length to a smaller value so the record is complete
        // but the body stops in the middle of the random field.
        let mut short = full.clone();
        short[6] = 0x00;
        short[7] = 0x00;
        short[8] = 0x05;
        assert_eq!(parse_client_hello(&short), Err(HelloError::Malformed));
    }

    /// Small deterministic LCG so the fuzz-ish tests are reproducible.
    fn next_byte(state: &mut u64) -> u8 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 33) as u8
    }

    #[test]
    fn pseudo_random_buffers_never_panic() {
        let mut state = 0x1234_5678_9abc_def0u64;
        for len in 0..=256usize {
            let mut buffer = vec![0u8; len];
            for byte in buffer.iter_mut() {
                *byte = next_byte(&mut state);
            }
            for cut in 0..=len {
                let _ = parse_client_hello(&buffer[..cut]);
            }

            // Same payload behind a plausible record header reaches deeper code.
            let mut framed = vec![0x16, 0x03, 0x01, (len >> 8) as u8, len as u8];
            framed.extend_from_slice(&buffer);
            let _ = parse_client_hello(&framed);
            for cut in 0..=framed.len() {
                let _ = parse_client_hello(&framed[..cut]);
            }
        }
    }

    #[test]
    fn mutated_hello_never_panics() {
        let full = valid_hello();
        for index in 0..full.len() {
            for value in [0x00u8, 0x01, 0x7f, 0x80, 0xfe, 0xff] {
                let mut copy = full.clone();
                copy[index] = value;
                let _ = parse_client_hello(&copy);
                for cut in index..=copy.len() {
                    let _ = parse_client_hello(&copy[..cut]);
                }
            }
        }
    }
}
