//! 平台 shell 的调用约定：unix 走 `sh -c`，Windows 走 `cmd /C`。

/// 承载命令的 shell 可执行名。
#[cfg(unix)]
pub const SHELL_PROGRAM: &str = "sh";
#[cfg(windows)]
pub const SHELL_PROGRAM: &str = "cmd";
#[cfg(not(any(unix, windows)))]
pub const SHELL_PROGRAM: &str = "sh";

/// 工具描述里的调用形式与语言（与 [`shell_args`] 保持一致）。
#[cfg(not(windows))]
pub const SHELL_FORM: &str = "`sh -c`";
#[cfg(windows)]
pub const SHELL_FORM: &str = "`cmd /C`";

/// 工具描述：unix 保持原文（工具表指纹的锚点），Windows 换成对应的命令行解释器。
pub fn tool_description() -> String {
    format!(
        "通过 {} 执行 shell 命令{shell_kind}。\
         支持 timeout。每次调用都在 workspace 根以一个新的 shell 启动；\
         相对路径相对它解析，`cd` 不会在调用之间保留。",
        SHELL_FORM,
        shell_kind = shell_kind(),
    )
}

#[cfg(not(windows))]
fn shell_kind() -> &'static str {
    "（POSIX sh，不是用户的交互式 shell）"
}

#[cfg(windows)]
fn shell_kind() -> &'static str {
    "（Windows 命令解释器，不是 PowerShell）"
}

/// 把一条命令行文本变成 `SpawnSpec.args`：unix `-c <cmd>`，Windows `/C <cmd>`。
#[cfg(unix)]
pub fn shell_args(command: &str) -> Vec<String> {
    vec!["-c".to_string(), command.to_string()]
}

#[cfg(windows)]
pub fn shell_args(command: &str) -> Vec<String> {
    // `/C` 后跟整串：Windows 的解析规则是「有引号则整体按引号剥一层，且只留第一个字符」，故不加引号。
    vec!["/C".to_string(), command.to_string()]
}

#[cfg(not(any(unix, windows)))]
pub fn shell_args(command: &str) -> Vec<String> {
    vec!["-c".to_string(), command.to_string()]
}
