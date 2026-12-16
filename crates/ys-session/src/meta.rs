//! 会话级元数据（`SessionMeta`）：JSONL 首行；其余行仍是裸 `Message`。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ys_core::EffortLevel;

/// 判别键 `"type"` 恒为 `"meta"`：单变体 + 必填（不加 `serde(default)`），使合法 `Message` 行反序列化本类型必然失败。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum MetaKind {
    #[default]
    #[serde(rename = "meta")]
    Meta,
}

fn default_version() -> u32 {
    1
}

/// JSONL 首行的会话级元数据；`title` 由上层截断到 500 字符后写入，本类型不截断。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SessionMeta {
    /// 判别键，必填；`Message` 无此键 ⇒ 两类型互不误判。
    #[serde(rename = "type")]
    pub kind: MetaKind,
    /// 格式版本（廉价前瞻；当前恒为 1）。
    #[serde(default = "default_version")]
    pub v: u32,
    /// 主题（首条真实用户消息的有界片段）。
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking_visible: bool,
    /// 会话的思考档位（`None` = 未设置 / provider 默认）。
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    #[serde(default)]
    pub input_tokens: u32,
    #[serde(default)]
    pub output_tokens: u32,
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub created_at: u64,
    /// 本会话绑定的工作树绝对路径；`None` = 未绑定（`#[serde(default)]`：无此键的早期 JSONL 仍可反序列化）。
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    /// 会话运行时的进程 cwd：**仅供外部工具按目录筛选会话，读取方绝不可据此切换工作区**（切换只认 `workspace`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// 会话所属信道（`weixin` 等）；决定是否往系统提示追加该信道的输出约束。无此键的旧会话 ⇒ `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// 会话当前的主 agent 名（`None` = general）；无此键的旧会话 ⇒ `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

