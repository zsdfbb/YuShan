//! LinuxSandbox::classify_exit() 与 `Sandbox::classify_output()` 的集成测试。
//!
//! 覆盖所有边界情况：退出码 0、SIGSYS 信号（31, 159）、
//! stderr 中的 Landlock 拒绝模式、seccomp 拒绝模式以及普通程序退出。

// 本文件仅在 Linux 下编译，因为它依赖
// `ys_seabox::linux::LinuxSandbox`。
#![cfg(target_os = "linux")]

use ys_seabox::config::SandboxConfig;
use ys_seabox::{DenyMechanism, ExitReason, Sandbox};

/// 辅助函数：创建一个默认配置的 Sandbox 用于 classify_exit 测试。
fn make_sandbox() -> Sandbox {
    Sandbox::from_config(SandboxConfig::default()).expect("create sandbox")
}

// ---------------------------------------------------------------------------
// exit_code = 0 → Ok（与 stderr 内容无关）
// ---------------------------------------------------------------------------

#[test]
fn exit_zero_ok() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_exit(0, None);
    assert_eq!(result, ExitReason::Ok);
}

// ---------------------------------------------------------------------------
// SIGSYS 退出码 → Denied(Seccomp)
// ---------------------------------------------------------------------------

#[test]
fn exit_31_seccomp_direct() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_exit(31, None);
    assert_eq!(
        result,
        ExitReason::Denied {
            mechanism: DenyMechanism::Seccomp,
            message: "Blocked by seccomp filter (SIGSYS)".into(),
        }
    );
}

#[test]
fn exit_159_seccomp_shell() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_exit(159, None);
    assert_eq!(
        result,
        ExitReason::Denied {
            mechanism: DenyMechanism::Seccomp,
            message: "Blocked by seccomp filter (SIGSYS)".into(),
        }
    );
}

// ---------------------------------------------------------------------------
// stderr 中的 Landlock 拒绝模式（exit_code = 1/2）
// ---------------------------------------------------------------------------

/// 真实 `sh`/`touch` 被 Landlock 拒时退出码是 1/2（非 126），只能靠 stderr 的 EACCES 文案认。
#[test]
fn classify_output_landlock_stderr_marker_is_denied() {
    let sandbox = make_sandbox();
    let stderr = b"touch: cannot touch '/home/u/x.txt': Permission denied\n";
    match sandbox.classify_output(1, None, stderr) {
        ExitReason::Denied { mechanism, message } => {
            assert_eq!(mechanism, DenyMechanism::Landlock);
            assert!(message.contains("Permission denied"), "{message:?}");
        }
        other => panic!("expected Denied(Landlock), got {other:?}"),
    }
}

/// EPERM 文案（`Operation not permitted`）同样命中，退出码 0 也能认（拒绝被 shell 吞掉时）。
#[test]
fn classify_output_landlock_eperm_marker_with_zero_exit() {
    let sandbox = make_sandbox();
    let stderr = b"sh: /x: Operation not permitted\n";
    match sandbox.classify_output(0, None, stderr) {
        ExitReason::Denied { mechanism, .. } => assert_eq!(mechanism, DenyMechanism::Landlock),
        other => panic!("expected Denied(Landlock), got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// stderr 中的 seccomp 拒绝模式（exit_code = 1）
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 没有匹配 → Program(exit_code)
// ---------------------------------------------------------------------------

#[test]
fn exit_1_no_match_program() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_exit(1, None);
    assert_eq!(result, ExitReason::Program(1));
}

#[test]
fn exit_139_sigsegv() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_exit(139, None);
    assert_eq!(result, ExitReason::Program(139));
}

// ---------------------------------------------------------------------------
// rich 路径：exit_code 159 + /proc peek 拿到 (nr, arch) → 富消息分支
// ---------------------------------------------------------------------------

/// 当 blocked (nr, arch) 有值时，wrapper 必须解出 syscall 名 / nr / arch，
/// 而不是落到 fallback。
#[test]
fn exit_159_with_block_marker_returns_rich_message() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_exit(159, Some((165, 0xc000003e)));
    match result {
        ExitReason::Denied { message, .. } => {
            assert!(message.contains("syscall='mount'"));
            assert!(message.contains("nr=165"));
            assert!(message.contains("arch=0xc000003e"));
            assert!(message.contains("reason=blacklist"));
            assert!(message.contains("signal=SIGSYS"));
        }
        other => panic!("expected Denied, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 公开入口 `Sandbox::classify_output(exit, blocked, stderr)`（Linux 侧）
// ---------------------------------------------------------------------------

/// exit=126 无 blocked ⇒ `Denied{Landlock}`（Landlock 拒绝后的典型退出码）。
#[test]
fn classify_output_126_is_landlock_denied() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_output(126, None, b"");
    assert_eq!(
        result,
        ExitReason::Denied {
            mechanism: DenyMechanism::Landlock,
            message: "Sandbox denial (Landlock): blocked by Landlock ruleset".into(),
        }
    );
}

/// exit=159 / 31 无 blocked ⇒ `Denied{Seccomp}`（SIGSYS 路径）。
#[test]
fn classify_output_sigsys_codes_are_seccomp_denied() {
    let sandbox = make_sandbox();
    for code in [159, 31] {
        assert_eq!(
            sandbox.classify_output(code, None, b""),
            ExitReason::Denied {
                mechanism: DenyMechanism::Seccomp,
                message: "Blocked by seccomp filter (SIGSYS)".into(),
            },
            "exit={code} 应归为 Denied(Seccomp)"
        );
    }
}

/// blocked=Some((165, 0xc000003e)) 即便 exit=0 也必须是 `Denied{Seccomp}`。
#[test]
fn classify_output_blocked_with_zero_exit_is_seccomp_denied() {
    let sandbox = make_sandbox();
    let result = sandbox.classify_output(0, Some((165, 0xc000003e)), b"");
    match result {
        ExitReason::Denied { mechanism, message } => {
            assert_eq!(mechanism, DenyMechanism::Seccomp);
            assert!(message.contains("syscall='mount'"), "实际 {message:?}");
            assert!(message.contains("nr=165"), "实际 {message:?}");
        }
        other => panic!("expected Denied(Seccomp), got {other:?}"),
    }
}

/// exit=0 且 stderr 为空 ⇒ `Ok`。
#[test]
fn classify_output_zero_clean_is_ok() {
    let sandbox = make_sandbox();
    assert_eq!(sandbox.classify_output(0, None, b""), ExitReason::Ok);
}

/// exit=1 且 stderr 无任何判据 ⇒ `Program(1)`（不误报为拒绝）。
#[test]
fn classify_output_exit_1_no_marker_is_program() {
    let sandbox = make_sandbox();
    assert_eq!(
        sandbox.classify_output(1, None, b"sh: something went wrong\n"),
        ExitReason::Program(1)
    );
}
