//! 落盘与清理：文件名 `<slug>-<16hex>.md`，hash 取**重定向后最终 URL** 的 FNV-1a 64（跨工具链/机器稳定，同一 URL 恒落同一文件）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use reqwest::Url;

/// `slug` 的字符上限（截断后）。
const SLUG_MAX: usize = 40;

/// `hash` 的 hex 位数（FNV-1a 64 位 = 8 字节 = 16 个 hex 字符）。
const HASH_HEX_LEN: usize = 16;

/// 落盘文件扩展名（**含点**）。也是 [`sweep`] 的识别依据之一。
const SUFFIX: &str = ".md";

/// slug 洗不出任何字符时的兜底 —— 保证文件名与 [`sweep`] 的模式始终匹配。
const SLUG_FALLBACK: &str = "page";

/// 一次 [`sweep`] 的结果；只报「做了什么」，不报错误（best-effort）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepStats {
    /// 名字匹配本工具模式、且被看过 `mtime` 的普通文件数。
    pub scanned: usize,
    /// 实际删掉的文件数。
    pub removed: usize,
    /// 删掉文件的原大小之和（仅供提示文案参考）。
    pub bytes_freed: u64,
}

/// 把 `content` 原子写到 `<dir>/<slug>-<16hex>.md`（唯一 tmp + `rename`）：`final_url` 必须是重定向后最终 URL，与 hash、slug、文件里 `Source:` 行同源。
pub async fn write_fetched(dir: &Path, final_url: &str, content: &str) -> std::io::Result<PathBuf> {
    tokio::fs::create_dir_all(dir).await?;

    let name = fetched_file_name(final_url);
    let target = dir.join(&name);
    let tmp = unique_tmp_path(dir, &name);

    if let Err(e) = tokio::fs::write(&tmp, content).await {
        // tmp 可能已经建出来了一半：best-effort 清掉，别给目录留垃圾。
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&tmp, &target).await {
        // 同上：rename 失败时 tmp 还在（比如跨设备挂载），同样别留垃圾。
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }

    Ok(target)
}

/// 非递归删本工具命名模式的普通文件（不 follow 符号链接）且 `mtime < now - max_age`；IO 错误全静默，阈值下溢时一个都不删。
pub fn sweep(dir: &Path, max_age: Duration) -> SweepStats {
    let mut stats = SweepStats::default();

    let Some(cutoff) = SystemTime::now().checked_sub(max_age) else {
        return stats;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return stats;
    };

    for entry in entries.flatten() {
        // 取不到类型就跳过（单项的 IO 失败不该中断整个清扫）。
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // `file_type()` 不 follow 符号链接 → 这里同时排除了目录与符号链接。
        if !file_type.is_file() {
            continue;
        }

        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_fetched_name(name) {
            continue;
        }
        stats.scanned += 1;

        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if mtime >= cutoff {
            continue;
        }

        if std::fs::remove_file(entry.path()).is_ok() {
            stats.removed += 1;
            stats.bytes_freed += meta.len();
        }
    }

    stats
}

/// `<slug>-<16hex>.md` 是文件名的唯一定义，[`write_fetched`] 与 [`is_fetched_name`] 必须同时改。
pub fn fetched_file_name(final_url: &str) -> String {
    format!(
        "{}-{:016x}{SUFFIX}",
        slug_of(final_url),
        fnv1a64(final_url.as_bytes())
    )
}

/// URL 路径末个**非空**片段（无则 host）清洗成 `[a-z0-9-]`；解析失败退化为整串清洗，绝不 panic、不产空 slug。
fn slug_of(url: &str) -> String {
    let raw = match Url::parse(url) {
        Ok(parsed) => {
            // 空段必须在 `next_back()` 之前滤掉，否则 `/a/b/` 会误退回 host。
            let last = parsed
                .path_segments()
                .and_then(|segs| segs.rev().find(|s| !s.is_empty()))
                .map(str::to_owned);
            last.unwrap_or_else(|| parsed.host_str().unwrap_or_default().to_owned())
        }
        Err(_) => url.to_owned(),
    };

    let slug = sanitize_slug(&raw);
    if slug.is_empty() {
        SLUG_FALLBACK.to_owned()
    } else {
        slug
    }
}

/// 清洗到 `[a-z0-9-]`：连续非法字符折叠成单个 `-`（不粘连、不产长串），截 [`SLUG_MAX`]。
fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(SLUG_MAX));
    let mut pending_dash = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(ch.to_ascii_lowercase());
            if out.len() >= SLUG_MAX {
                break;
            }
        } else {
            // 非字母数字（含非 ASCII、`.`、`%`、`_`…）：先记下，等下一个字母数字再落。
            pending_dash = true;
        }
    }

    out
}

/// FNV-1a 64 位。**手写**（不是 `DefaultHasher`）的理由见模块文档。
fn fnv1a64(bytes: &[u8]) -> u64 {
    /// FNV 规范的 offset basis（64 位）。
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    /// FNV 规范的 prime（64 位）。
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// 唯一 tmp 路径：`<name>.<pid>.<进程内原子序号>.tmp`（模块文档的「原子写」）。
fn unique_tmp_path(dir: &Path, name: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{name}.{}.{seq}.tmp", std::process::id()))
}

/// 是否匹配 `<slug>-<16hex>.md`（[`sweep`] 的唯一识别依据）；从右切，slug 本身可含 `-`。
fn is_fetched_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(SUFFIX) else {
        return false;
    };
    let Some((slug, hash)) = stem.rsplit_once('-') else {
        return false;
    };

    // hash：恰好 16 位、全小写 hex（大写是我们不会产出的形状）。
    if hash.len() != HASH_HEX_LEN
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }

    // slug：非空、不超长、全部落在 [a-z0-9-]。
    !slug.is_empty()
        && slug.len() <= SLUG_MAX
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
