//! AES-128-ECB + PKCS7，以及 iLink 的 aes_key 两种编码解析。

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use base64::Engine as _;

use super::MediaError;

const BLOCK: usize = 16;

/// PKCS7 填充后的密文长度：至少补一个整块。
pub fn padded_size(plain: usize) -> usize {
    (plain + 1).div_ceil(BLOCK) * BLOCK
}

pub fn encrypt_ecb(plain: &[u8], key: &[u8; 16]) -> Result<Vec<u8>, MediaError> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut buf = plain.to_vec();
    let pad = BLOCK - plain.len() % BLOCK;
    buf.resize(plain.len() + pad, pad as u8);
    for block in buf.as_chunks_mut::<BLOCK>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
    }
    Ok(buf)
}

pub fn decrypt_ecb(cipher_text: &[u8], key: &[u8; 16]) -> Result<Vec<u8>, MediaError> {
    if cipher_text.is_empty() || !cipher_text.len().is_multiple_of(BLOCK) {
        return Err(MediaError::Crypto(format!(
            "密文长度 {} 不是 {} 的正整数倍",
            cipher_text.len(),
            BLOCK
        )));
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut buf = cipher_text.to_vec();
    for block in buf.as_chunks_mut::<BLOCK>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
    }
    let pad = *buf.last().expect("密文非空") as usize;
    if pad == 0 || pad > BLOCK || !buf[buf.len() - pad..].iter().all(|b| *b as usize == pad) {
        return Err(MediaError::Crypto(format!("PKCS7 填充非法：末字节 {pad}")));
    }
    buf.truncate(buf.len() - pad);
    Ok(buf)
}

/// base64 解码后是 16 原始字节（图片），或 32 位 hex 文本（文件/语音/视频）。
pub fn parse_aes_key(base64_key: &str) -> Result<[u8; 16], MediaError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(base64_key)
        .map_err(|e| MediaError::AesKey(format!("base64 解码失败：{e}")))?;
    match decoded.len() {
        16 => Ok(<[u8; 16]>::try_from(decoded.as_slice()).expect("长度已检查")),
        32 if decoded.iter().all(u8::is_ascii_hexdigit) => {
            let text = std::str::from_utf8(&decoded).expect("hex 字符必为 ASCII");
            let mut key = [0u8; 16];
            for (i, slot) in key.iter_mut().enumerate() {
                *slot = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)
                    .map_err(|e| MediaError::AesKey(format!("hex 解码失败：{e}")))?;
            }
            Ok(key)
        }
        n => Err(MediaError::AesKey(format!(
            "解码后 {n} 字节，期望 16 原始字节或 32 位 hex 文本"
        ))),
    }
}

/// 32 位 hex 文本 ⇒ 16 字节密钥（图片 `image_item.aeskey` 的原生编码）。
pub fn parse_hex_key(hex: &str) -> Result<[u8; 16], MediaError> {
    let hex = hex.trim();
    if hex.len() != 32 {
        return Err(MediaError::AesKey(format!(
            "hex 长度 {}，期望 32 个字符",
            hex.len()
        )));
    }
    let mut key = [0u8; 16];
    for (i, slot) in key.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|e| MediaError::AesKey(format!("hex 解码失败：{e}")))?;
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as B64;

    const KEY: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn padded_size_matches_reference() {
        assert_eq!(padded_size(0), 16);
        assert_eq!(padded_size(1), 16);
        assert_eq!(padded_size(15), 16);
        assert_eq!(padded_size(16), 32);
        assert_eq!(padded_size(17), 32);
        assert_eq!(padded_size(1000), 1008);
    }

    #[test]
    fn parse_aes_key_accepts_raw_16_bytes() {
        let encoded = B64.encode(KEY);
        assert_eq!(parse_aes_key(&encoded).unwrap(), KEY);
    }

    #[test]
    fn parse_aes_key_accepts_hex_string() {
        let encoded = B64.encode(hex(&KEY));
        assert_eq!(parse_aes_key(&encoded).unwrap(), KEY);
    }

    #[test]
    fn parse_aes_key_rejects_bad_length() {
        let err = parse_aes_key(&B64.encode([0u8; 15])).unwrap_err();
        assert!(
            matches!(err, MediaError::AesKey(ref m) if m.contains("15")),
            "{err}"
        );
    }

    #[test]
    fn parse_aes_key_rejects_non_hex_32() {
        let err = parse_aes_key(&B64.encode([b'z'; 32])).unwrap_err();
        assert!(matches!(err, MediaError::AesKey(_)), "{err}");
    }

    #[test]
    fn roundtrip_empty() {
        let cipher = encrypt_ecb(&[], &KEY).unwrap();
        assert_eq!(cipher.len(), padded_size(0));
        assert_eq!(decrypt_ecb(&cipher, &KEY).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn roundtrip_exact_block() {
        let plain = [7u8; 16];
        let cipher = encrypt_ecb(&plain, &KEY).unwrap();
        assert_eq!(cipher.len(), padded_size(plain.len()));
        assert_eq!(decrypt_ecb(&cipher, &KEY).unwrap(), plain.to_vec());
    }

    #[test]
    fn roundtrip_cross_block() {
        let plain: Vec<u8> = (0..100u8).collect();
        let cipher = encrypt_ecb(&plain, &KEY).unwrap();
        assert_eq!(cipher.len(), padded_size(plain.len()));
        assert_eq!(decrypt_ecb(&cipher, &KEY).unwrap(), plain);
    }

    #[test]
    fn decrypt_rejects_corrupt() {
        let plain: Vec<u8> = (0..100u8).collect();
        let mut cipher = encrypt_ecb(&plain, &KEY).unwrap();
        let last = cipher.len() - 1;
        cipher[last] ^= 0xff;
        assert!(matches!(
            decrypt_ecb(&cipher, &KEY),
            Err(MediaError::Crypto(_))
        ));
        // 截断与空输入同样不得 panic
        assert!(matches!(
            decrypt_ecb(&cipher[..15], &KEY),
            Err(MediaError::Crypto(_))
        ));
        assert!(matches!(decrypt_ecb(&[], &KEY), Err(MediaError::Crypto(_))));
    }

    #[test]
    fn parse_hex_key_roundtrip() {
        assert_eq!(parse_hex_key(&hex(&KEY)).unwrap(), KEY);
        assert_eq!(parse_hex_key(&hex(&KEY).to_uppercase()).unwrap(), KEY);
        assert_eq!(
            parse_hex_key("000102030405060708090a0b0c0d0e0f").unwrap(),
            [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
    }

    #[test]
    fn parse_hex_key_rejects_bad_input() {
        for bad in ["", "00", &hex(&KEY)[..30], &format!("{}00", hex(&KEY))] {
            let err = parse_hex_key(bad).unwrap_err();
            assert!(matches!(err, MediaError::AesKey(_)), "{bad:?}: {err}");
        }
        for bad in [&"zz".repeat(16), &"0g".repeat(16)] {
            let err = parse_hex_key(bad).unwrap_err();
            assert!(matches!(err, MediaError::AesKey(_)), "{bad:?}: {err}");
        }
    }

    #[test]
    fn two_key_encodings_agree() {
        let raw = parse_aes_key(&B64.encode(KEY)).unwrap();
        let via_hex = parse_aes_key(&B64.encode(hex(&KEY))).unwrap();
        assert_eq!(raw, via_hex);
    }
}
