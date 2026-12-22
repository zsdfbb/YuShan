//! `Quota`：按后端的月度配额与 429 冷却（定时钟由调用方传入，锁不跨 `.await`，JSON 持久化）。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::Kind;

/// 429 无 `Retry-After` 时的缺省冷却秒数。
pub const DEFAULT_COOLDOWN_SECS: u64 = 60;
/// 单次冷却的硬上限（`Retry-After` 再大也封顶）。
pub const MAX_COOLDOWN_SECS: u64 = 3600;

/// 三家后端的固定槽位（顺序即本模块的下标；不做 `HashMap<Kind, _>`，因为 `Kind` 无 `Hash`）。
const KINDS: [Kind; 3] = [Kind::Tavily, Kind::Deepseek, Kind::Yuanbao];

/// 一个后端的月度用量与冷却截止（`month` 为 `年*100+月`，UTC）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Entry {
    /// 本条目所属的 UTC 自然月（`0` = 尚未归一，读到即按当月初始化）。
    pub month: u32,
    /// 本月已发出的请求数（发出即计）。
    pub used: u32,
    /// 冷却截止（unix 秒；`0` = 未冷却）。
    pub cooldown_until: u64,
}

/// 一次「这家现在能不能打」的判定（纯读，不计数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// 可打。
    Allow,
    /// 本月额度已耗尽。
    Exhausted { used: u32, limit: u32, month: u32 },
    /// 仍在 429 冷却中。
    Cooling { until: u64 },
}

/// 一次尝试的结果中会影响配额/冷却的那一类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// 上游 429（可带 `Retry-After` 秒数）。
    RateLimited { retry_after: Option<u64> },
    /// 其它终局（不改冷却）。
    Other,
}

/// `/status` 用的一行快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaRow {
    pub kind: Kind,
    pub used: u32,
    pub month: u32,
}

/// 按后端记账的配额账本；`Clone` 共享（外层是 `Arc`），`path = None` 时只在内存里。
#[derive(Debug)]
pub struct Quota {
    entries: Mutex<[Entry; 3]>,
    path: Option<PathBuf>,
}

impl Quota {
    /// 纯内存账本（测试 / `WebConfig::from_config` 的默认构造）。
    pub fn new() -> Self {
        Self {
            entries: Mutex::new([Entry::default(); 3]),
            path: None,
        }
    }

    /// 从盘上读回一份账本（坏文件 / 缺键 ⇒ 当空账，不阻断）。
    pub fn load(path: PathBuf) -> Self {
        let entries = read_entries(&path).unwrap_or([Entry::default(); 3]);
        Self {
            entries: Mutex::new(entries),
            path: Some(path),
        }
    }

    /// 盘上路径（`None` = 不持久化）。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 判定某家当前能不能打（惰性跨月归零，不计数）。
    pub fn verdict(&self, kind: Kind, cap: Option<u32>, now: u64) -> Verdict {
        let current = month_of(now);
        let mut entries = self.lock();
        let e = normalize(&mut entries[slot(kind)], current);
        if e.cooldown_until > now {
            return Verdict::Cooling {
                until: e.cooldown_until,
            };
        }
        match cap {
            Some(limit) if e.used >= limit => Verdict::Exhausted {
                used: e.used,
                limit,
                month: e.month,
            },
            _ => Verdict::Allow,
        }
    }

    /// 原子重检 + 记一次（发出即计）：`false` = 额度已满（并发抢最后一名额时不超发）。
    pub fn reserve(&self, kind: Kind, cap: Option<u32>, now: u64) -> bool {
        let current = month_of(now);
        let mut entries = self.lock();
        let e = normalize(&mut entries[slot(kind)], current);
        if e.cooldown_until > now {
            return false;
        }
        if let Some(limit) = cap
            && e.used >= limit
        {
            return false;
        }
        e.used = e.used.saturating_add(1);
        true
    }

    /// 记一次尝试的结果：429 ⇒ 写冷却截止（`min(retry_after ?? 60, 3600)`）。
    pub fn settle(&self, kind: Kind, outcome: AttemptOutcome, now: u64) {
        let AttemptOutcome::RateLimited { retry_after } = outcome else {
            return;
        };
        let wait = retry_after
            .unwrap_or(DEFAULT_COOLDOWN_SECS)
            .min(MAX_COOLDOWN_SECS);
        let current = month_of(now);
        let mut entries = self.lock();
        let e = normalize(&mut entries[slot(kind)], current);
        e.cooldown_until = now.saturating_add(wait);
    }