impl SessionMeta {
    /// 便捷构造：除 `created_at` 外全取默认，`v = 1`。
    pub fn new(created_at: u64) -> Self {
        Self {
            v: 1,
            created_at,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// `workspace` 是**可缺省**字段：无该键的旧 JSONL 首行照常反序列化 ⇒ `None`。
    #[test]
    fn workspace_is_optional_and_backward_compatible() {
        // 旧首行：完全不含 `workspace` 键（本结构加字段之前落盘的形状）。
        let old = r#"{"type":"meta","v":1,"title":"t","provider":"p","model":"m",
            "thinking_visible":false,"input_tokens":3,"output_tokens":4,"turns":1,"created_at":42}"#;
        let meta: SessionMeta = serde_json::from_str(old).expect("旧首行应仍可反序列化");
        assert_eq!(meta.workspace, None, "无 workspace 键 ⇒ None");
        assert_eq!(meta.title.as_deref(), Some("t"), "其余字段不受影响");

        // 新首行：带 `workspace` 键 ⇒ Some。
        let with = r#"{"type":"meta","workspace":"/tmp/yushan/tree","created_at":7}"#;
        let meta: SessionMeta = serde_json::from_str(with).unwrap();
        assert_eq!(
            meta.workspace.as_deref(),
            Some(Path::new("/tmp/yushan/tree"))
        );

        // 显式 `null` 亦按 None 处理（serde 的 Option 语义）。
        let null = r#"{"type":"meta","workspace":null,"created_at":7}"#;
        assert_eq!(
            serde_json::from_str::<SessionMeta>(null).unwrap().workspace,
            None
        );
    }

    /// `channel` 同样是可缺省字段：无此键的旧会话照常加载（存量会话靠它保住兼容）。
    #[test]
    fn channel_is_optional_and_omitted_when_none() {
        let old = r#"{"type":"meta","v":1,"created_at":42}"#;
        assert_eq!(
            serde_json::from_str::<SessionMeta>(old)
                .expect("旧首行可反序列化")
                .channel,
            None
        );

        let mut meta = SessionMeta::new(1);
        let none = serde_json::to_string(&meta).expect("序列化");
        assert!(!none.contains("channel"), "None 不应落盘：{none}");

        meta.channel = Some("weixin".into());
        let some = serde_json::to_string(&meta).expect("序列化");
        assert!(some.contains(r#""channel":"weixin""#), "{some}");
        assert_eq!(
            serde_json::from_str::<SessionMeta>(&some)
                .unwrap()
                .channel
                .as_deref(),
            Some("weixin")
        );
    }

    /// `cwd` 是**可缺省**字段且与 `workspace` 互不影响；`None` 时**不落盘**（不往旧形状里加 `null`）。
    #[test]
    fn cwd_is_optional_and_independent_from_workspace() {
        // 旧首行：完全不含 `cwd` 键。
        let old = r#"{"type":"meta","v":1,"title":"t","provider":"p","model":"m",
            "thinking_visible":false,"input_tokens":3,"output_tokens":4,"turns":1,"created_at":42}"#;
        let meta: SessionMeta = serde_json::from_str(old).expect("旧首行应仍可反序列化");
        assert_eq!(meta.cwd, None, "无 cwd 键 ⇒ None");
        assert_eq!(meta.workspace, None, "无 workspace 键 ⇒ None");

        // 只带 `cwd`：`workspace` 保持 `None` ⇒ 二者不互相填充。
        let with = r#"{"type":"meta","cwd":"/tmp/ys-cwd/A","created_at":7}"#;
        let meta: SessionMeta = serde_json::from_str(with).unwrap();
        assert_eq!(meta.cwd.as_deref(), Some(Path::new("/tmp/ys-cwd/A")));
        assert_eq!(meta.workspace, None, "cwd 不得被读成 workspace");

        // 只带 `workspace`：`cwd` 不得被推导出来。
        let only_ws = r#"{"type":"meta","workspace":"/tmp/yushan/tree","created_at":7}"#;
        let meta: SessionMeta = serde_json::from_str(only_ws).unwrap();
        assert_eq!(meta.cwd, None, "workspace 不得被读成 cwd");

        // `None` 不回写该键（旧形状不因本字段变宽）。
        let json = serde_json::to_string(&SessionMeta::new(7)).unwrap();
        assert!(!json.contains("\"cwd\""), "cwd 为 None 时不应落盘：{json}");

        // `Some` 时落盘且可往返。
        let mut m = SessionMeta::new(7);
        m.cwd = Some(PathBuf::from("/tmp/ys-cwd/A"));
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.contains("\"cwd\":\"/tmp/ys-cwd/A\""), "{json}");
        let back: SessionMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(back.cwd, m.cwd);
    }

    /// `effort` 的 serde 往返：`Some(High)` 必须精确回到原值。
    #[test]
    fn effort_serde_roundtrip() {
        let mut meta = SessionMeta::new(7);
        meta.effort = Some(EffortLevel::High);
        let json = serde_json::to_string(&meta).unwrap();
        assert!(
            json.contains("\"effort\":\"high\""),
            "档位线拼写必须为小写：{json}"
        );
        let back: SessionMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(back.effort, Some(EffortLevel::High));
    }

    /// `effort` 可缺省：无该键（或显式 `null`）的旧 JSONL 首行照常反序列化 ⇒ `None`。
    #[test]
    fn effort_is_optional_and_backward_compatible() {
        let old = r#"{"type":"meta","v":1,"title":"t","provider":"p","model":"m",
            "thinking_visible":false,"input_tokens":3,"output_tokens":4,"turns":1,"created_at":42}"#;
        let meta: SessionMeta = serde_json::from_str(old).expect("旧首行应仍可反序列化");
        assert_eq!(meta.effort, None, "无 effort 键 ⇒ None");
        assert_eq!(meta.title.as_deref(), Some("t"), "其余字段不受影响");

        // 显式 `null` 亦按 None 处理（serde 的 Option 语义）。
        let null = r#"{"type":"meta","effort":null,"created_at":7}"#;
        assert_eq!(
            serde_json::from_str::<SessionMeta>(null).unwrap().effort,
            None
        );
    }

    /// `agent` 可缺省且 `None` 不落盘：无该键的旧 JSONL 照常反序列化，旧形状不因本字段变宽。
    #[test]
    fn agent_is_optional_and_backward_compatible() {
        let old = r#"{"type":"meta","v":1,"title":"t","provider":"p","model":"m",
            "thinking_visible":false,"input_tokens":3,"output_tokens":4,"turns":1,"created_at":42}"#;
        let meta: SessionMeta = serde_json::from_str(old).expect("旧首行应仍可反序列化");
        assert_eq!(meta.agent, None, "无 agent 键 ⇒ None");
        assert_eq!(meta.title.as_deref(), Some("t"), "其余字段不受影响");

        let json = serde_json::to_string(&SessionMeta::new(7)).unwrap();
        assert!(!json.contains("agent"), "None 不应落盘：{json}");

        let mut m = SessionMeta::new(7);
        m.agent = Some("reviewer".into());
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.contains(r#""agent":"reviewer""#), "{json}");
        assert_eq!(
            serde_json::from_str::<SessionMeta>(&json)
                .unwrap()
                .agent
                .as_deref(),
            Some("reviewer")
        );
    }
}
