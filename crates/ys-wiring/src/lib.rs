//! ys-wiring: 接线器（ADR-0010）—— 会话归属、有界事件信道、会话目录视图
//!
//! 通用层：**不认识 coding 产品语义**（无工具表、无 prompt、无 worktree）。
//! 依赖方向：`ys-wiring` 依赖 `ys-core` / `ys-event` / `ys-model` / `ys-protocol` /
//! `ys-runtime` / `ys-session`，不依赖任何 `adapters/` 或 `apps/`。
//!
//! 三块能力：
//!
//! - [`channel`]：有界 `EventSink`（接线器唯一持有 `tokio::mpsc` 的地方）
//! - [`wiring`]：`Wiring` —— 持有会话 + 模型 + 事件出口；`/new` 换它
//! - [`sessions`]：会话目录只读视图 + 选择器（纯同步，字节级切行）
//!
//! **不含**：后台命令上下文（它绑了 `ys-tools-basic`，留在 app 侧）。

pub mod channel;
pub mod sessions;
pub mod wiring;

pub use channel::{
    ChannelSink, ChannelStats, ChannelStatsHandle, format_stats, format_stats_forced,
};
pub use sessions::{
    DEFAULT_TITLE, derive_stored_title, derive_title, list, pick, read_meta, resolve, user_text,
};
pub use wiring::{Wiring, session_id_for};
