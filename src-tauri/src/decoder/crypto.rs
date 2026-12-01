//! Bounded AES body decryption for the decoder and `decrypt` rules.
//!
//! The wire format is a small JSON spec:
//!
//! ```json
//! {"mode":"cbc","key":"00112233445566778899aabbccddeeff","iv":"000102030405060708090a0b0c0d0e0f","keyEncoding":"hex","padding":true}
//! ```
//!
//! Supported modes are `cbc`, `ecb` and `ctr` with AES-128/192/256 keys.
//! Keys and IVs can be hex, base64 or UTF-8; ciphertext is base64 or hex by
//! default. Nothing here logs or returns key material: every failure maps to a
//! generic `validation`/`quota`/`unsupported` error.

use crate::domain::{ApiError, ApiResult};
use aes::cipher::{
    block_padding::{NoPadding, Pkcs7},
    generic_array::GenericArray,
    BlockDecrypt, BlockDecryptMut, KeyInit, KeyIvInit, StreamCipher,
};
use aes::{Aes128, Aes192, Aes256};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Largest ciphertext/plaintext accepted by the decoder.
pub const AES_INPUT_LIMIT: usize = 8 * 1024 * 1024;
const ENCODED_INPUT_LIMIT: usize = 12 * 1024 * 1024;
const KEY_TEXT_LIMIT: usize = 256;

/// Reusable cipher spec (`decrypt` rules store this JSON in `body`).
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AesSpec {
    pub mode: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub iv: String,
    #[serde(default)]
    pub padding: bool,
    #[serde(default)]
    pub key_encoding: String,
    #[serde(default)]
    pub input_encoding: String,
}

/// One decoder request: the spec plus the body to decrypt.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AesInput {
    pub mode: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub iv: String,
    #[serde(default)]
    pub padding: bool,
    #[serde(default)]
    pub key_encoding: String,
    #[serde(default)]
    pub input_encoding: String,
    pub input: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AesOutput {
    /// Plaintext when it is valid UTF-8; `base64` always carries the bytes.
    pub text: Option<String>,
    pub base64: String,
    pub bytes: usize,
    pub sha256: String,
    pub key_bits: u16,
    pub mode: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Cbc,
    Ecb,
    Ctr,
}

impl Mode {
    fn parse(value: &str) -> ApiResult<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "cbc" | "aes-cbc" => Ok(Self::Cbc),
            "ecb" | "aes-ecb" => Ok(Self::Ecb),
            "ctr" | "aes-ctr" => Ok(Self::Ctr),
            _ => Err(ApiError::new(
                "unsupported",
                "AES mode must be cbc, ecb or ctr.",
            )),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Cbc => "cbc",
            Self::Ecb => "ecb",
            Self::Ctr => "ctr",
        }
    }
}

/// A parsed key schedule + mode. `Send + Sync` so `Pipeline` can share it.
pub struct AesCipher {
    mode: Mode,
    key: Vec<u8>,
    iv: [u8; 16],
    padding: bool,
    input_encoding: String,
}

impl AesCipher {
    /// Parse a rule spec (a [`AesSpec`] JSON document without `input`).
    pub fn parse(spec_json: &str) -> ApiResult<Self> {
        if spec_json.len() > 4096 {
            return Err(ApiError::new(
                "validation",
                "AES cipher specs are limited to 4 KiB.",
            ));
        }
        let spec: AesSpec = serde_json::from_str(spec_json).map_err(|_| {
            ApiError::new(
                "validation",
                "AES cipher spec must be JSON with mode, key, iv and encodings.",
            )
        })?;
        Self::from_parts(
            &spec.mode,
            &spec.key,
            &spec.iv,
            spec.padding,
            &spec.key_encoding,
            &spec.input_encoding,
        )
    }

