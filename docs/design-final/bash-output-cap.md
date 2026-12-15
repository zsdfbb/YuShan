# bash 输出有界尾部收集 — As-built

> 性质：**实际建成记录**。起因是 `docs/reports/2026-10-27-termux-restart-under-subagent-report.md`
> 的 §2.3 与 R2；拦截语义的先例见 `adapters/tools-basic/src/exec.rs` 的 `run_bounded`。
> 日期：2026-12-15 ｜ 基线 `16184f5551a1944199aaa5851d0ff19ac64df05d`。

## 一句话

Termux 下 16 个子 agent 同时各起一条 `bash`，每条的 stdout / stderr 都经 `read_to_end` 无界进内存，
RSS 尖峰把进程推到系统杀 App —— `bash` 是 `grep` / `find` 之外**唯一没有上限**的输出路径。
改成**每路（stdout / stderr 各自）内存保留上限 2 MiB 的尾部收集**：超限只丢最旧前缀并置标志，
落盘文本与通知文案随之从「Full output」区分成「Partial output」。

## 落点

`adapters/tools-basic/src/bash.rs`：

```
:23    OUTPUT_CAP_BYTES = 2 * 1024 * 1024 —— 每路保留上限
:26    OUTPUT_CAP_MIB   —— 由 OUTPUT_CAP_BYTES 推导的文案展示值，不与常量漂移
:29    STREAM_CHUNK = 8 KiB —— 单次读块（与 exec::run_bounded 同额）
:131   struct TailCapture —— 定长环形缓冲（cap 一次分配的 Vec<u8> + start/filled 游标）
:208   drain_tail(reader, cap) —— 读尽管道，全程只保留最后 cap 字节
:239   render_result(…, spill_text, capped) —— 新增 capped，按它选文案与 `Partial/Full output`
:299   spill_full_output —— 落盘（stdout+stderr 合并；capped 时只是尾部）
:487/:489  两路 spawn —— stdout / stderr 各一条 drain_tail 任务
```

## 关键行为（实现期定死，勿凭直觉改）

① **不杀进程，继续读到 EOF**。`drain_tail` 只在 `Ok(0)` / `Err` 时停，达上限也把管道读到底 ——
   与 `exec::run_bounded` 的「达上限即杀」**有意不同**：`bash` 被杀掉即模型拿不到退出码，
   而在这里超限的代价只是一段被丢弃的早期输出。进程是否结束仍由执行 deadline 决定。

② **环形缓冲摊销 O(1)**。`TailCapture` 按 `cap` 一次分配，`push` 每字节只写一次，写满后零搬移零扩容；
   `into_vec` 抽取时按序展开。**不得退回 `drain(..n)` 整体搬移或 `Vec` 无界追加** —— 那正是本改动要消的东西。

③ **未触及 cap 时文案逐字节不变**：`[Truncated {dropped} lines. Full output: {path}]`（既有断言全绿）。
   触及 cap 时变成
   `[Output exceeded the 2 MiB capture limit; earlier output was dropped.[ Truncated {n} lines.] Partial output: {path}]`
   —— 上限显式写进文案，且指针叫 `Partial output`，因为落盘的**只是尾部**。

④ **未截断且未 cap ⇒ 不落盘**（模型已拿到全部内容，写盘纯浪费）。

⑤ **超时转后台的 watcher 只取 `.0`**（尾部字节），`.1` 的 `dropped` 标志在该路径不参与判定；
   落盘目录层次 `<bg_root>/bash-full/<pid>-<seq>.log` 不变。

⑥ **尾截断不按 UTF-8 字符边界调整** —— `from_utf8_lossy` 丢弃非法字节即可；为对齐边界多留几字节
   会让「恰好 cap 字节」的断言失去确定值。

注记顺序不变：截断通知前插在正文之前，冗余 `cd` 的 `note` 在正文之后，`Command exited with code N` 仍是最后一行。

## 变异证据

三条注入均被判红（实现 subagent 与 review subagent 各做过一轮）：

| 注入 | 变红的断言 |
|---|---|
| 去掉 cap 丢弃（回到无界累积） | 长度断言 + 内容断言 + 落盘断言 |
| 达 cap 提前 `break`（不再读到 EOF） | 哨兵文件用例 + 尾行用例 |
| `Vec` 无界追加替代环形缓冲 | `kept.len() == cap` 长度断言 |

## 测试

新增 5 个用例（`adapters/tools-basic/src/bash.rs` `bash::tests`，:1682 起）：

| 用例 | 验证什么 |
|---|---|
| `tail_capture_keeps_last_cap_bytes_and_flags_drops` | 收集器语义：只留最后 cap 字节并置 `dropped`；恰好 cap 不置标记且内容完整；单块超 cap 也置标记 |
| `tail_capture_matches_naive_tail_for_irregular_chunks` | 变长非对齐分块 + 环绕后，结果等于朴素「保留最后 CAP 字节」（钉住 wrap 边界） |
| `tail_capture_bounded_over_ten_times_cap` | 总量 10× cap：展开后恰为 cap 字节、内容等于最后 cap 字节（旧缓冲不泄漏） |
| `test_bash_output_beyond_cap_does_not_kill_command_and_still_reads_to_eof` | 2.5 MiB 输出之后才写的哨兵文件必须存在 —— 证明达上限既不杀进程也不提前收摊 |
| `test_bash_output_beyond_cap_spills_partial_output` | 通知文案含 `2 MiB` 与 `Partial output:`、不含 `Full output`，且落盘文件大小 ≤ 上限且近似满额 |

`bash::tests` 49 个用例全绿（含既有的 1752 行截断文案断言未位移）。

## 不做 / 边界

- **不引入 `Stop::Cap`**：`bash` 的语义是「绝不因输出量大而杀进程」，`exec.rs` 的停止原因枚举不跟着长。
- **不改 `exec.rs`**：`grep` / `find` 的达上限即杀语义不变；两处只是各自保留一份 `STREAM_CHUNK` 同额常量。
- **不改公开 API**：`render_result` / `spill_full_output` 仍是私有，外部可见面只有工具结果文本。
- **不把 `spill_full_output` 改名**（名字现在略不确切 —— cap 时落的是尾部）：只在注释里如实写明，
  改名会波及既有用例与调用点，收益只是字面准确。
- `OUTPUT_CAP_BYTES` 与后台命令的磁盘输出上限同额，但两者是各自的常量，不共享。
