//! 同形工具调用批检测：回合内连续相同的工具调用序列到阈值即命中，供循环跳过该批并给下一轮补提醒。

use serde_json::Value;

/// 一批工具调用的签名：按序拼「工具名 + 规范化参数 JSON」，同参必同串；空批返回 `None`。
pub fn batch_signature(calls: &[(&str, &Value)]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    let mut sig = String::new();
    for (name, args) in calls {
        sig.push_str(name);
        sig.push('\u{1}');
        sig.push_str(&args.to_string());
        sig.push('\u{2}');
    }
    Some(sig)
}

/// 回合内连续同形批的账务；`threshold == 0` = 关闭（默认，老调用方逐字节不变）。
pub struct RepeatTracker {
    threshold: usize,
    /// 上一批的签名（`None` = 上一轮无工具调用或尚未观测）。
    last: Option<String>,
    /// 当前同形连串的长度（含首轮）。
    consecutive: usize,
    /// 当前连串已发过提醒 —— 同一连串只提醒一次，跳过与回喂提示此后照常。
    nudged: bool,
    /// 下一轮请求待发一条提醒（`take_nudge` 取走）。
    nudge: bool,
}

impl RepeatTracker {
    pub fn new(threshold: usize) -> Self {
        Self {
            threshold,
            last: None,
            consecutive: 0,
            nudged: false,
            nudge: false,
        }
    }

    /// 观测一批签名并返回该批是否命中（命中 ⇒ 调用方跳过执行）。连续同形未到阈值前照常放行。
    pub fn observe(&mut self, signature: Option<String>) -> bool {
        if self.threshold == 0 {
            return false;
        }
        let Some(sig) = signature else {
            self.reset_streak();
            return false;
        };
        if self.last.as_deref() == Some(sig.as_str()) {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.reset_streak();
            self.last = Some(sig);
            self.consecutive = 1;
        }
        if self.consecutive < self.threshold {
            return false;
        }
        if !self.nudged {
            self.nudged = true;
            self.nudge = true;
        }
        true
    }

    /// 取走待发提醒的阈值（`None` = 本轮不注入）；触发后阈值不变（同 narration，不翻倍）。
    pub fn take_nudge(&mut self) -> Option<usize> {
        if self.nudge {
            self.nudge = false;
            Some(self.threshold)
        } else {
            None
        }
    }

    /// 无工具调用的轮（空批）重建连串：不把隔轮的同形批拼成连串。
    pub fn reset(&mut self) {
        self.reset_streak();
    }

    /// 换串或空批：连同 `nudged` 一起归零，下一串同形到阈值会再提醒一次。
    fn reset_streak(&mut self) {
        self.last = None;
        self.consecutive = 0;
        self.nudged = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sig(name: &str, args: Value) -> Option<String> {
        batch_signature(&[(name, &args)])
    }

    /// 键序不同的同一参数（JSON 对象解析后键序由 Map 决定）⇒ 签名相同；不同名字或参数 ⇒ 不同签名。
    #[test]
    fn signature_is_key_order_insensitive_and_arg_sensitive() {
        let a: Value = serde_json::from_str(r#"{"path":"x","limit":10}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"limit":10,"path":"x"}"#).unwrap();
        assert_eq!(sig("read", a), sig("read", b), "同参不同键序必须同签名");
        assert_ne!(
            sig("read", json!({"path": "x"})),
            sig("read", json!({"path": "y"})),
            "同名不同参数不得算同形"
        );
        assert_ne!(
            sig("read", json!({"path": "x"})),
            sig("grep", json!({"path": "x"})),
            "不同工具名不得算同形"
        );
        assert!(
            batch_signature(&[]).is_none(),
            "无工具调用没有签名（清零用）"
        );
    }

    /// 阈值 3：前两批放行，第 3 批起命中且持续命中；换签名后重新起算。
    #[test]
    fn tracker_hits_at_threshold_and_keeps_skipping_until_signature_changes() {
        let mut t = RepeatTracker::new(3);
        let a = sig("read", json!({"path": "x"}));
        assert!(!t.observe(a.clone()), "第 1 批放行");
        assert!(!t.observe(a.clone()), "第 2 批放行");
        assert!(t.observe(a.clone()), "第 3 批命中");
        assert_eq!(t.take_nudge(), Some(3), "命中即待发提醒并报阈值");
        assert_eq!(t.take_nudge(), None, "提醒只能被取走一次");
        assert!(t.observe(a.clone()), "仍同形 ⇒ 继续跳过");
        assert_eq!(t.take_nudge(), None, "同一连串只提醒一次");

        let b = sig("read", json!({"path": "y"}));
        assert!(!t.observe(b.clone()), "换参数即重新起算");
        assert!(!t.observe(b.clone()));
        assert!(t.observe(b), "新连串到阈值再次命中");
        assert_eq!(t.take_nudge(), Some(3), "新连串再提醒一次");
    }

    /// 空批（无工具调用）重建连串：不会隔一轮把不相邻的同形批拼成连串。
    #[test]
    fn tracker_empty_batch_resets_streak() {
        let mut t = RepeatTracker::new(3);
        let a = sig("read", json!({"path": "x"}));
        assert!(!t.observe(a.clone()));
        assert!(!t.observe(a.clone()));
        assert!(!t.observe(None), "空批清零");
        assert!(!t.observe(a.clone()), "清零后从 1 重新起算");
        assert!(!t.observe(a.clone()));
        assert!(t.observe(a), "再到 3 才命中");
    }

    /// 显式 `reset` 与空批同一语义：接线层无工具调用轮调它，隔轮同形不自增。
    #[test]
    fn tracker_reset_matches_empty_batch() {
        let mut t = RepeatTracker::new(2);
        let a = sig("read", json!({"path": "x"}));
        assert!(!t.observe(a.clone()));
        t.reset();
        assert!(!t.observe(a.clone()), "重置后从 1 重新起算");
        assert!(t.observe(a), "再到 2 才命中");
    }

    /// 阈值 0 = 关闭：同形多少次都不命中、不提醒。
    #[test]
    fn tracker_off_at_zero_threshold() {
        let mut t = RepeatTracker::new(0);
        let a = sig("read", json!({"path": "x"}));
        for _ in 0..10 {
            assert!(!t.observe(a.clone()));
        }
        assert_eq!(t.take_nudge(), None);
    }
}
