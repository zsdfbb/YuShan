use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ys_core::{EffortLevel, Message};

use crate::{Envelope, SessionSummary};

/// 会话历史的共享句柄：`/resume` 跨信道送整份历史，`Arc` 让构造方零拷贝；线格式仍是裸 JSON 数组。
#[derive(Clone, Debug, PartialEq)]
pub struct SharedHistory(Arc<Vec<Message>>);

/// 状态行瞬时提示的起始图标；用前缀约定而不新增 `Outbound` 变体（M10）。
pub const STATUS_NOTE_ICONS: &[&str] = &["\u{27f3}"];

/// 本条 `Outbound::Output` 该挂状态行吗（而不是进 transcript）；只认三种精确形态。
pub fn is_status_note(text: &str) -> bool {
    if STATUS_NOTE_ICONS
        .iter()
        .any(|icon| text.starts_with(icon))
    {
        return true;
    }
    if text == "✓ 学完，没值得记的" {
        return true;
    }
    text.strip_prefix("✓ 学到 ").is_some_and(|rest| {
        rest.strip_suffix(" 条")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    })
}

impl SharedHistory {
    /// 包住一份共享快照（`Arc::clone` 即可，不复制消息）。
    pub fn new(messages: Arc<Vec<Message>>) -> Self {
        Self(messages)
    }

    /// 底层的共享句柄（断言零拷贝用）。
    pub fn arc(&self) -> &Arc<Vec<Message>> {
        &self.0
    }
}

impl std::ops::Deref for SharedHistory {
    type Target = [Message];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for SharedHistory {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0.iter())
    }
}

impl<'de> Deserialize<'de> for SharedHistory {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::<Message>::deserialize(d).map(|v| Self(Arc::new(v)))
    }
}

/// UI → app 的能力请求：在回合边界消费；漏实现是编译错误（`match` 必须穷尽）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// agent 的输入（一条用户消息）。
    Prompt(Message),
    /// 在工作区用 `sh -c` 直接执行：不经过模型、不产生回合，输出落成 `Role::Harness` 消息 + [`Outbound::Output`]。
    RunShell { command: String },
    /// 切换当前模型。`provider` 是条目归属：裸模型名时为 `None`，由 app 侧反查 —— 反查有歧义（同名 id）。
    SetModel {
        model: String,
        #[serde(default)]
        provider: Option<String>,
    },
    /// 单向同步思考标签显示开关给 app 作持久化镜像（UI 侧 `App.thinking_visible` 是运行期真值）。
    SetThinking { visible: bool },
    /// 设置发送给 provider 的思考档位；`None` = 删除已持久化的设置（不用伪档位）。
    SetEffort { effort: Option<EffortLevel> },
    /// 运行中覆盖当前模型的 context window；`None` = 删除覆盖、回到目录/兜底解析。
    SetContextWindow { tokens: Option<usize> },
    /// 切换配色主题：载荷是 kebab-case 名，协议层不解析不校验（合法名表归 owner crate）。
    SetTheme { theme: String },
    /// 登录一个 provider 并持久化凭证；`api_base` 的 `None` 表示按 app 侧三级回退解析，UI 绝不猜 URL。
    Login {
        provider: String,
        api_key: String,
        #[serde(default)]
        api_base: Option<String>,
    },
    /// 登出当前 provider。
    Logout,
    /// 写一个搜索后端键（`[websearch].<field>`）；`value = ""` = 删除该键（该家退出链）。
    SetWebSearch { field: String, value: String },
    /// 开新会话（换 `Session` + 空队列）。
    NewSession,
    /// 清空当前对话上下文（`/clear`）：语义是**换一个新会话文件**，不是原地 `clear()`。
    ClearSession,
    /// 压缩上下文：响应是两条 `Outbound::Output`（先开始行、再收场行；压不了时只一条）。
    Compact,
    /// `/remember <scope> <文本>`：**直接写一条**（不过模型、不看计数）。`id` 由 app 侧派生。
    Remember {
        /// `user`（画像）或 `project`（本仓记忆）；非法值由 app 侧拒并回一句文案。
        scope: String,
        /// 一句话事实（≤160 B，超了由 store 拒并回喂）。
        text: String,
    },
    /// 导出会话：`None` 表示**由 app 侧决定默认落点** —— UI 不替 app 猜路径。
    Export { path: Option<PathBuf> },
    /// 列出既有会话（`/resume` 无参）。只读元数据，不加载消息体。
    ListSessions,
    /// 恢复既有会话。`target` 交给 app 侧 `sessions::resolve` 解析（id 或路径）。
    ResumeSession { target: String },
    /// 设一个定时循环：每 `interval_secs` 秒起**一个**回合；一个 session 只有一个，再敲即覆盖。
    Loop {
        /// 间隔秒数。钳制在 `[10, 86_400]`（见 `ys-tui-coding` 的解析处）。
        interval_secs: u64,
        prompt: String,
        /// 登记后立刻起第一个回合（`/loop now …`），而不是等满一个间隔。
        #[serde(default)]
        run_now: bool,
    },
    /// 清掉定时循环。已在跑的回合**不中断** —— 取消定时器 ≠ 取消当前工作。
    LoopOff,
    /// 设 / 作废跨回合目标（`Some` = 设，`None` = `/goal clear`）：**不起回合**，只改 app 侧状态。
    SetGoal { text: Option<String> },
    /// 切主 agent；`None` = 回到 general。
    SetAgent { name: Option<String> },
    /// `/plan [<任务>]`：切只读主 agent `plan`，有任务就在新角色下起一个回合。**切换与派发同一条请求** —— 成功与否只有 app 侧知道，TUI 无从据此拦下任务。
    Plan { task: Option<Message> },
    /// `/cd <dir>`：切换工作区。载荷是**用户原话**（相对路径的基准是当前工作区，只有 app 侧知道它）。
    SetCwd { path: String },
    /// `/sandbox off|on`：会话级关闭命令沙箱（`off` = 等同 `--no-sandbox`，压过 `config.toml` 的 `sandbox` 键）；`on` = 撤掉该覆盖，回到配置档位。不写盘。
    SetSandbox { off: bool },
}

