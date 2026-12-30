# 执行计划 — `! command` 直接执行 shell

slug: `2026-11-28-bang-bash`
baseline: `026c5392f5cbe15737156e71798b1018ce37e2bb`
设计：`docs/design-plans/2026-11-28-bang-bash.md`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|---|---|---|---|---|---|
| U1 | `Request::RunShell { command }` 是纯追加变体，既有变体的序列化形态逐字节不变 | `crates/ys-protocol/src/request.rs` | — | M | deep |
| U2 | `!cmd` 产出 `RunShell`、`!`（空）产本地提示、其余输入行为逐字节不变；`RunShell` 计入 `command_in_flight` | `crates/ys-tui-coding/src/commands.rs`, `crates/ys-tui-coding/src/events.rs`, `crates/ys-tui-coding/src/app.rs` | U1 (hard) | M | deep |
| U3 | `RunShell` 经 `BashTool` 在工作区执行（挂本地边界源 + 300s budget）⇒ Esc 取消走「杀整个进程组」不留孤儿；结果追加为 `Role::Harness` 且**始终**发一条 `Outbound::Output` | `apps/coding-agent/src/app_loop.rs`, `apps/coding-agent/src/capabilities.rs` | U1 (hard) | L | deep |
| U4 | 文档表述与 `commands.rs` 实现一致（`!` 语义、命令表条数） | `docs/arch/coding-agent-tui/final.md`, `docs/architecture.md` | U2 (soft), U3 (soft) | M | shallow |

## 单元详情

### U1 — 协议变体 `Request::RunShell`

- **验证**：`./scripts/cargo-build.sh check -p ys-protocol`；`cargo test -p ys-protocol`
- **变异**：删掉变体的 `#[derive(Serialize, Deserialize)]` 不动 —— 改为把 `command` 字段改名 ⇒ serde 往返用例必须变红

### U2 — TUI 解析与在飞态

- **验证**：`./scripts/cargo-build.sh check -p ys-tui-coding`；`cargo test -p ys-tui-coding`
- **变异**：删掉 `!` 分支 ⇒ 解析用例红；把 `RunShell` 加进 `note_request_sent` 的排除集 ⇒ 在飞态用例红

### U3 — app 侧执行臂

- **验证**：`./scripts/cargo-build.sh check -p ys-coding-agent`；`cargo test -p ys-coding-agent`
- **变异**：删掉 `Role::Harness` 的会话追加 ⇒ 上下文用例红；把本地边界源改回 `None` ⇒ 孤儿断言红；
  去掉 `tool_budget` ⇒ 预算用例红；删掉 `(no output)` ⇒ 空输出用例红

### U4 — 文档同步

- **验证**：`rg -c 'CommandSpec \{' crates/ys-tui-coding/src/commands.rs` 与文档所述条数一致

## 依赖与并发

拓扑序：U1 → {U2, U3} → U4。U2 / U3 文件集不相交，可并行。
