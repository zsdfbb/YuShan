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

/// 一条连串的账务：上一签名 + 长度 + 是否已提醒。两份实例（批 / 错）共享 `RepeatTracker` 的阈值与 `nudge` 通道。
#[derive(Default)]
struct Streak {
    last: Option<String>,
    consecutive: usize,
    nudged: bool,
}

impl Streak {
    /// 观测一条签名：同串加长，换串归零重计；返回本轮是否到达阈值。
    fn observe(&mut self, signature: Option<String>, threshold: usize) -> bool {
        let Some(sig) = signature else {
            self.reset();
            return false;
        };
        if self.last.as_deref() == Some(sig.as_str()) {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.reset();
            self.last = Some(sig);
            self.consecutive = 1;
        }
        self.consecutive >= threshold
    }

    /// 换串或空串：连同 `nudged` 一起归零，下一串到阈值会再提醒一次。
    fn reset(&mut self) {
        self.last = None;
        self.consecutive = 0;
        self.nudged = false;
    }
}

/// 回合内连续同形批的账务；`threshold == 0` = 关闭（默认，老调用方逐字节不变）。
pub struct RepeatTracker {
    threshold: usize,
    /// 同形批连串（执行前观测，命中即跳过）。
    batch: Streak,
    /// 同错连串（执行后观测，**只提醒不跳过**）。
    error: Streak,
    /// 下一轮请求待发一条提醒（`take_nudge` 取走）；两条串共享同一个通道。
    nudge: bool,
}

impl RepeatTracker {
    pub fn new(threshold: usize) -> Self {
        Self {
            threshold,
            batch: Streak::default(),
            error: Streak::default(),
            nudge: false,
        }
    }

    /// 观测一批签名并返回该批是否命中（命中 ⇒ 调用方跳过执行）。连续同形未到阈值前照常放行。
    pub fn observe(&mut self, signature: Option<String>) -> bool {
        if self.threshold == 0 {
            return false;
        }
        if !self.batch.observe(signature, self.threshold) {
            return false;
        }
        if !self.batch.nudged {
            self.batch.nudged = true;
            self.nudge = true;
        }
        true
    }

    /// 观测一批的**错误签名**（执行后观测）：同错连串到阈值就置提醒，**不跳过** —— 错误结果必须回喂。
    pub fn observe_error(&mut self, signature: Option<String>) {
        if self.threshold == 0 {
            return;
        }
        if !self.error.observe(signature, self.threshold) {
            return;
        }
        if !self.error.nudged {
            self.error.nudged = true;
            self.nudge = true;
        }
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
        self.batch.reset();
        self.error.reset();
    }
}

/// 错误签名：工具名 + 归一化错误类别 + （仅 `nonzero_exit` 时）stderr 首行前 120 字符；无错返回 `None`。
pub fn error_signature(calls: &[(&str, Option<&str>)]) -> Option<String> {
    let parts: Vec<String> = calls
        .iter()
        .filter_map(|(name, err)| {
            let msg = (*err)?;
            Some(format!("{name}\u{1}{}", normalize_error(msg)))
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\u{2}"))
    }
}

/// 把一条错误文案归一成稳定签名：类别（中文 / 英文关键字）+ 尾缀（仅非零退出取首行）。
fn normalize_error(msg: &str) -> String {
    let lower = msg.to_lowercase();
    let kind = if lower.contains("拒绝") || lower.contains("denied") || lower.contains("operation not permitted") {
        "sandbox_denied"
    } else if msg.contains("参数无效") || lower.contains("invalid input") {
        "invalid_input"
    } else if lower.contains("exit code") || lower.contains("非零") || lower.contains("退出码") {
        "nonzero_exit"
    } else {
        "other"
    };
    if kind != "nonzero_exit" {
        return kind.to_string();
    }
    let head: String = msg
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect();
    format!("{kind}:{head}")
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

    /// 错误签名：同错不同参 ⇒ 同；同参不同错 ⇒ 异；非零退出取 stderr 首行。
    #[test]
    fn error_signature_normalizes_category_and_stderr_head() {
        let a = error_signature(&[("bash", Some("命令参数无效：不认识的参数 `x`"))]);
        let b = error_signature(&[("bash", Some("命令参数无效：不认识的参数 `yyy`"))]);
        assert_eq!(a, b, "同一错误类别必须同签名（不看参数）");

        let denied = error_signature(&[("write", Some("权限被拒：/x 不在本次写根内"))]);
        assert_ne!(a, denied, "不同错误类别不得同签名");

        // 真实格式（`bash.rs:367`）：`{content}\n\n命令以退出码 {code} 结束` —— 首行是输出，退出码在末尾。
        let exit1 = error_signature(&[("bash", Some("oops\n\n命令以退出码 1 结束"))]);
        let exit2 = error_signature(&[("bash", Some("oops\n\n命令以退出码 2 结束"))]);
        assert_eq!(exit1, exit2, "非零退出取首行，不看退出码与后续行");
        let exit3 = error_signature(&[("bash", Some("完全不同\n\n命令以退出码 1 结束"))]);
        assert_ne!(exit1, exit3, "首行不同 ⇒ 不同签名");

        assert!(error_signature(&[("read", None)]).is_none(), "无错 ⇒ 无签名");
    }

    /// 同错到阀只提醒不跳过：`observe` 仍返回 false（不得跳过执行），且警告只能取走一次。
    #[test]
    fn observe_error_nudges_without_skipping() {
        let mut t = RepeatTracker::new(3);
        let e = Some(error_signature(&[("bash", Some("权限被拒：x"))]).unwrap());
        t.observe_error(e.clone());
        t.observe_error(e.clone());
        assert_eq!(t.take_nudge(), None, "未到阈值不提醒");
        t.observe_error(e.clone());
        assert_eq!(t.take_nudge(), Some(3), "到阈值提醒并报阈值");
        assert_eq!(t.take_nudge(), None, "只提醒一次");
        assert!(
            !t.observe(sig("bash", json!({"command": "x"}))),
            "错误串的提醒不得把同形批通道打死（observe 仍照常判断）"
        );
    }

    /// 无错（None）清错误串：隔轮的同样错误不拼成连串。
    #[test]
    fn observe_error_none_resets_streak() {
        let mut t = RepeatTracker::new(2);
        let e = Some(error_signature(&[("bash", Some("权限被拒：x"))]).unwrap());
        t.observe_error(e.clone());
        t.observe_error(None);
        t.observe_error(e.clone());
        assert_eq!(t.take_nudge(), None, "中间无错一轮 ⇒ 重新起算");
        t.observe_error(e);
        assert_eq!(t.take_nudge(), Some(2));
    }
}
