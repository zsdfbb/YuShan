# Subagent 异步派发、结果自动起回合与插话 — As-built

> 性质：**实际建成记录**（as-built）。只写当前代码的样子。
> 决策依据见 [ADR-0065](../adr/0065-subagent-send-and-auto-turn.md)（取代 ADR-0055；
> 落实 ADR-0054 决策 ⑤，其余仍待做，见 `docs/TODO.md`）。
> 设计输入 `docs/design-plans/completed/2026-11-01-subagent-async-convergence.md`。
> 前身（**已取代**）`docs/design-final/subagent-continuation.md` —— 「父回合等待子 agent」已拆除。
> 日期：2026-11-01

## 一句话

派发只有一个工具（`subagent_async`），**父回合不等子 agent**；结果由进程级投递表跨回合送达，
回合已结束则**自动起一个新回合**把它交给模型；`subagent_send` 可给仍在跑的子 agent 插话。

## 1. 工具表形态

| 表 | 元数 | 内容 |
|---|---|---|
| 父表 | **12** | 基础 9 元（`read` `write` `edit` `bash` `grep` `find` `ls` `websearch` `webfetch`）+ 追加段 `bash_bg` → `subagent_async` → `subagent_send` |
| 子表（general） | **9** | 即基础 9 元，原样 |
| 探索子表（explore） | **7** | 基础 9 元去掉 `write` / `edit` |

- 基础 9 元由 `apps/ys-agent/src/toolset.rs:88` 的 `build_tools` 产出（列表在 `:94`）。
- 追加段在 `apps/ys-agent/src/assembly.rs:199`（`bash_bg`）→ `:208`（`subagent_async`）
  → `:209`（`subagent_send`）。同一段注释（`:180-187`、`:205-207`）写明**追加顺序是契约**。
- 子表由 `apps/ys-agent/src/subagent.rs:1443` 的 `child_tools` 现建；`Explore` 在 `:1447-1450`
  按名字过滤掉 `write` / `edit`（⇒ 7 元）。
- 同步 `subagent` 工具已不存在。契约由 `apps/ys-agent/src/toolset.rs:660-663` 断言钉住
  （`assert!(!parent_specs.iter().any(|s| s.name == "subagent"))`）。

**为什么追加段必须在末位**：子表是父表 JSON 的**字节前缀**，父表 = 子表去掉末尾 `]` + `,{bash_bg},{subagent_async},{subagent_send}]`。
父回合与子 agent 的首轮请求因此共享同一段工具 JSON 前缀 ⇒ 命中 prompt cache。追加项一旦插到中间，
前缀就不成立。锚点：`apps/ys-agent/src/toolset.rs:624` 的 `prefix_fingerprint_is_anchored_and_stable`
（`:637-651`：12 元 + 追加段顺序 + 不含 `subagent`）。

## 2. 派发通路

```
SubagentAsyncTool::call            apps/ys-agent/src/subagent.rs:2026
  └─ SubagentRunner::spawn         apps/ys-agent/src/subagent.rs:1206
       ├─ resolve_model / take_dispatch_slot / child_limits_for   :1213-1215
       ├─ 句柄 = sa{turn}.{n}                                     :1221-1224
       ├─ own = Arc<QueueBoundarySource> 并 register 进 handles    :1227-1228
       ├─ ChildTask（持 LiveGuard）                                :1231
       └─ tokio::spawn(execute → results.deliver)                 :1235-1243
```

- **分离任务**：`tokio::spawn` 的任务不随回合结束被取消 —— 回合收场后子 agent 继续跑。
- **模型与额度在 spawn 之前解析**：`resolve_model` / `take_dispatch_slot` 都要读 `config`，
  不能带进后台；失败 ⇒ `Err`（`spawn` 返回值），**绝不静默回退到父模型**。
- **投递表 `PendingResults`**（`apps/ys-agent/src/subagent.rs:203`）是**进程级**的：
  以 `Arc` 经 `SubagentSetup`（`:869`）跨 `/resume` 重建共享；**按会话隔离** ——
  `PendingResult` 与绑定落点都带会话 id（`bind` 取 `:221`；`deliver` 取 `:246`）。
