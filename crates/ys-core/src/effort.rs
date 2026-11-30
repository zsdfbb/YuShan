//! 思考档位：请求侧 `reasoning_effort` / `thinking` 的**唯一拼写来源**，wire 方言由适配器翻译。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// 模型思考档位（`/effort` 的规范取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl EffortLevel {
    /// 规范线拼写，必须与 serde 的 `rename_all = "lowercase"` 保持一致。
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// `FromStr` 的解析错误（输入不是七个规范拼写之一）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("非法思考档位 {input:?}；合法值：off | minimal | low | medium | high | xhigh | max")]
pub struct ParseEffortLevelError {
    /// 被拒绝的原始输入（保留原样，便于上层诊断）。
    pub input: String,
}

/// 一次调用的思考覆盖，经 `ModelRequest` 边信道下发；每个字段 `None` = 不干预（沿用 config 侧决定）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThinkingOverride {
    /// 思考开关覆盖。`None` = 随 config 侧决定；`Some(false)` = 确定关闭。
    pub thinking: Option<bool>,
    /// 强度覆盖（规范拼写，如 `"low"`）；`None` = 沿用实例冻结的档位。
    pub effort: Option<String>,
}

impl ThinkingOverride {
    /// 「确定关闭思考」的唯一构造点 —— 避免各调用点各写一份字段字面量。
    pub fn off() -> Self {
        Self {
            thinking: Some(false),
            effort: None,
        }
    }

    /// 是否**确定要求关闭**。`None` / `Some(true)` 都不算。
    pub fn disables_thinking(&self) -> bool {
        self.thinking == Some(false)
    }
}

impl FromStr for EffortLevel {
    type Err = ParseEffortLevelError;

    /// **严格**接受七个规范拼写（大小写不敏感，比较前 trim）；`default` 是上层「清除设置」令牌，不在此接受。
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            _ => Err(ParseEffortLevelError {
                input: s.to_owned(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [EffortLevel; 7] = [
        EffortLevel::Off,
        EffortLevel::Minimal,
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
        EffortLevel::XHigh,
        EffortLevel::Max,
    ];

    /// 七个档位逐一 `parse → as_wire → to_string` 往返，且解析结果与原值相等。
    #[test]
    fn test_all_levels_parse_and_display_roundtrip() {
        for level in ALL {
            let wire = level.as_wire();
            assert_eq!(level.to_string(), wire, "Display 必须等于 as_wire");
            let parsed: EffortLevel = wire.parse().unwrap();
            assert_eq!(parsed, level, "{wire} 应解析回原档位");
        }
    }

    /// serde 的 JSON 拼写是落盘 / 协议契约，必须逐档与 `as_wire` 一致。
    #[test]
    fn test_serde_json_roundtrip() {
        for level in ALL {
            assert_eq!(
                serde_json::to_value(level).unwrap(),
                serde_json::json!(level.as_wire()),
                "serde 拼写必须与 as_wire 一致：{level:?}"
            );
            let json = serde_json::to_string(&level).unwrap();
            let back: EffortLevel = serde_json::from_str(&json).unwrap();
            assert_eq!(back, level, "{json} 应反序列化回原档位");
        }
    }

    /// `default` 是「清除设置」令牌，不是档位；非法拼写必须报错并列出合法值。
    #[test]
    fn test_invalid_values_rejected() {
        for bad in ["ultra", "default", ""] {
            let err = bad.parse::<EffortLevel>().unwrap_err();
            assert_eq!(err.input, bad, "错误应保留原始输入");
            let msg = err.to_string();
            for legal in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
                assert!(msg.contains(legal), "错误消息应列出合法值 {legal}：{msg}");
            }
        }
    }

    /// 大小写不敏感，且 trim 前后空白。
    #[test]
    fn test_case_insensitive_parse() {
        assert_eq!("HIGH".parse::<EffortLevel>().unwrap(), EffortLevel::High);
        assert_eq!(
            "  XHigh  ".parse::<EffortLevel>().unwrap(),
            EffortLevel::XHigh
        );
        assert_eq!("Off".parse::<EffortLevel>().unwrap(), EffortLevel::Off);
    }

    /// `Default` 是「沿用既有决定」（全 `None`），`off()` 是「确定关闭」，两者不得合并。
    #[test]
    fn thinking_override_default_is_no_intervention() {
        let d = ThinkingOverride::default();
        assert_eq!(d.thinking, None, "默认必须是不干预，不是关闭");
        assert_eq!(d.effort, None, "默认必须沿用实例档位");
        assert!(!d.disables_thinking(), "默认不得被判成「要关」");

        let off = ThinkingOverride::off();
        assert_eq!(off.thinking, Some(false));
        assert_eq!(off.effort, None, "关思考不改强度");
        assert!(off.disables_thinking());

        // `Some(true)` 不算「要关」—— 它是「不表达」，适配层从不发 `enabled`。
        let explicit_on = ThinkingOverride {
            thinking: Some(true),
            ..Default::default()
        };
        assert!(!explicit_on.disables_thinking());
    }
}