    fn from_parts(
        mode: &str,
        key: &str,
        iv: &str,
        padding: bool,
        key_encoding: &str,
        input_encoding: &str,
    ) -> ApiResult<Self> {
        let mode = Mode::parse(mode)?;
        let key = decode_text(key, key_encoding, "key")?;
        if !matches!(key.len(), 16 | 24 | 32) {
            return Err(ApiError::new(
                "validation",
                "AES key must be 16, 24 or 32 bytes.",
            ));
        }
        let iv = match mode {
            Mode::Ecb => {
                if !iv.trim().is_empty() {
                    let value = decode_text(iv, key_encoding, "IV")?;
                    if value.len() != 16 {
                        return Err(ApiError::new("validation", "AES IV must be 16 bytes."));
                    }
                }
                [0u8; 16]
            }
            Mode::Cbc | Mode::Ctr => {
                let value = decode_text(iv, key_encoding, "IV")?;
                value
                    .try_into()
                    .map_err(|_| ApiError::new("validation", "AES IV must be exactly 16 bytes."))?
            }
        };
        Ok(Self {
            mode,
            key,
            iv,
            padding: padding && mode != Mode::Ctr,
            input_encoding: input_encoding.to_string(),
        })
    }

    pub fn mode(&self) -> &'static str {
        self.mode.name()
    }

    /// Decrypt raw ciphertext bytes. Padding is applied only when requested and
    /// only for CBC/ECB; incorrect PKCS#7 padding is a hard error.
    pub fn decrypt(&self, ciphertext: &[u8]) -> ApiResult<Vec<u8>> {
        if ciphertext.is_empty() {
            return Err(ApiError::new("validation", "AES input is empty."));
        }
        if ciphertext.len() > AES_INPUT_LIMIT {
            return Err(ApiError::new(
                "quota",
                "AES decryption supports ciphertext up to 8 MiB.",
            ));
        }
        if self.mode != Mode::Ctr && ciphertext.len() % 16 != 0 {
            return Err(ApiError::new(
                "validation",
                "CBC/ECB ciphertext must be a multiple of 16 bytes.",
            ));
        }
        if ciphertext.len() % 16 != 0 && self.mode == Mode::Ctr {
            // CTR is a stream mode: any length is valid.
        }

        macro_rules! with_cipher {
            ($ty:ty) => {
                match self.mode {
                    Mode::Cbc => {
                        let mut buffer = ciphertext.to_vec();
                        let plain = cbc::Decryptor::<$ty>::new_from_slices(&self.key, &self.iv)
                            .map_err(|_| {
                                ApiError::new("validation", "AES key or IV length is invalid.")
                            })?;
                        let plain =
                            if self.padding {
                                plain
                                    .decrypt_padded_mut::<Pkcs7>(&mut buffer)
                                    .map_err(|_| {
                                        ApiError::new(
                                            "validation",
                                            "CBC decryption failed (wrong key/IV or padding).",
                                        )
                                    })?
                            } else {
                                plain.decrypt_padded_mut::<NoPadding>(&mut buffer).map_err(
                                    |_| ApiError::new("validation", "CBC decryption failed."),
                                )?
                            };
                        Ok(plain.to_vec())
                    }
                    Mode::Ecb => {
                        let cipher = <$ty>::new_from_slice(&self.key).map_err(|_| {
                            ApiError::new("validation", "AES key length is invalid.")
                        })?;
                        let mut buffer = ciphertext.to_vec();
                        for block in buffer.chunks_exact_mut(16) {
                            let block = GenericArray::from_mut_slice(block);
                            cipher.decrypt_block(block);
                        }
                        if self.padding {
                            unpad_pkcs7(buffer)
                        } else {
                            Ok(buffer)
                        }
                    }
                    Mode::Ctr => {
                        let mut buffer = ciphertext.to_vec();
                        let mut cipher = ctr::Ctr128BE::<$ty>::new_from_slices(&self.key, &self.iv)
                            .map_err(|_| {
                                ApiError::new("validation", "AES key or IV length is invalid.")
                            })?;
                        cipher.apply_keystream(&mut buffer);
                        Ok(buffer)
                    }
                }
            };
        }

        match self.key.len() {
            16 => with_cipher!(Aes128),
            24 => with_cipher!(Aes192),
            32 => with_cipher!(Aes256),
            _ => unreachable!("key length is validated at construction"),
        }
    }

    fn decode_input(&self, encoded: &str) -> ApiResult<Vec<u8>> {
        if encoded.len() > ENCODED_INPUT_LIMIT {
            return Err(ApiError::new(
                "quota",
                "Encoded AES input is limited to 12 MiB.",
            ));
        }
        decode_text(encoded, &self.input_encoding, "input")
    }
}