- **会话归属的读口**：`SubagentSetup` 持与后台工具 / `remember` **同一份**
  `ys_tool::SessionSlot`（`with_session`，`apps/ys-agent/src/assembly.rs:165` 注入、
  `apps/ys-agent/src/subagent.rs:824` 兜底），`/new` / `/resume` 写槽即同步；
  子 agent 的会话 id 在 `spawn` 时**快照**（子收尾前用户可能已换会话）。
- **补投**：每回合开头 `take_pending_results`（`apps/ys-agent/src/subagent.rs:932`）
  只取**本会话**遗留结果，由 `apps/ys-agent/src/app_loop.rs:1867-1869` 推成 `Boundary::Deferred`
  进本回合边界源。
- **本回合落点每回合绑定**：`bind_results`（`apps/ys-agent/src/subagent.rs:927`）
  → `bind`（`:221`）返回 `PendingResultsBinding`（`:326`），drop 时按代数解绑（`unbind`，`:238`）。
  守卫写 `_subagent_binding`（`apps/ys-agent/src/app_loop.rs:1872`、`apps/ys-agent/src/main.rs:1752`）
  —— 写成 `_` 会立即 drop，落点当回合就没了。

## 2.5 子 agent 模型的跨 provider 归属

`subagent_async` 的 `model` 参数与角色 `AGENT.md` 的 `model:` 接受**两种写法**，都由
[`ProviderRegistry::resolve_model_owner`](apps/ys-agent/src/provider.rs:557) 解析成 `(归属 provider, 裸模型名)`：

| 写法 | 归属 | 失败 |
|---|---|---|
| `provider/model`（`/` 前缀逐字命中已知 provider 名） | 前缀那家（须在 `auth_store` 里） | 未登录 ⇒ `Err`（不静默回退当前 provider） |
| 裸名 | 在**已登录** provider 的目录里查：唯一命中 ⇒ 那家 | 多处命中 ⇒ `Err`（报出候选，要求用限定名）；都没命中 ⇒ 沿用当前 provider |

- **归属决定端点**：`Config::endpoint_for`（`apps/ys-agent/src/config.rs:786`）按归属 provider 取 `api_base` / `api_key`，
  `build_named_model`（`apps/ys-agent/src/main.rs:3175`）用 `compat_for_endpoint` / `request_headers_for_endpoint` 取方言与额外头 ——
  即构造的模型全部按归属那家，不沿用当前 provider。
- **窗口也按归属取**：`Config::effective_context_window_in_for`（`:406`）走 `ProviderRegistry::catalog_context_window_in`（`provider.rs:534`）
  只读归属那家的目录，同名 id 跨 provider 不交叉借值（否则按错窗口决定压缩点）；仍受 `context_cap_tokens` 封顶。
- **缓存键含归属 provider**：`SubagentModelCache` 的键是 `(Option<provider>, 裸名, effort)`
  （`apps/ys-agent/src/subagent.rs:1217` 的 `resolve_model`）—— 同名 id 跨 provider 各自一份实例。
- **工具 schema** 的 `model` 字段描述写明两种写法（`apps/ys-agent/src/subagent.rs:1983`）⇒ `fp_parent` 锚随之重算。
- **固定口径**：目录里没有的名字（手敲自定义）保持当前 provider；限定名不查目录（前缀即权威）。
  `split_qualified_model` 从 `capabilities.rs` 移到 `provider.rs`（`:547`），`/model` 与派发共用同一份拆分。
- **缺口**：子 agent 运行中不可换模型（`ChildTask` 持派发时解析好的 `Arc<dyn Model>`）；`subagent_send` 只能送文本。

## 3. 结果的两种到达路径

`PendingResults::deliver`（`apps/ys-agent/src/subagent.rs:246`）按「此刻是否已绑定**且属同一会话**的落点」二分：

