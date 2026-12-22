# 常驻内存优化 — 实现报告（ADR-0089）

> 日期：2026-12-22 ｜ 设计：`docs/arch/memory-footprint/design.md`（v2）｜
> 决策：`docs/adr/0089-memory-footprint-single-copy.md` ｜
> 计划：`docs/design-plans/completed/2026-12-22-memory-footprint.md`、
> `docs/exec-plans/completed/2026-12-22-memory-footprint.md` ｜
> 基线：`e3d1fd0`（备份分支 `sw-backup/memory-footprint`）

## 一句话

**同一份内容在内存里只有一份，其余位置拿句柄** —— TUI 渲染产物从两份变一份（共享 `Arc<Vec<Line>>`），
`plan_elisions` 不再整表深拷，`/resume` 的历史跨信道零拷贝，后台输出与错误响应体改有界读。
界面一个字不变，变的是 `ps` 里的数字与每帧的分配次数。

**静态启动内存不变**（这五项治的是「随会话长度增长」的那部分）：`--help` −96 KiB、空会话 TUI −64 KiB（噪声内）、
**`--resume` 1.4 MB 会话 −2.73 MiB（−14.3%）**。实测见下。

## 五个单元

| 单元 | 不变量 / 契约 | 改动 | review |
|---|---|---|---|
| **U1** | 渲染产物只有一份：`RenderCache` 槽位与 `EntryMemo` 共享同一 `Arc<Vec<Line>>`，`draw.rs` 的每帧 `cloned()` 删除 | `crates/ys-tui-coding/src/{cache,layout,draw}.rs` | deep **PASS**（2 条 P1 已修：注释压一行、M6 补类型钉） |
| **U2** | `plan_elisions` 不复制整表：增量维护残量 `usize`，输出与旧实现逐位相同 | `crates/ys-loop/src/turn_budget.rs`、新增 `crates/ys-loop/tests/plan_elisions_cost.rs` | 首轮 **FAIL** → 修 P0/P1 后 **PASS** |
| **U3** | `read_head_tail` 与 `head_tail(整份读)` 逐字段相同，内存 O(1) | `crates/ys-tool/src/truncate.rs` | 首轮 **FAIL**（P0）→ 修后 **PASS** |
| **U4** | 后台输出与错误响应体改有界读，可见文案逐字不变 | `adapters/tools-basic/src/bg_output.rs`、`adapters/model-openai-compatible/src/lib.rs` | deep **PASS**（2 条 P2 已记） |
| **U5** | `/resume` 的历史是同一 `Arc`（`SharedHistory`），wire 形状不变 | `crates/ys-protocol/src/request.rs`、`crates/ys-wiring/src/wiring.rs`、`apps/ys-agent/src/{capabilities,main}.rs`、`crates/ys-tui-coding/src/app.rs` | deep **PASS**（P1 断言缺口已补） |

## 实测（release，同一台机器同一时刻 A/B）

方法：`/usr/bin/time -l` 取 `maximum resident set size`，每场景跑 3 次取中位。
基线是在 `e3d1fd0` 的 git worktree 里重新 `cargo build --release` 出来的二进制。
TUI 场景用 `(sleep 3; printf '\003') | <bin> [--resume <id>]` 起会话后 Ctrl-C。

| 场景 | 改前 | 改后 | 差异 |
|---|---|---|---|
| `--help`（不建运行时） | 7 077 888 B（6.75 MiB） | 6 979 584 B（6.66 MiB） | −96 KiB（≈ −1.4%） |
| TUI 空会话启动 | 14 336 000 B（13.7 MiB） | 14 270 464 B（13.6 MiB） | −64 KiB（≈ −0.5%，噪声内） |
| `--resume` 1.4 MB 会话启动 | 20 054 016 B（19.1 MiB） | 17 186 816 B（16.4 MiB） | **−2 867 200 B（−2.73 MiB，−14.3%）** |

样本会话：`1793181762_239659000.jsonl`，1471 KiB —— assistant 正文 61 KiB（393 条）/ tool 结果 603 KiB（626 条，
其中 >8 KiB 的只有 8 条）/ user + tooluse 604 KiB。

