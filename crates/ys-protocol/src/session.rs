//! 会话目录条目的纯数据类型：只从会话文件首行（4 KiB 封顶）得出，不含消息体。

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// 会话目录中的一个条目。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    /// 最近活动时间。用 `SystemTime` 而非裸 `u64`：类型自证、无需约定单位。
    pub mtime: SystemTime,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use serde::{Deserialize, Serialize};

    use super::SessionSummary;

    /// 通用断言：值 → JSON → 值，必须与原值相等；顺带记录 JSON 形态。
    fn assert_roundtrip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(*value, back, "roundtrip 不一致，json = {json}");
    }

    fn sample_summary() -> SessionSummary {
        SessionSummary {
            id: "2026-10-10-abc123".into(),
            path: PathBuf::from("/tmp/sessions/2026-10-10-abc123.jsonl"),
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000),
            title: "修复 UTF-8 边界".into(),
        }
    }

    /// `mtime` 必须经 JSON 往返 —— `#[serde(skip)]` 会静默丢掉它（且裸 `skip` 对 `SystemTime` 是编译错）。
    #[test]
    fn test_session_summary_roundtrip_pathbuf_and_mtime() {
        assert_roundtrip(&sample_summary());
    }
}
