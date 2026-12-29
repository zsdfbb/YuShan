//! Windows AppContainer 后端。
//!
//! 分层与 `crate::macos` 同构：
//! - `config`: 配置类型与解析，**无条件编译**，非 Windows CI 可单测
//! - `imp`:    实现侧（`WinSandbox` / `WinChild` / AppContainer profile / ACL 授予 / Job Object），
//!   `#[cfg(target_os = "windows")]` 整模块门控
//!
//! 权威设计：`docs/arch/windows-sandbox/design.md`；决策：`docs/adr/0103-windows-sandbox-backend.md`。

// 非 Windows 构建下纯逻辑只被本模块内联测试消费，不压制会是 dead_code。
#![cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]

pub mod config;

#[cfg(target_os = "windows")]
pub(crate) mod imp;