**为何静态启动不变**：`--help` 的 6.7 MiB 是二进制映像 + 动态库 + Rust 运行时，不在这五项改动的作用面上；
TUI 空会话多出的 ≈ 7 MiB 是运行时 + ratatui 初始化 + 空的 `RenderCache` / `TranscriptLayout`（都是空 `Vec`）。
改动只在**有内容时**才省。`--resume` 那 −2.73 MiB 主要来自 U5（`SessionResumed.history` 不再深拷一份 `Vec<Message>`，
回放瞬间即可见）+ U1（该会话 assistant 正文只有 61 KiB，贡献小）。

### 单项量级

- **U1 渲染产物的真实尺寸**（`#[global_allocator]` 计数实测）：裸 `Line` = src 的 **4.22×**
  （`size_of::<Line>() = 48`、`size_of::<Span>() = 40`；5056 B 正文 → 21312 B）。
  ⇒ 上面那个会话省 61 KiB × 4.22 ≈ **0.25 MiB**；assistant 正文累计到 1 MB 时省 **≈ 4.2 MB**。
  （`design.md` §1.1 的「1 MB 正文 ≈ 5 MB → 3 MB」估算偏低，实测应是 *1 + 4.2 = 5.2 倍 → 4.2 倍*。）
- **U2** 16 条 × 4 KiB 夹具：`to_vec()` 版一次空计划分配 **65 302 B**，改后 < 16 KiB（增量残量）。
- **U3** 后台输出（上限 2 MiB）从整份 2 MiB 常驻降到 **≈ 50 KiB**（头 12.5 + 尾 37.5）；
  IO 仍是 O(文件大小)（要数总行数），省的是内存不是 IO。
- **U4** 错误响应体从整份降到 **8 KiB** 采样（网关大 HTML 页时可省 MB 级）。
- **U5** 1.4 MB 会话省整份 `Vec<Message>` 深拷（该会话估算 ≈ 0.6–1.4 MiB）。

**这是防长会话爆内存，不是「立刻能感觉到快」**。按真实会话（1.5 MB 上限）总量级是 1–2 MiB；
真正的收益在长会话（渲染产物不再翻倍）与后台输出 / 错误体的峰值。
每帧成本未变：`layout.sync` 的逐条遍历 + 逐字节 `lines_hash` 是更大的开销，本次明确不做（§9 / §10）。

## 两次 review FAIL 的教训（值得记）

### U2：改动目的本身没有用例守得住

首轮 review 把生产实现**整体换回** `sim = messages.to_vec()` 版，13 条用例**全绿** ⇒ 唯一收益（消除整表深拷）
随时可被无声回退。根因：等价性用例只比**输出**，不比**成本**；`plan_elisions_does_not_mutate_input`
断言「输入没被改写」，与「内部有没有拷一份」无关（`elide_message` 是纯函数，深拷版同样不改输入）。

修法：新增独立集成测试 `crates/ys-loop/tests/plan_elisions_cost.rs`
（`#[global_allocator]` 转发 `std::alloc::System` + `AtomicUsize` 计数；独立 test binary 自带分配器，
不污染 lib 单测）。两条用例钉住「一次空计划 < 16 KiB / 降 1 条 < 64 KiB」。
复验：换回 `to_vec()` 版 ⇒ 报 `plan_elisions 不得复制整条历史：一次空计划就分配了 65302 字节`。

⇒ **设计文档 §4 的 M4 从「`Arc::strong_count` 不增」改成「分配量上限」** —— `&[Message]` 下 `strong_count` 根本观测不了。

### U3：`join("\n")` → `tail()` 的文本往返丢了空行语义

