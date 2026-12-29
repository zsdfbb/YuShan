//! 子进程输出的字节 → 文本：unix 一律 UTF-8（宽松，与改动前逐字相同），Windows 先 UTF-8 严格、失败再按 GBK 解。

/// Windows：`cmd /C` 按 OEM 代码页（中文机器 936/GBK）输出字节，直接 `from_utf8_lossy` 会把每段中文变成替换字符。
#[cfg(windows)]
pub fn decode_output(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    // `encoding_rs::GBK` 是 WHATWG 的 GBK（含 GB18030 超集），覆盖 936 代码页。
    encoding_rs::GBK.decode(bytes).0.into_owned()
}

/// unix：与改动前的 `String::from_utf8_lossy` 同义。
#[cfg(not(windows))]
pub fn decode_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 同 [`decode_output`]，但 unix 借出（能严格 UTF-8 时不复制）。
#[cfg(windows)]
pub fn decode_output_borrowed(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(encoding_rs::GBK.decode(bytes).0.into_owned())
}

#[cfg(not(windows))]
pub fn decode_output_borrowed(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_utf8_passes_through() {
        assert_eq!(decode_output("中文 abc".as_bytes()), "中文 abc");
    }

    #[test]
    fn empty_is_empty() {
        assert_eq!(decode_output(b""), "");
    }

    /// GBK 字节（`中文` = D6 D0 CE C4）在 Windows 上要解对，在 unix 上宽松解码也不许 panic。
    #[test]
    fn gbk_bytes_do_not_panic() {
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4];
        let text = decode_output(&gbk);
        assert!(!text.is_empty());
        #[cfg(windows)]
        assert_eq!(text, "中文");
    }
}