/// Decode a decoder request end-to-end.
pub fn aes_decrypt(input: AesInput) -> ApiResult<AesOutput> {
    let cipher = AesCipher::from_parts(
        &input.mode,
        &input.key,
        &input.iv,
        input.padding,
        &input.key_encoding,
        &input.input_encoding,
    )?;
    let ciphertext = cipher.decode_input(&input.input)?;
    let plaintext = cipher.decrypt(&ciphertext)?;
    let text = String::from_utf8(plaintext.clone()).ok();
    Ok(AesOutput {
        text,
        bytes: plaintext.len(),
        base64: STANDARD.encode(&plaintext),
        sha256: format!("{:x}", Sha256::digest(&plaintext)),
        key_bits: (cipher.key.len() * 8) as u16,
        mode: cipher.mode().to_string(),
    })
}

fn decode_text(value: &str, encoding: &str, label: &str) -> ApiResult<Vec<u8>> {
    if value.len() > KEY_TEXT_LIMIT && label != "input" {
        return Err(ApiError::new(
            "validation",
            "AES keys and IVs are limited to 256 characters.",
        ));
    }
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    match encoding.trim().to_ascii_lowercase().as_str() {
        "" | "hex" => hex_decode(&compact)
            .ok_or_else(|| ApiError::new("validation", "AES key, IV or input is not valid hex.")),
        "base64" => STANDARD
            .decode(compact.as_bytes())
            .map_err(|_| ApiError::new("validation", "AES key, IV or input is not valid base64.")),
        "utf8" | "text" => Ok(value.as_bytes().to_vec()),
        _ => Err(ApiError::new(
            "validation",
            "Encoding must be hex, base64 or utf8.",
        )),
    }
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if value.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    let raw = value.as_bytes();
    for pair in raw.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes.push((high * 16 + low) as u8);
    }
    Some(bytes)
}

