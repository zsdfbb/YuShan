//! `ys-config` —— 配置**文件格式**层：路径派生、TOML 文档单键编辑、旧 JSON → TOML 迁移。
//!
//! **只做纯 TOML**：不认任何 `ys-*` 域类型（`WebSearchConfig`、默认常量等留在消费方），
//! 零 tokio，故可被 `ys-agent` 与 `ys-weixin-channel` 共用而不破坏分层。
//!
//! 三条契约：
//! - 写一律经 [`ConfigDocument`] 的**单键编辑**（`toml_edit`）—— 注释、键序与未知键原样保留；
//! - 落盘是临时文件 + `rename`（不半写）+ 0600（含密钥）；
//! - [`ensure_migrated`] 幂等：目标 `.toml` 已存在就不再碰旧 `.json`。

pub mod document;
pub mod migrate;
pub mod paths;

pub use document::{ConfigDocument, json_to_toml_string};
pub use migrate::ensure_migrated;
pub use paths::ConfigPaths;