首轮 review 的差分 fuzz（4000 组随机文本 × 随机预算）：**1313 组失配**。
根因：`read_tail_lines` 返回**行列表**，`join("\n")` 压成文本后再交 `tail()` 的 `str::lines()` 切回 ——
文件以空行结尾时，`join` 产生的尾随 `\n` 让 `str::lines()` 的字节账与原文本不同 ⇒ `shown_lines` 差 1 / `omitted_lines` 差 1。
最小复现：`"a\nb\n\n"`，`ml=1, mb=1, hb=0` ⇒ `got omitted_lines=3, shown_lines=0` vs `want omitted_lines=2, shown_lines=1`。

修法：尾段判定改为 `tail_of_lines`，**直接作用在行列表上**（行数闸与 `tail` 同口径，字节闸由 `tail_fit_lines` 施加），
`join` 只产出 `content`。并补 `when_the_last_line_is_blank`、`when_max_bytes_is_zero`、
`differential_fuzz_matches_head_tail`（400 轮 × 5 组预算）、`tail_cost_includes_the_newline`。

## 测试合同逐条（N1–N10）

| # | 验收 | 结果 |
|---|---|---|
| N1 | 产物只有一份（`Arc::ptr_eq`） | ✅ `layout::m1_entry_memo_shares_cache_arc` |
| N2 | 清缓存无孤儿 | ✅ `layout::m2_reset_leaves_no_entry_memo` |
| N3 | 共享不拷贝（`ptr_eq` + 类型钉） | ✅ `cache::m6_lines_for_shares_slot_allocation`（含 `let _: &Arc<Vec<Line>> = …` 类型钉） |
| N4 | `plan_elisions` 输出逐位相同 + 成本上限 | ✅ `turn_budget::plan_elisions_matches_reference`（13 组夹具）+ `plan_elisions_cost.rs`（2 条） |
| N5 | `read_head_tail` 与 `head_tail` 逐字段相同 | ✅ `truncate::read_head_tail_*`（含差分 fuzz） |
| N6 | 后台输出契约不变 | ✅ `bg_output::bounded_file_read_matches_whole_file_assembly_byte_for_byte` |
| N7 | `SessionResumed` 共享历史 | ✅ 启动期 `main.rs:7460` + 运行期 `capabilities.rs:2410` 两处 `ptr_eq` |
| N8 | 错误响应体有界读 | ✅ `model-openai-compat` 132 passed（含 `stream_options` 回退） |
| N9 | 变异验证 | ✅ 各单元均做过，U2/U3 的变异能被新用例抓到（详见下文） |
| N10 | 函数长度 / fmt / clippy | ✅ `lint-fn-length` 通过；改动文件 `rustfmt --check` 无 diff；clippy 仅剩基线已有告警 |

全量回归：`./scripts/par-test.sh` ⇒ **73 个测试二进制全部通过**。

## 已接受的差异（写进 design.md §6）

- **纯空白大文件不再报 `(no output)`**（U4 review P2-1）：`render_completion` 的「全空」判定只在未裁剪分支等价；
  文件全是空白字符且超 50 KiB / 2000 行时会走 assemble 分支。实测分歧存在，接受（旧行为本身也是退化输出）。
- **8 KiB 截断口径**（U4 review P2-2）：`is_stream_options_unsupported` / `looks_like_quota_exhausted` 的输入被截到 8 KiB；
  与同文件 `:673` 那条 non-SSE 路径一致，不是新引入。

## 明确没做（design.md §9）

渲染产物总量上限（逐出在共享 `Arc` 下不放内存）、`channel.rs` 的 overflow 上限、`transcript` 水位折叠、
`read.rs` 整文件读、`layout.sync` 的每帧全量遍历 / `lines_hash`、新分配器、`config.toml` 新键、启动期优化。

**静态（空会话）启动内存本次不变** —— 要动它得看线程栈 / ratatui 初始化 / `debug_log` 常驻，是另一个题目。

## 若将来要动

- **`sync` 的早期短路**（最大漏项）：`layout.rs:150-174` 是唯一逐条遍历整个 transcript 的地方。
- **transcript 水位**（真正的内存上限）：`app.rs:26` 的 `Vec<TranscriptLine>`。
- **`read_head_tail` 复用**：`bash` 输出、`grep` 结果将来都可复用同一条有界读。