| 情形 | 行为 | 指针 |
|---|---|---|
| **(a) 回合还活着**（已绑定且同会话） | 直接 `sink.push(Boundary::Deferred { handle, message })` ⇒ `BasicLoop` 在下一个轮边界 append 进会话并 emit `DeferredResult` ⇒ 同一回合的下一轮就送到 | `subagent.rs:246-281`；`crates/ys-loop/src/basic.rs:206-215`（`Deferred` 走 append + 事件） |
| **(b) 回合已结束或落点属别的会话**（未绑定 / 会话不匹配） | 留表（入表顺序，最旧在前）+ `wake.notify_one()` ⇒ app 循环空闲分支拿到 `Wake::SubagentReturned` ⇒ **自动起一个新回合**（`run_turn_chain`，`apps/ys-agent/src/app_loop.rs:343`），该回合开头补投 | `subagent.rs:252-279`；`apps/ys-agent/src/app_loop.rs:332`（唤醒）、`:343`（自动起回合） |

自动回合的占位输入是 `Role::Harness` 的一条固定文本（`apps/ys-agent/src/app_loop.rs:1758`
的 `subagent_placeholder`），真正内容随后经 `Boundary::Deferred` 注入 —— 用户没有发言。

**会话隔离**（`apps/ys-agent/src/subagent.rs:246-305`）：`PendingResult` 带 `session`；
落点绑定也带会话（`Option<(String, Arc<QueueBoundarySource>)>`）⇒ 未绑定、或落点属别的会话，
结果**只留表不投出**；`has_pending(session)` / `take_pending(session)` 只读、只取本会话的条目，
别的会话的条目原样留表（不丢弃、不过期），等它的会话回来再取。淘汰名额也按会话算
（一个会话不得挤掉另一个会话的结果）。

**`has_pending()` 只读不取**（`apps/ys-agent/src/subagent.rs:283`）。它只回答「本会话表里还有没有」，
取走永远是 `take_pending` / `take_pending_results`。唤醒只是「可能有」：
`notify_one` 存 permit，permit 可能跨回合残留 ⇒ `apps/ys-agent/src/app_loop.rs:334`
必须复核（`SubagentSetup::has_pending_results`），空则 `continue`。若 `has_pending` 改成「读出即取」，补投再取一次
就会把同一条结果送达两遍。

**表容量**：`MAX_PENDING_RESULTS = 32`（`apps/ys-agent/src/subagent.rs:71`）。超限时淘汰**本会话**最旧一条
并落一条日志（`subagent.rs:254-271`）—— 完整转录仍在产物文件里。

## 4. `subagent_send` 通路

```
SubagentSendTool::call                          apps/ys-agent/src/subagent.rs:2092
  └─ AppSubagentRunner::send                    apps/ys-agent/src/subagent.rs:1250
       └─ SubagentHandles::send                 apps/ys-agent/src/subagent.rs:439
            ├─ Weak::upgrade 取子那份 QueueBoundarySource   :441-449
            └─ own.push(Boundary::Steer(Message{role: User})) :452-457
```

- **注册表**：`SubagentHandles`（`apps/ys-agent/src/subagent.rs:420`），
  `inner: Mutex<HashMap<String, Weak<QueueBoundarySource>>>`（`:421`）。
  登记在 `spawn` 里、**`tokio::spawn` 之前**（`:1228`）—— 晚一步则父从拿到句柄到子建边界之间
  有窗口，那条消息会落空。
- **子的消费端**：`ChildBoundary::take()` 只取自己那份（`apps/ys-agent/src/subagent.rs:153-155`），
  `is_aborted` 才透传父（`:156-158`）。
- **轮的消费端**：`drain_boundary`（`crates/ys-loop/src/basic.rs:180`）的
  `Boundary::Steer` 臂（`:193-202`）append + emit `UserMessage` + `consumed = true` ⇒ 调用点
  `continue` 进入下一轮，模型下一轮就看到它（收场前那次 drain 在 `:1134-1137`）。
- **角色是 `Role::User`**（不是 `Harness`）：子转录由 `transcript_body` 按角色名渲染，
  `Harness` 会让子转录出现「父 harness 说过话」的误导。
