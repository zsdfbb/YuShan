//! `ys-tools-memory` —— 跨会话长期记忆：**真值是一行一条的纯文本，索引是它的派生物**。
//!
//! # 分工
//!
//! | 模块 | 职责 |
//! |---|---|
//! | [`entry`] | [`MemoryEntry`] 与行格式：`normalize_text` / `render_line` / `parse_line` |
//! | [`render`] | [`index_block`] / [`index_hash`] / [`marker`]：**纯函数、字节稳定**的注入块 |
//! | [`store`] | [`MemoryStore`]：两层路径合并 + 六道护栏 + 原子重写 + 一次性降级提示 |
//! | [`tool`] | [`RememberTool`]：模型唯一能写的入口（`add` / `revise` / `retire`，按 `scope` 分落点） |
//!
//! 本 crate 不认识 `ys-loop` / `ys-runtime` / `ys-component`。
//!
//! # 三条硬规则
//!
//! 1. **磁盘是真值，内存只是镜像** —— 索引能从 `MEMORY.md` 重建（设计 §4.5）。
//!    写路径落盘失败必须返回 `Err`（设计 §4.8）：与 `TodoStore` 同形**不同语义**，
//!    那边内存是本次进程的真值，这边磁盘才是。
//! 2. **索引是有界派生物** —— 块 ≤4 KB，条目按 `(id, text)` 全序渲染；空条目 ⇒ 空串（设计 §7 的 M1–M5）。
//!    不合法 `id` 的条目（含换行 / 括号 / 空格）**不渲** —— 它们能伪造行边界与闭合标签。
//! 3. **`source` 只存不渲** —— 会话 id 是时刻形状，渲进块就撞 M4（设计 §4.5 / D10）。
//!
//! # 本 crate 绝不 `print`
//!
//! 降级提示由 store **产出**（`take_degraded_hint` 形态），去处由接线器决定。

pub mod entry;
pub mod plugin;
pub mod render;
pub mod store;
pub mod tool;

pub use entry::{
    MemoryEntry, is_valid_id, normalize_text, parse_line, render_disk_line, render_line,
};
pub use plugin::{MemoryPlugin, ORDER, memory_tool_plugin};
pub use render::{
    MAX_BLOCK_BYTES, MEMORY_PATH, index_block, index_block_with_path, index_hash, marker,
};
pub use store::{
    MAX_ENTRIES, MAX_TEXT_BYTES, MemoryReject, MemoryStore, Scope, profile_block_from_file,
};
pub use tool::{RememberTool, remember_tool};