fn unpad_pkcs7(mut data: Vec<u8>) -> ApiResult<Vec<u8>> {
    let Some(&last) = data.last() else {
        return Ok(data);
    };
    let count = last as usize;
    if count == 0
        || count > 16
        || count > data.len()
        || !data[data.len() - count..].iter().all(|byte| *byte == last)
    {
        return Err(ApiError::new(
            "validation",
            "AES plaintext has invalid PKCS#7 padding.",
        ));
    }
    data.truncate(data.len() - count);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncrypt, BlockEncryptMut};

    fn hex(value: &str) -> Vec<u8> {
        hex_decode(value).expect("hex fixture")
    }

    fn cipher(mode: &str, key: &str, iv: &str, padding: bool) -> AesCipher {
        AesCipher::from_parts(mode, key, iv, padding, "hex", "hex").expect("cipher")
    }

    const KEY128: &str = "2b7e151628aed2a6abf7158809cf4f3c";
    const IV: &str = "000102030405060708090a0b0c0d0e0f";
    const PLAIN: &str = "6bc1bee22e409f96e93d7e117393172a\
                         ae2d8a571e03ac9c9eb76fac45af8e51\
                         30c81c46a35ce411e5fbc1191a0a52ef\
                         f69f2445df4f9b17ad2b417be66c3710";

    #[test]
    fn nist_cbc_vector() {
        let cipher = cipher("cbc", KEY128, IV, false);
        let output = cipher
            .decrypt(&hex("7649abac8119b246cee98e9b12e9197d\
                 5086cb9b507219ee95db113a917678b2\
                 73bed6b8e3c1743b7116e69e22229516\
                 3ff1caa1681fac09120eca307586e1a7"))
            .unwrap();
        assert_eq!(output, hex(PLAIN));
    }

    #[test]
    fn nist_ctr_vector() {
        let cipher = cipher("ctr", KEY128, "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff", false);
        let output = cipher
            .decrypt(&hex("874d6191b620e3261bef6864990db6ce\
                 9806f66b7970fdff8617187bb9fffdff\
                 5ae4df3edbd5d35e5b4f09020db03eab\
                 1e031dda2fbe03d1792170a0f3009cee"))
            .unwrap();
        assert_eq!(output, hex(PLAIN));
    }

    #[test]
    fn nist_ecb_vector() {
        let cipher = cipher("ecb", KEY128, "", false);
        let output = cipher
            .decrypt(&hex("3ad77bb40d7a3660a89ecaf32466ef97\
                 f5d3d58503b9699de785895a96fdbaaf\
                 43b1cd7f598ece23881b00e3ed030688\
                 7b0c785e27e8ad3f8223207104725dd4"))
            .unwrap();
        assert_eq!(output, hex(PLAIN));
    }

    #[test]
    fn aes_256_cbc_round_trip_with_padding() {
        let key = "603deb1015ca71be2b73aef0857d7781\
                   1f352c073b6108d72d9810a30914dff4";
        let cipher = cipher("cbc", key, IV, true);
        let mut plain = b"traffic studio decrypt rule".to_vec();
        let length = plain.len();
        let block = 16 - length % 16;
        plain.extend(std::iter::repeat(block as u8).take(block));
        let encrypted = cbc::Encryptor::<Aes256>::new_from_slices(&hex(key), &hex(IV))
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut plain, length)
            .unwrap()
            .to_vec();
        assert_eq!(
            cipher.decrypt(&encrypted).unwrap(),
            b"traffic studio decrypt rule"
        );
    }

    #[test]
    fn invalid_padding_is_rejected() {
        let cipher = cipher("cbc", KEY128, IV, true);
        let error = cipher
            .decrypt(&hex("7649abac8119b246cee98e9b12e9197d\
                 5086cb9b507219ee95db113a917678b2\
                 73bed6b8e3c1743b7116e69e22229516\
                 3ff1caa1681fac09120eca307586e1a7"))
            .unwrap_err();
        assert_eq!(error.code, "validation");
    }

    #[test]
    fn key_iv_and_mode_validation() {
        assert_eq!(
            AesCipher::from_parts("cbc", "abcd", IV, false, "hex", "hex")
                .err()
                .unwrap()
                .code,
            "validation"
        );
        assert_eq!(
            AesCipher::from_parts("cbc", KEY128, "abcd", false, "hex", "hex")
                .err()
                .unwrap()
                .code,
            "validation"
        );
        assert_eq!(
            AesCipher::from_parts("gcm", KEY128, IV, false, "hex", "hex")
                .err()
                .unwrap()
                .code,
            "unsupported"
        );
        assert_eq!(
            cipher("cbc", KEY128, IV, false)
                .decrypt(&[0u8; 17])
                .unwrap_err()
                .code,
            "validation"
        );
        assert_eq!(
            AesCipher::parse("not json").err().unwrap().code,
            "validation"
        );
        assert!(AesCipher::parse(
            r#"{"mode":"cbc","key":"2b7e151628aed2a6abf7158809cf4f3c","iv":"000102030405060708090a0b0c0d0e0f","keyEncoding":"hex"}"#
        )
        .is_ok());
        assert!(AesCipher::parse(r#"{"mode":"cbc","key":"00","extra":true}"#).is_err());
    }

    #[test]
    fn decoder_builds_text_and_metadata() {
        // 16 printable bytes so the decoded preview is valid UTF-8.
        let plain: &[u8] = b"traffic-studio!!";
        let mut block = plain.to_vec();
        Aes128::new_from_slice(&hex(KEY128))
            .unwrap()
            .encrypt_block(GenericArray::from_mut_slice(&mut block));
        let output = aes_decrypt(AesInput {
            mode: "ecb".into(),
            key: KEY128.into(),
            iv: String::new(),
            padding: false,
            key_encoding: "hex".into(),
            input_encoding: "hex".into(),
            input: block.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
        .unwrap();
        assert_eq!(output.bytes, 16);
        assert_eq!(output.key_bits, 128);
        assert_eq!(output.mode, "ecb");
        assert_eq!(output.text.as_deref(), Some("traffic-studio!!"));
        assert_eq!(
            output.sha256,
            format!("{:x}", Sha256::digest(b"traffic-studio!!"))
        );
    }

    #[test]
    fn size_limits_apply() {
        let cipher = cipher("cbc", KEY128, IV, false);
        let oversized = vec![0u8; AES_INPUT_LIMIT + 16];
        assert_eq!(cipher.decrypt(&oversized).unwrap_err().code, "quota");
        assert_eq!(cipher.decrypt(&[]).unwrap_err().code, "validation");
    }
}