- **错误类别是 `ToolError::Execution`**（`SubagentSendTool::call`，`apps/ys-agent/src/subagent.rs:2092`）：
  句柄不存在或子 agent 已收尾都是**运行期状态**（`Weak` 已失效），不是参数形态错误 ⇒
  走 `Execution`，不走 `InvalidInput`。
- **fail-closed**：handle 不存在或已收尾 ⇒ `Err`（`:460-463`），正文由 `describe_live`
  （`:477-484`）给出当前有效 handle 列表；顺手 `retain` 掉失效项（`:444-447`），
  使正文里的列表就是当下真在跑的那批（`live_handles`，`:468`）。

**为什么是 `Weak` 而不是 `Arc`**：子 agent 收尾后它的 `ChildBoundary` 被 drop ⇒ 注册项
自动失效（`upgrade()` 失败即视为「已收尾」），无需手动注销；用 `Arc` 会把每个子 agent
的边界源钉到进程结束（泄漏），且要额外维护一张「何时该删」的表。

## 5. 句柄形态 `sa{turn}.{n}`

- 唯一定义：`subagent_handle`（`apps/ys-agent/src/subagent.rs:1258`），`format!("sa{turn}.{n}")`。
- 生成点：`spawn` 里取 `turn` 与 `dispatched` 两个原子（`:1221-1224`）。
- **回合段写入点**：`apps/ys-agent/src/app_loop.rs:1481-1487` —— `run_turn_once` 开头
  `*ctx.turns += 1` 之后立刻 `s.set_turn(*ctx.turns)`。两个数字同源 ⇒ 句柄的回合段与
  `Envelope.turn` 一致。
- 唯一性理由：回合内序号 `n` 每回合从 1 重来，只有 `{turn}.{n}` 合起来才全局唯一；
  否则 `subagent_send("sa3")` 会寻到上一个回合的同序号任务。
- 生命周期跨 `/resume`：`turn` 是与 `results` / `live` / `handles` 同样共享的 `Arc<AtomicU32>`
  （`apps/ys-agent/src/subagent.rs:1013`），经 `SubagentSetup::make_runner` 转递给每回合新建的
  `AppSubagentRunner`。

## 6. 明确的边界

1. **消息最大延迟 = 当前工具跑完**。插话（`Boundary::Steer`）只在轮边界被消费，任何正在跑的
   工具、任何子 agent 都**不因插话而中止** —— 只探 `is_aborted()`。详见
   `docs/design-final/steer-does-not-interrupt.md` 与 ADR-0064。
   推论：`subagent_send` 的那一刻，子 agent 可能正卡在一次长工具调用里，消息要等那次调用返回才被看到。
2. **`has_pending_steer()` 已删除**（`BoundarySource` 探针）。它本来就没有生产消费者 ⇒ 探针与 `ChildBoundary` 的恒 `false` 实现一并删掉。
   语义不变：子 agent 不因父插话而中止（只探 `is_aborted()`）。
3. **`-p` / `--json` 单回合模式不自动起回合**。一次性模式只有一个回合（`apps/ys-agent/src/main.rs:1952-1957`）：
   落点照绑，回合结束后才完成的结果留表、无后续回合补投（进程随即退出）。
   自动回合只存在于 TUI 的 app 循环（`Wake::SubagentReturned`）。
4. **广播语义未做**。`subagent_send` 的 `handle` 是单个字符串，一次只投一个子 agent；
   没有「发给所有在跑的子 agent」的形态。
5. **`PendingResults` 按会话隔离**。结果带派发时所属会话，只投给同会话；别的会话遗留的结果
   原样留表（不过期、不被代收），等它的会话回来再补投。`/new` / `/resume` 后新会话看不到旧会话的结果。
6. **两个不同的上限**。回合总**派发次数**由 `take_dispatch_slot`（`apps/ys-agent/src/subagent.rs:1344`）封顶（`DEFAULT_MAX_DISPATCHES_PER_TURN = 16`，`:37`），
   超出 ⇒ `Err`（**不排队**）；回合内**并行槽位**数另由 `max_parallel_tools` 控制，
   超出的**工具调用**在批内排队（提示词里的 “extra calls queue” 说的是后者）。