    /// 换 key 归零：`used = 0`、`cooldown_until = 0`（`month` 归 0，下次读到时惰性归一）。
    pub fn reset(&self, kind: Kind) {
        let mut entries = self.lock();
        entries[slot(kind)] = Entry::default();
    }

    /// 全部家的用量快照（已按 `now` 归一月窗）。
    pub fn snapshot(&self, now: u64) -> Vec<QuotaRow> {
        let current = month_of(now);
        let mut entries = self.lock();
        KINDS
            .iter()
            .map(|&kind| {
                let e = normalize(&mut entries[slot(kind)], current);
                QuotaRow {
                    kind,
                    used: e.used,
                    month: e.month,
                }
            })
            .collect()
    }

    /// 原子写回盘上（`path = None` ⇒ `Ok(())`）；失败只返回 `Err`，由调用方决定去向。
    pub fn persist(&self) -> Result<(), String> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let body = {
            let entries = self.lock();
            render_json(&entries)
        };
        write_atomic(&path, &body)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, [Entry; 3]> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self::new()
    }
}

/// `Kind` → 定长数组下标（穷尽 `match`：加一家漏改是编译错误）。
fn slot(kind: Kind) -> usize {
    match kind {
        Kind::Tavily => 0,
        Kind::Deepseek => 1,
        Kind::Yuanbao => 2,
    }
}

/// 跨月惰性归零：`month != 当月` ⇒ 重置 `month` 与 `used`（冷却不随月清）。
fn normalize(e: &mut Entry, current: u32) -> &mut Entry {
    if e.month != current {
        e.month = current;
        e.used = 0;
    }
    e
}

/// 当前 unix 秒（调用方取一次传下去；测试传常量）。
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `unix_secs` → UTC 自然月 `年*100+月`（Howard Hinnant `civil_from_days` 的纯整数算法）。
pub fn month_of(unix_secs: u64) -> u32 {
    // 钳制到 `9999-12-31` 以内：极端大值不许把 `days` 溢出成负数。
    let secs = unix_secs.min(253_402_300_799);
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year * 100 + month as i64) as u32
}

/// `202610` → `"2026-10"`（模型可见理由里的月标注）。
pub fn month_label(month: u32) -> String {
    format!("{:04}-{:02}", month / 100, month % 100)
}

/// `Retry-After` 头取值 → 非负整数秒；HTTP-date 形态或非法值一律 `None`。
pub fn parse_retry_after(raw: Option<&str>) -> Option<u64> {
    let raw = raw?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

// ---------- 持久化（JSON，0600 原子写） ----------

/// 把内存账本序列化成盘上 JSON 形态。
fn render_json(entries: &[Entry; 3]) -> String {
    let mut backends = serde_json::Map::new();
    for &kind in &KINDS {
        let e = &entries[slot(kind)];
        backends.insert(
            crate::backends::kind_slug(kind).to_string(),
            json!({ "month": e.month, "used": e.used, "cooldown_until": e.cooldown_until }),
        );
    }
    serde_json::to_string_pretty(&json!({ "version": 1, "backends": backends }))
        .unwrap_or_else(|_| "{}".to_string())
}

/// 读盘：文件缺失 / JSON 坏 / 字段类型不对 ⇒ `None` 或该项取默认值（绝不 panic）。
fn read_entries(path: &Path) -> Option<[Entry; 3]> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let backends = value.get("backends")?.as_object()?;
    let mut out = [Entry::default(); 3];
    for &kind in &KINDS {
        let Some(item) = backends.get(crate::backends::kind_slug(kind)) else {
            continue;
        };
        out[slot(kind)] = Entry {
            month: item.get("month").and_then(Value::as_u64).unwrap_or(0) as u32,
            used: item.get("used").and_then(Value::as_u64).unwrap_or(0) as u32,
            cooldown_until: item
                .get("cooldown_until")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        };
    }
    Some(out)
}