/// app → UI 的出站消息；`V` 是产品视图类型，故用标准 derive 自动为 `V` 加 serde 约束。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Outbound<V> {
    /// 事件（已封壳，含 source / turn）。
    Event(Envelope),
    /// 视图快照。
    View(V),
    /// 命令输出 → transcript。
    Output(String),
    /// 会话列表响应。**空列表也要发** —— UI 据此提示「没有可恢复的会话」。
    SessionList(Vec<SessionSummary>),
    /// 会话已恢复 —— UI 见它即「清屏 + 回放」；三样必须**同时**生效，故装在同一条消息里。
    SessionResumed {
        summary: SessionSummary,
        /// 目标会话 meta 的 thinking 开关（照启动期 `--resume` 的初值语义）。
        thinking_visible: bool,
        /// 目标会话的完整历史 —— UI 侧负责转成 transcript 行；共享句柄，构造方不得复制。
        history: SharedHistory,
    },
    /// 上下文已清空（[`Request::ClearSession`] 的响应）：UI 见它即清屏，且**只在清空真的成功后发**。
    SessionCleared,
    /// 一条需要 UI 在飞位的请求开始执行：排队很久时在飞位已丢，本信号在被消费那一刻重新置位。
    RequestStarted,
    /// 退出。
    Quit,
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use serde_json::json;
    use ys_core::{ContentBlock, Role, ToolCallId};

    use crate::{Boundary, SessionSummary};

    /// 本地测试视图：验证泛型 derive 为 `V` 加上的 serde 约束正确（`ys-protocol` 不必认识具体视图）。
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct TestView {
        n: u32,
    }

    fn text_message(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// 通用断言：值 → JSON → 值，必须与原值相等；顺带记录 JSON 形态。
    fn assert_roundtrip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(*value, back, "roundtrip 不一致，json = {json}");
    }

    #[test]
    fn test_request_prompt_text_roundtrip() {
        assert_roundtrip(&Request::Prompt(text_message(Role::User, "hello")));
    }

    #[test]
    fn test_request_prompt_tooluse_roundtrip() {
        // Message 里含 ToolUse 块：走 ys_core 的 serde，arguments 是 Value
        let msg = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "calling".into(),
                },
                ContentBlock::ToolUse {
                    id: ToolCallId("call_1".into()),
                    name: "bash".into(),
                    arguments: json!({ "cmd": "ls", "flag": true }),
                },
            ],
        };
        assert_roundtrip(&Request::Prompt(msg));
    }

    /// 带 provider 与不带都要能往返（两者都是合法输入：后者来自手敲裸名）。
    #[test]
    fn test_request_set_model_roundtrip() {
        assert_roundtrip(&Request::SetModel {
            model: "gpt-4o".into(),
            provider: Some("deepseek".into()),
        });
        assert_roundtrip(&Request::SetModel {
            model: "gpt-4o".into(),
            provider: None,
        });
    }

    #[test]
    fn test_request_set_thinking_roundtrip() {
        assert_roundtrip(&Request::SetThinking { visible: true });
        assert_roundtrip(&Request::SetThinking { visible: false });
    }

    /// `Some` 与 `None` 两种形态都要能过 serde（漏测 `None` 会让 app 侧消费端在真实信道上炸）。
    #[test]
    fn test_request_set_effort_roundtrip() {
        assert_roundtrip(&Request::SetEffort {
            effort: Some(EffortLevel::High),
        });
        assert_roundtrip(&Request::SetEffort { effort: None });
    }

    /// 往返逐字节保真，且钉住**线格式**：变体名 `SetTheme` + 字段名 `theme`（跨进程 / 跨日志兼容全靠这两个名字）。
    #[test]
    fn test_request_set_theme_roundtrip() {
        let req = Request::SetTheme {
            theme: "nord".into(),
        };
        assert_roundtrip(&req);

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"SetTheme\""), "变体名变化：{json}");
        assert!(json.contains("\"theme\":\"nord\""), "字段名变化：{json}");
    }

    /// `api_base` 的 `Some`（用户显式填）与 `None`（交 app 回退）都要能过 serde。
    #[test]
    fn test_request_login_roundtrip() {
        assert_roundtrip(&Request::Login {
            provider: "openai".into(),
            api_key: "sk-secret".into(),
            api_base: Some("https://api.example.com".into()),
        });
        assert_roundtrip(&Request::Login {
            provider: "deepseek".into(),
            api_key: "sk-secret".into(),
            api_base: None,
        });
    }

    /// 向后兼容：缺 `api_base` 键的旧 JSON 必须仍能反序列化成 `None`。
    #[test]
    fn test_request_login_without_api_base_key_deserializes_to_none() {
        let v = json!({ "Login": { "provider": "deepseek", "api_key": "sk-1" } });
        let req: Request = serde_json::from_value(v).unwrap();
        assert_eq!(
            req,
            Request::Login {
                provider: "deepseek".into(),
                api_key: "sk-1".into(),
                api_base: None,
            }
        );
    }

    /// 向后兼容：缺 `provider` 键的旧 JSON 必须仍能反序列化成 `None`（删 `#[serde(default)]` 即红）。
    #[test]
    fn test_request_set_model_without_provider_key_deserializes_to_none() {
        let v = json!({ "SetModel": { "model": "gpt-4o" } });
        let req: Request = serde_json::from_value(v).unwrap();
        assert_eq!(
            req,
            Request::SetModel {
                model: "gpt-4o".into(),
                provider: None,
            }
        );
    }

    #[test]
    fn test_request_unit_variants_roundtrip() {
        assert_roundtrip(&Request::Logout);
        assert_roundtrip(&Request::NewSession);
        assert_roundtrip(&Request::ClearSession);
        assert_roundtrip(&Request::Compact);
    }

    /// `SessionCleared` 是无载荷单元变体，线格式为裸字符串 `"SessionCleared"`。
    #[test]
    fn test_outbound_session_cleared_roundtrip() {
        assert_roundtrip(&Outbound::<TestView>::SessionCleared);
        assert_eq!(
            serde_json::to_value(Outbound::<TestView>::SessionCleared).unwrap(),
            json!("SessionCleared"),
            "SessionCleared 线格式变化"
        );
    }

    /// `path` 的 `Some`（用户显式路径）与 `None`（app 侧默认落点）编码不同，都要能过 serde。
    #[test]
    fn test_request_export_path_roundtrip() {
        assert_roundtrip(&Request::Export {
            path: Some(PathBuf::from("/tmp/out.jsonl")),
        });
        assert_roundtrip(&Request::Export { path: None });
    }

    /// `Some`（字符串）与 `None`（`null`）编码不同，往返丢载荷会让 `/goal clear` 被读成「设了个空目标」。
    #[test]
    fn set_goal_roundtrips_through_json() {
        assert_roundtrip(&Request::SetGoal {
            text: Some("修好 flaky test".into()),
        });
        assert_roundtrip(&Request::SetGoal { text: None });
    }

    /// `Option` 必须真参与比较：设目标与作废目标是两个不同的请求。
    #[test]
    fn set_goal_variants_differ() {
        assert_ne!(
            Request::SetGoal {
                text: Some("修好 flaky test".into()),
            },
            Request::SetGoal { text: None },
        );
    }

    /// 消费端用 `Request::SetGoal { .. }` 一次接住设目标与作废两个臂。
    #[test]
    fn set_goal_matches_both_arms() {
        assert!(matches!(
            Request::SetGoal {
                text: Some("修好 flaky test".into())
            },
            Request::SetGoal { .. }
        ));
        assert!(matches!(
            Request::SetGoal { text: None },
            Request::SetGoal { .. }
        ));
    }

    /// `Some(name)` 与 `None`（回 general）往返保真，且线格式钉住变体名 `SetAgent` 与字段名 `name`。
    #[test]
    fn set_agent_roundtrips_through_json() {
        assert_roundtrip(&Request::SetAgent {
            name: Some("reviewer".into()),
        });
        assert_roundtrip(&Request::SetAgent { name: None });

        let json = serde_json::to_string(&Request::SetAgent {
            name: Some("reviewer".into()),
        })
        .unwrap();
        assert!(json.contains("\"SetAgent\""), "变体名变化：{json}");
        assert!(json.contains("\"name\":\"reviewer\""), "字段名变化：{json}");
    }

    /// `task` 的 `Some`（带任务）与 `None`（只切角色）往返保真，且线格式钉住变体名 `Plan` 与字段名 `task`。
    #[test]
    fn plan_roundtrips_through_json() {
        assert_roundtrip(&Request::Plan {
            task: Some(text_message(Role::User, "调研 X")),
        });
        assert_roundtrip(&Request::Plan { task: None });

        let json = serde_json::to_string(&Request::Plan {
            task: Some(text_message(Role::User, "调研 X")),
        })
        .unwrap();
        assert!(json.contains("\"Plan\""), "变体名变化：{json}");
        assert!(json.contains("\"task\""), "字段名变化：{json}");
    }

    /// 只切角色（`None`）与切角色并派活（`Some`）是两个不同的请求。
    #[test]
    fn plan_variants_differ() {
        assert_ne!(
            Request::Plan {
                task: Some(text_message(Role::User, "调研 X"))
            },
            Request::Plan { task: None },
        );
    }

    /// `Option` 必须真参与比较：切某角色与回 general 是两个不同的请求。
    #[test]
    fn set_agent_variants_differ() {
        assert_ne!(
            Request::SetAgent {
                name: Some("reviewer".into())
            },
            Request::SetAgent { name: None },
        );
    }

    /// `/cd <dir>` 的载荷是用户原话，往返不得丢。
    #[test]
    fn set_cwd_roundtrips_through_json() {
        assert_roundtrip(&Request::SetCwd {
            path: "../other-repo".into(),
        });
    }

    /// `/sandbox off` 与 `/sandbox on` 是两个不同的请求（双向往返，`off` 字段名钉住）。
    #[test]
    fn set_sandbox_roundtrips_through_json() {
        assert_roundtrip(&Request::SetSandbox { off: true });
        assert_roundtrip(&Request::SetSandbox { off: false });
        assert_ne!(
            Request::SetSandbox { off: true },
            Request::SetSandbox { off: false },
        );
        let json = serde_json::to_string(&Request::SetSandbox { off: true }).unwrap();
        assert!(json.contains("\"SetSandbox\""), "变体名变化：{json}");
        assert!(json.contains("\"off\":true"), "字段名变化：{json}");
    }

    #[test]
    fn test_outbound_event_roundtrip() {
        let env = Envelope::new(
            crate::Source::agent(),
            2,
            ys_event::AgentEvent::ModelTextDelta { text: "hi".into() },
        );
        assert_roundtrip(&Outbound::<TestView>::Event(env));
    }

    #[test]
    fn test_outbound_view_roundtrip() {
        assert_roundtrip(&Outbound::<TestView>::View(TestView { n: 42 }));
    }

    #[test]
    fn test_outbound_output_roundtrip() {
        assert_roundtrip(&Outbound::<TestView>::Output("done".into()));
    }

    #[test]
    fn test_outbound_quit_roundtrip() {
        assert_roundtrip(&Outbound::<TestView>::Quit);
    }

    /// 确定性构造的 `SessionSummary`（`mtime` 用固定 epoch 偏移，保证用例可复现）。
    fn sample_summary() -> SessionSummary {
        SessionSummary {
            id: "2026-10-10-abc123".into(),
            path: PathBuf::from("/tmp/sessions/2026-10-10-abc123.jsonl"),
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000),
            title: "修复 UTF-8 边界".into(),
            input_tokens: 1_234,
            output_tokens: 56,
        }
    }

    #[test]
    fn test_request_list_sessions_roundtrip() {
        assert_roundtrip(&Request::ListSessions);
    }

    #[test]
    fn test_request_resume_session_roundtrip() {
        assert_roundtrip(&Request::ResumeSession {
            target: "2026-10-10-abc123".into(),
        });
    }

    /// `SessionSummary` 的 `PathBuf` / `SystemTime` 字段必须真的能经 JSON 往返。
    #[test]
    fn test_outbound_session_list_roundtrip() {
        assert_roundtrip(&Outbound::<TestView>::SessionList(vec![sample_summary()]));
    }

    /// `summary` / `thinking_visible` / `history` 必须同时往返（`history` 覆盖 ys-core 的 `Value` serde）。
    #[test]
    fn test_outbound_session_resumed_roundtrip() {
        let history = vec![
            text_message(Role::User, "你好"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "calling".into(),
                    },
                    ContentBlock::ToolUse {
                        id: ToolCallId("call_9".into()),
                        name: "bash".into(),
                        arguments: json!({ "cmd": "ls", "flag": false }),
                    },
                ],
            },
        ];
        assert_roundtrip(&Outbound::<TestView>::SessionResumed {
            summary: sample_summary(),
            thinking_visible: true,
            history: SharedHistory::new(Arc::new(history)),
        });
    }

    /// 线格式：`SharedHistory` 仍序列化为**裸 JSON 数组**（与 `Vec<Message>` 一字不差）。
    #[test]
    fn test_shared_history_wire_format_is_plain_array() {
        let messages = vec![text_message(Role::User, "hi")];
        let wrapped = SharedHistory::new(Arc::new(messages.clone()));
        assert_eq!(
            serde_json::to_value(&wrapped).unwrap(),
            serde_json::to_value(&messages).unwrap(),
            "SharedHistory 线格式必须与 Vec<Message> 相同"
        );
        let back: SharedHistory =
            serde_json::from_str(&serde_json::to_string(&messages).unwrap()).unwrap();
        assert_eq!(&*back, &messages[..], "旧形态 JSON 必须仍能反序列化");
    }

    /// **向后兼容**：新变体纯追加 —— 旧形态 JSON 必须仍能反序列化。
    #[test]
    fn test_legacy_request_variants_still_deserialize() {
        assert_eq!(
            serde_json::from_value::<Request>(json!("NewSession")).unwrap(),
            Request::NewSession
        );
        assert_eq!(
            serde_json::from_value::<Request>(json!({ "SetModel": { "model": "gpt-4o" } }))
                .unwrap(),
            Request::SetModel {
                model: "gpt-4o".into(),
                provider: None,
            }
        );
        assert_eq!(
            serde_json::from_value::<Request>(json!({ "Export": { "path": null } })).unwrap(),
            Request::Export { path: None }
        );
        // `SetEffort` 是加法式新增，线格式同样为外部标签 + 小写档位拼写。
        assert_eq!(
            serde_json::from_value::<Request>(json!({ "SetEffort": { "effort": "xhigh" } }))
                .unwrap(),
            Request::SetEffort {
                effort: Some(EffortLevel::XHigh),
            }
        );
        assert_eq!(
            serde_json::from_value::<Request>(json!({ "SetEffort": { "effort": null } })).unwrap(),
            Request::SetEffort { effort: None }
        );
    }

    /// `RequestStarted` 是无载荷单元变体（线格式为裸字符串）。
    #[test]
    fn test_outbound_request_started_roundtrip() {
        assert_roundtrip(&Outbound::<TestView>::RequestStarted);
        assert_eq!(
            serde_json::to_value(Outbound::<TestView>::RequestStarted).unwrap(),
            json!("RequestStarted"),
            "RequestStarted 线格式变化"
        );
    }

    /// 钉死 `Outbound` 的裸 JSON 形态：roundtrip 只保证自洽，对称改动（如 `tag = "kind"`）依然通过。
    #[test]
    fn test_outbound_wire_format() {
        // 单元变体：裸字符串 `"Quit"`。
        assert_eq!(
            serde_json::to_value(Outbound::<TestView>::Quit).unwrap(),
            json!("Quit"),
            "Quit 线格式变化"
        );
        // 新类型变体：外部标签 + 载荷（`{"Output": "x"}`）。
        assert_eq!(
            serde_json::to_value(Outbound::<TestView>::Output("x".into())).unwrap(),
            json!({ "Output": "x" }),
            "Output 线格式变化"
        );
        // `summary.mtime` 的序列化形态属 serde 内部细节，钉死会很脆，故只断言顶层键名。
        let v = serde_json::to_value(Outbound::<TestView>::SessionResumed {
            summary: sample_summary(),
            thinking_visible: true,
            history: SharedHistory::new(Arc::new(vec![text_message(Role::User, "hi")])),
        })
        .unwrap();
        let outer = v.as_object().unwrap();
        assert_eq!(outer.len(), 1, "SessionResumed 外层应只含单个变体键：{v}");
        let inner = outer["SessionResumed"].as_object().unwrap();
        let mut keys: Vec<&str> = inner.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["history", "summary", "thinking_visible"],
            "SessionResumed 字段名与设计 §3.2 不一致：{v}"
        );
        assert_eq!(
            inner["thinking_visible"],
            json!(true),
            "thinking_visible 线格式变化：{v}"
        );
    }

    #[test]
    fn request_run_shell_serde_roundtrip() {
        assert_roundtrip(&Request::RunShell {
            command: "git status".into(),
        });
    }

    /// 钉住线格式的**变体名与字段名**：跨进程 / 跨日志的兼容全靠这两个名字。
    #[test]
    fn request_run_shell_json_shape() {
        assert_eq!(
            serde_json::to_string(&Request::RunShell {
                command: "git status".into(),
            })
            .unwrap(),
            r#"{"RunShell":{"command":"git status"}}"#
        );
    }

    /// 纯追加变体不得扰动既有线格式（下面两串由实际输出抄录）。
    /// 状态行分流：只认三种精确形态，宽泛的中文前缀不得被误吞。
    #[test]
    fn status_note_detection_is_exact() {
        assert!(is_status_note("\u{27f3} 复盘中…"));
        assert!(is_status_note("✓ 学完，没值得记的"));
        assert!(is_status_note("✓ 学到 1 条"));
        assert!(is_status_note("✓ 学到 12 条"));

        for other in [
            "✓ Logged in",
            "✓ 学到了一件事",
            "✓ 学完，但是另有隐情",
            "Compacted: ~1234 tokens",
            "",
        ] {
            assert!(
                !is_status_note(other),
                "{other:?} 不是状态行提示，不得被吞进状态行"
            );
        }
    }

    #[test]
    fn existing_variants_unchanged() {
        assert_eq!(
            serde_json::to_string(&Request::SetThinking { visible: true }).unwrap(),
            r#"{"SetThinking":{"visible":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Logout).unwrap(),
            r#""Logout""#
        );
    }

    #[test]
    fn test_boundary_steer_roundtrip() {
        assert_roundtrip(&Boundary::Steer(text_message(Role::User, "steer me")));
    }

    #[test]
    fn test_boundary_abort_serde_shape() {
        // 比较 Value 而非字符串，避免依赖 JSON 空白/转义细节。
        let v = serde_json::to_value(Boundary::Abort).unwrap();
        assert_eq!(v, json!("Abort"), "Abort 序列化形态变化：{v}");
        assert_eq!(
            serde_json::from_value::<Boundary>(v).unwrap(),
            Boundary::Abort
        );
    }
}
