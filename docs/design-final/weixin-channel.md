# weixin-channel（as-built）

微信通道：长轮询 iLink，把消息变成一次 `ys-coding-agent --json` 子进程调用。
设计与裁决见 `docs/arch/weixin-channel/design.md`；本文只记**实际做成了什么样**，以及实现与设计的偏差。

- 落点：`apps/weixin-channel/`（workspace 新增成员，仓根 `Cargo.toml` 仅 +1 行）
- **`crates/` / `adapters/` / `apps/coding-agent/` 零改动**（`git status` 可验）
- 13 个源文件，非测试代码 **2215 行**，含测试 3123 行
- 测试：crate 内 53 项 + 集成 23 项，全绿；全仓 46 个测试二进制全绿

## 1. 模块实态

| 文件 | 行数（非测试） | 职责 |
|---|---|---|
| `src/main.rs` | 56 | 子命令分派（**仍是 stub**，见 §3 偏差 1） |
| `src/config.rs` | 59 | 常量、`client_version` 打包、状态/会话目录解析 |
| `src/render.rs` | 229 | `degrade_markdown` + `split_message`（字素簇、围栏跨段闭合） |
| `src/state.rs` | 193 | `State`/`UserState`、原子写、`0600`、损坏隔离、`flock` 单实例 |
| `src/ilink/proto.rs` | 231 | 纯 serde 类型、`is_session_expired` |
| `src/ilink/mod.rs` | 247 | `IlinkClient`：6 端点、鉴权头、错误码映射 |
| `src/ilink/login.rs` | 90 | 二维码 8 态机，刷新上限 3 次 |
| `src/ilink/poll.rs` | 62 | `Poller`：游标仅响应非空才覆盖 |
| `src/turn/argv.rs` | 63 | argv 拼装 + `should_resume` + 形状校验 |
| `src/turn/reduce.rs` | 221 | `Reducer`：行流 → `TurnOutcome`（C1/C2/C3） |
| `src/turn/mod.rs` | 145 | `run_turn`：spawn、读流、reap、stderr 尾部 4KB |
| `src/bridge.rs` | 535 | 路由、会话粘性、generation、队列、typing、主循环 |
| `src/outbound.rs` | 84 | `send_text` 分段串行、`send_typing` |
| `tests/ilink_mock.rs` | 237 | 手搓 HTTP/1.1 mock，9 个集成用例 |

## 2. 落地确认的不变量

每条都有对应用例，且经**变异注入**验证能变红（本仓要求）：

| 不变量 | 用例 | 变异注入 |
|---|---|---|
| 切分按字素簇 | `split_keeps_graphemes_intact` | `graphemes()` → `chars()` |
| 围栏跨段配平 | `split_fenced_block_balances` | 去掉段尾闭合 |
| 原子写不残留 | `atomic_write_leaves_no_tmp_file` | `rename` → 直接覆盖 |
| 单实例 | `second_open_is_locked_until_first_dropped` | 去掉 `flock` |
| 游标不误推进 | `empty_buf_keeps_cursor` | 无条件覆盖 |
| `-14` 两路都判 | `body_code_minus_14_is_session_expired` | 只判 `ret` |
| 401/403 独立错误 | `http_401_and_403_are_unauthorized` | 归入 `Business` |
| C1 用量不双计 | `round_usage_never_accumulated` | 累加 `RoundUsage` |
| C2 丢弃即清空 | `stream_discarded_clears_accumulated_text` | 删掉清空 |
| 粘性需 jsonl 存在 | `plan_turn_resumes_only_when_jsonl_exists` | 只判 sid 非空 |
| `/new` 淘汰旧回合 | `new_then_old_turn_is_discarded` | 恒视为相等 |
| 群聊先于类型排除 | `route_ignores_group_bot_and_empty_text` | 删掉 `group_id` 判断 |
| 同 sender 串行 | `per_user_turns_are_serial` | 单信号量 5 许可 |

## 3. 实现与设计的偏差（全部已核实）

1. **`main.rs` 的四个子命令仍是 stub**（打印「尚未实现」退 0）。真正的编排在
   `bridge.rs`（535 行，超出原估 270）。设计 §2 把装配记在 `main.rs` 名下，
   实际挪到了 bridge —— 因此 `main.rs` 只有 56 行（原估 130）。
   **后果**：`weixin-channel run` 现在跑不出真实功能，接线是下一步。
2. **`--model` 不存在于 argv 层**。`grep '"--model"' apps/coding-agent/src/main.rs` 无结果；
   `apps/coding-agent/src/help.rs:31` 表明模型只能经 `YUSHAN_MODEL` 选。
   ⇒ `turn/argv.rs` 不拼 `--model`，`run_turn` 改为注入环境变量（仅在调用方未提供该变量时）。
3. **`gen` 是 edition 2024 保留字**。字段对外仍叫 `gen`，写法 `pub r#gen: u64`。
4. **`IlinkClient` 未实现 `Clone`**（它持有 `reqwest::Client`，可 clone 但没必要）。
   typing 心跳因此不用后台 `spawn`，改在回合的 `tokio::select!` 里用 `interval` 驱动同一协程 ——
   语义不变：`spawn` 前发一次、每 25 s、累计 150 s 停发、追问不重置。
5. **同 sender 串行 = 1 个 `AsyncMutex` + 5 个队列额度**（`QUEUE_DEPTH + 1`）。
   最初用 5 许可的单一信号量，会让 5 个回合同时跑 —— 被 `per_user_turns_are_serial` 抓到。
6. **仅 Unix**。`state.rs` 里 `#[cfg(not(unix))] compile_error!` 直接阻断，
   不写「能编过但行为错」的 fallback。
7. **集成测用 `#[path]` include 源码**。`apps/weixin-channel` 是 binary crate（无 `lib.rs`），
   `tests/` 无法 `use weixin_channel::*`。这是让 9 个真发 HTTP 的用例能跑的唯一方式，
   代价是同一份源码在测试目标里编译两次。

## 4. 没有测试覆盖的部分（诚实清单）

- `main.rs` 四个子命令的端到端（它们是 stub）
- `handle_message` 完整链路（拒信、命令回执、真跑回合、回发）
- `run` 主循环（长轮询、信号退出、`SessionExpired` 重试）
- typing 心跳的真实节拍（只测了判定函数 `typing_should_fire`）
- 全局并发上限 4、排队 180 s 超时的提示文案
- `send_text` 的真 HTTP 与段间 80 ms（只测了抽出的 `plan_segments`）
- 真 iLink 服务端的一致性（mock 是手搓的，只能证明客户端对**假定契约**的反应）
- 多字节边界的入站截断（只测了 ASCII）

## 5. 下一步

把 `main.rs` 的四个子命令接到实际实现：`login` → `ilink::login::login_flow` +
`state::StateFile`；`run` → `bridge::run`；`status` / `allow` → `state` 读写。
接线完成后，`handle_message` 与主循环的测试才有意义。