/// 临时文件 + rename 原子写，0600（同目录 tmp 保证同文件系统）。
fn write_atomic(path: &Path, body: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("quota.json");
    // tmp 名带 pid + 进程内序号：并发 `persist` 撞名会互删对方文件（同仓先例 `store.rs`）。
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!("{name}.tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, body).map_err(|e| format!("write tmp: {e}"))?;
    // 权限在 rename **之前**设好：rename 保留 inode 权限，之后无需再 chmod（少一次失败面）。
    restrict(&tmp)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename: {e}")
    })
}

#[cfg(unix)]
fn restrict(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod: {e}"))
}

#[cfg(not(unix))]
fn restrict(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_quota_{tag}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("websearch-quota.json")
    }

    /// M1：UTC 月窗边界与闰年（纯整数，无时区依赖）。
    #[test]
    fn month_of_handles_boundaries_and_leap_year() {
        assert_eq!(month_of(0), 197001);
        // 2025-12-31T23:59:59Z → 202512；+1s → 202601。
        assert_eq!(month_of(1_767_225_599), 202512);
        assert_eq!(month_of(1_767_225_600), 202601);
        // 2024-02-29T12:00:00Z 是闰日，仍落 202402。
        assert_eq!(month_of(1_709_208_000), 202402);
        assert_eq!(month_label(202610), "2026-10");
    }

    /// M2：verdict 三态 —— Allow / Exhausted（`used >= cap`）/ Cooling。
    #[test]
    fn verdict_reports_three_states() {
        let now = 1_767_225_600; // 2026-01
        let q = Quota::new();
        assert_eq!(q.verdict(Kind::Tavily, Some(2), now), Verdict::Allow);
        assert!(q.reserve(Kind::Tavily, Some(2), now));
        assert!(q.reserve(Kind::Tavily, Some(2), now));
        assert_eq!(
            q.verdict(Kind::Tavily, Some(2), now),
            Verdict::Exhausted {
                used: 2,
                limit: 2,
                month: 202601
            }
        );
        // cap=None（不限）永远 Allow。
        assert_eq!(q.verdict(Kind::Deepseek, None, now), Verdict::Allow);
        // 冷却优先于额度。
        q.settle(
            Kind::Tavily,
            AttemptOutcome::RateLimited { retry_after: None },
            now,
        );
        assert_eq!(
            q.verdict(Kind::Tavily, Some(2), now),
            Verdict::Cooling {
                until: now + DEFAULT_COOLDOWN_SECS
            }
        );
    }

    /// M4：reserve 原子重检 —— 并发抢最后一名额不超发。
    #[test]
    fn reserve_never_exceeds_limit() {
        let now = 1_767_225_600;
        let q = std::sync::Arc::new(Quota::new());
        let mut ok = 0u32;
        for _ in 0..8 {
            let q = q.clone();
            let handle = std::thread::spawn(move || {
                (0..25)
                    .filter(|_| q.reserve(Kind::Tavily, Some(100), now))
                    .count() as u32
            });
            ok += handle.join().unwrap();
        }
        assert_eq!(ok, 100, "并发下恰好放行上限次（不多也不少）");
        assert_eq!(
            q.snapshot(now)
                .iter()
                .find(|r| r.kind == Kind::Tavily)
                .unwrap()
                .used,
            100
        );
        assert!(!q.reserve(Kind::Tavily, Some(100), now), "名额已满后拒绝");
    }

    /// M5：429 冷却时长 —— 缺省 60s、`Retry-After` 生效、封顶 3600s。
    #[test]
    fn settle_writes_cooldown_with_cap() {
        let now = 1_767_225_600;
        let q = Quota::new();
        q.settle(
            Kind::Tavily,
            AttemptOutcome::RateLimited { retry_after: None },
            now,
        );
        assert!(matches!(
            q.verdict(Kind::Tavily, None, now),
            Verdict::Cooling { until } if until == now + 60
        ));
        q.settle(
            Kind::Deepseek,
            AttemptOutcome::RateLimited {
                retry_after: Some(999_999),
            },
            now,
        );
        assert!(matches!(
            q.verdict(Kind::Deepseek, None, now),
            Verdict::Cooling { until } if until == now + MAX_COOLDOWN_SECS
        ));
        // 冷却到期后恢复。
        assert_eq!(
            q.verdict(Kind::Tavily, None, now + DEFAULT_COOLDOWN_SECS),
            Verdict::Allow
        );
        // Other 不改冷却：把未冷却的一家记成 Other 后仍不冷却。
        let fresh = Quota::new();
        fresh.settle(Kind::Tavily, AttemptOutcome::Other, now);
        assert_eq!(fresh.verdict(Kind::Tavily, None, now), Verdict::Allow);
    }

    /// M1/M4：跨月惰性归零 —— 上月用满，本月从 0 开始（冷却保留）。
    #[test]
    fn month_rollover_resets_used_but_keeps_cooldown() {
        let old = 1_767_225_599; // 2025-12
        let new = 1_767_225_600; // 2026-01
        let q = Quota::new();
        assert!(q.reserve(Kind::Tavily, Some(1), old));
        assert_eq!(
            q.verdict(Kind::Tavily, Some(1), old),
            Verdict::Exhausted {
                used: 1,
                limit: 1,
                month: 202512
            }
        );
        q.settle(
            Kind::Yuanbao,
            AttemptOutcome::RateLimited {
                retry_after: Some(100),
            },
            old,
        );
        assert_eq!(q.verdict(Kind::Tavily, Some(1), new), Verdict::Allow);
        assert!(matches!(
            q.verdict(Kind::Yuanbao, None, new),
            Verdict::Cooling { .. }
        ));
    }

    /// M13 核心：reset 把 used 与冷却清掉。
    #[test]
    fn reset_clears_used_and_cooldown() {
        let now = 1_767_225_600;
        let q = Quota::new();
        assert!(q.reserve(Kind::Tavily, Some(1), now));
        q.settle(
            Kind::Tavily,
            AttemptOutcome::RateLimited {
                retry_after: Some(30),
            },
            now,
        );
        q.reset(Kind::Tavily);
        assert_eq!(q.verdict(Kind::Tavily, Some(1), now), Verdict::Allow);
        let row = q
            .snapshot(now)
            .into_iter()
            .find(|r| r.kind == Kind::Tavily)
            .unwrap();
        assert_eq!(row.used, 0);
    }

    /// M6：持久化往返 —— 写盘 → 新句柄读回同值；0600；坏 JSON 当空账。
    #[test]
    fn persist_roundtrip_and_bad_file_is_empty() {
        let path = tmp_path("roundtrip");
        let now = 1_767_225_600;
        let q = Quota::load(path.clone());
        assert!(q.reserve(Kind::Tavily, Some(10), now));
        q.settle(
            Kind::Yuanbao,
            AttemptOutcome::RateLimited {
                retry_after: Some(120),
            },
            now,
        );
        q.persist().expect("persist");

        let back = Quota::load(path.clone());
        let rows = back.snapshot(now);
        let tavily = rows.iter().find(|r| r.kind == Kind::Tavily).unwrap();
        assert_eq!(tavily.used, 1, "used 必须落盘并读回");
        assert_eq!(
            back.verdict(Kind::Yuanbao, None, now),
            Verdict::Cooling { until: now + 120 },
            "冷却必须落盘并读回"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "落盘文件应 0600");
        }

        // 坏 JSON ⇒ 空账，不 panic。
        std::fs::write(&path, b"not json").unwrap();
        let broken = Quota::load(path.clone());
        assert_eq!(
            broken.snapshot(now).iter().map(|r| r.used).sum::<u32>(),
            0,
            "坏文件必须当空账"
        );
        // 缺文件同样空账。
        let missing = Quota::load(path.with_file_name("nope.json"));
        assert_eq!(missing.snapshot(now).iter().map(|r| r.used).sum::<u32>(), 0);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// M5：`parse_retry_after` 只认非负整数秒；HTTP-date / 负数 / 空白 ⇒ None。
    #[test]
    fn parse_retry_after_only_accepts_integer_seconds() {
        assert_eq!(parse_retry_after(Some("120")), Some(120));
        assert_eq!(parse_retry_after(Some(" 0 ")), Some(0));
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            None
        );
        assert_eq!(parse_retry_after(Some("-5")), None);
        assert_eq!(parse_retry_after(Some("")), None);
        assert_eq!(parse_retry_after(None), None);
    }

    /// 快照顺序与 `KINDS` 一致、三个后端都在。
    #[test]
    fn snapshot_lists_all_three_in_fixed_order() {
        let q = Quota::new();
        let kinds: Vec<Kind> = q
            .snapshot(1_767_225_600)
            .into_iter()
            .map(|r| r.kind)
            .collect();
        assert_eq!(kinds, KINDS.to_vec());
    }
}