## 7. `LiveSubagents` 并发上限（4 槽 + 排队）

`LiveSubagents`（`apps/ys-agent/src/subagent.rs:438-470`）以
`tokio::sync::Semaphore`（容量 = `ys_component::DEFAULT_MAX_PARALLEL_TOOLS` = 4，单一真值，
与 `slot::SUBAGENT_PARALLELISM` 文案同源）控制**进程级在跑子 agent 数**：

- `enter(self: &Arc<Self>) -> LiveGuard` 为 `async fn`，在 `tokio::spawn` 之前 acquire，超限**排队而非报错**（ADR-0022 决策 14）。
- `spawn_async` 先 `await` 名额再 `handles.register`，排队期间句柄不可见，取消等待不留悬空登记。
- `LiveGuard` 持有 `OwnedSemaphorePermit`，`ChildTask._live` 覆盖全部退出路径，`Drop` 自动归还名额。
- `SubagentRunner::spawn`（`crates/ys-tool/src/subagent.rs:50`）返回
  `Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>>` 以支持 `.await` 且保持 object-safe。
- `count()` 带 `#[cfg(test)]`；生产路径不读它，仅测试断言用（在跑句柄口径仍看 `SubagentHandles::live_handles`）。
- 与「每回合派发总量上限」`take_dispatch_slot`（`DEFAULT_MAX_DISPATCHES_PER_TURN = 16`，超限 `Err`）是**两个不同的上限**。

## 8. 验收锚点

| 合同 | 用例 |
|---|---|
| 本回合内送达 | `apps/ys-agent/src/app_loop.rs:4386` `async_subagent_result_delivered_within_the_same_turn` |
| 跨回合不丢 | `apps/ys-agent/src/app_loop.rs:4517` `async_subagent_result_survives_turn_boundary` |
| 表语义（投递 / 留表 / 代数） | `apps/ys-agent/src/subagent.rs:2282` `pending_results_delivers_when_bound_and_queues_when_not`、`:2311` `pending_results_stale_binding_does_not_clobber_newer_one` |
| `has_pending` 与队列同口径 | `apps/ys-agent/src/subagent.rs:566` `pending_results_has_pending_matches_the_queue` |
| 唤醒无等待者时不丢 | `apps/ys-agent/src/subagent.rs:594` `pending_results_wakeup_survives_no_waiter` |
| `send` 推进子的队列 | `apps/ys-agent/src/subagent.rs:2183` `subagent_send_queues_steer_into_the_child_queue` |
| `send` fail-closed | `apps/ys-agent/src/subagent.rs:2216` `subagent_send_fails_closed_when_handle_is_unknown_or_finished` |
| 句柄形如 `sa{turn}.{n}` | `apps/ys-agent/src/subagent.rs:2121` `subagent_handle_carries_turn_and_sequence` |
| 父表 12 元 / 无 `subagent` / 前缀 | `apps/ys-agent/src/toolset.rs:624` `prefix_fingerprint_is_anchored_and_stable` |
| 跨 provider 归属（限定名 / 目录反查 / 歧义 / 未登录） | `apps/ys-agent/src/provider.rs:972` `test_resolve_model_owner_qualified_and_catalog`、`:1020` `test_resolve_model_owner_qualified_requires_login` |
| 归属 provider 的窗口隔离 | `apps/ys-agent/src/provider.rs:1049` `test_catalog_context_window_in_is_scoped_to_owner`、`apps/ys-agent/src/config.rs:2824` `effective_context_window_in_for_scopes_to_owner` |
| 端点按归属 provider | `apps/ys-agent/src/config.rs:2836` `endpoint_for_uses_owner_auth_or_errs` |
| 跨 provider 派发 + 缓存键含 provider | `apps/ys-agent/src/subagent.rs:3068` `cross_provider_dispatch_resolves_owner_and_caches_per_provider` |
