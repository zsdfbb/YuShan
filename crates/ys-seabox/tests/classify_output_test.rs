//! 公开入口 `Sandbox::classify_output(exit, blocked, stderr)` 的跨平台集成测试（macOS 判据实例）。

use std::sync::OnceLock;

use ys_seabox::config::SandboxConfig;
#[cfg(target_os = "macos")]
use ys_seabox::DenyMechanism;
use ys_seabox::{ExitReason, Sandbox};

/// Seatbelt 是否**真的可用**：试应用一次策略（外层已套沙箱时嵌套会被拒）。
fn seatbelt_available() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(ys_seabox::sandbox_applicable)
}

/// 预检：构造沙箱要跑 canary（它就是一次嵌套的 `sandbox-exec`）⇒ 不可用时跳过。
macro_rules! require_seatbelt {
    () => {
        if !seatbelt_available() {
            eprintln!("sandbox-exec not available, skipping test");
            return;
        }
    };
}

/// 用默认配置建沙箱；本文件只在分类路径上用它，不 spawn 子进程。
fn make_sandbox() -> Sandbox {
    Sandbox::from_config(SandboxConfig::default()).expect("create sandbox")
}

/// 全平台共同契约：exit=0 + 空 stderr ⇒ `Ok`，无判据的非零退出 ⇒ `Program(code)`。
#[test]
fn classify_output_common_contract() {
    require_seatbelt!();
    let sandbox = make_sandbox();
    assert_eq!(sandbox.classify_output(0, None, b""), ExitReason::Ok);
    assert_eq!(
        sandbox.classify_output(42, None, b"random error\n"),
        ExitReason::Program(42)
    );
}

// ---------------------------------------------------------------------------
// macOS 判据（Seatbelt 需要 stderr）
// ---------------------------------------------------------------------------

/// exit=1 + stderr 含 `Operation not permitted` ⇒ `Denied{Seatbelt}`。
#[cfg(target_os = "macos")]
#[test]
fn macos_classify_output_denied_marker_is_seatbelt() {
    require_seatbelt!();
    let sandbox = make_sandbox();
    let stderr = b"touch: /etc/x: Operation not permitted\n";
    match sandbox.classify_output(1, None, stderr) {
        ExitReason::Denied { mechanism, message } => {
            assert_eq!(mechanism, DenyMechanism::Seatbelt);
            assert!(message.contains("Operation not permitted"), "{message:?}");
        }
        other => panic!("expected Denied(Seatbelt), got {other:?}"),
    }
}

/// exit=0 + 同 stderr 仍 `Denied{Seatbelt}`（拒绝被 shell 吞掉退出码的形态）。
#[cfg(target_os = "macos")]
#[test]
fn macos_classify_output_denied_marker_with_zero_exit_still_denied() {
    require_seatbelt!();
    let sandbox = make_sandbox();
    let stderr = b"sh: /x: Operation not permitted\n";
    match sandbox.classify_output(0, None, stderr) {
        ExitReason::Denied { mechanism, message } => {
            assert_eq!(mechanism, DenyMechanism::Seatbelt);
            assert!(message.contains("exit code 0"), "{message:?}");
        }
        other => panic!("expected Denied(Seatbelt), got {other:?}"),
    }
}

/// exit=65 + stderr 含 `sandbox-exec:` ⇒ `InternalError`（SBPL profile 被拒）。
#[cfg(target_os = "macos")]
#[test]
fn macos_classify_output_rc65_sandbox_exec_prefix_is_internal_error() {
    require_seatbelt!();
    let sandbox = make_sandbox();
    let stderr = b"sandbox-exec: unexpected token\n";
    match sandbox.classify_output(65, None, stderr) {
        ExitReason::InternalError(msg) => assert!(msg.contains("SBPL"), "{msg:?}"),
        other => panic!("expected InternalError, got {other:?}"),
    }
}

/// exit=65 无判据 ⇒ `Program(65)`（目标程序自己返回 EX_DATAERR）。
#[cfg(target_os = "macos")]
#[test]
fn macos_classify_output_rc65_without_marker_is_program() {
    require_seatbelt!();
    let sandbox = make_sandbox();
    assert_eq!(
        sandbox.classify_output(65, None, b""),
        ExitReason::Program(65)
    );
}

/// exit=1 无 marker ⇒ `Program(1)`（不误报为 Seatbelt 拒绝）。
#[cfg(target_os = "macos")]
#[test]
fn macos_classify_output_exit_1_without_marker_is_program() {
    require_seatbelt!();
    let sandbox = make_sandbox();
    assert_eq!(
        sandbox.classify_output(1, None, b"ls: /nope: No such file or directory\n"),
        ExitReason::Program(1)
    );
}
